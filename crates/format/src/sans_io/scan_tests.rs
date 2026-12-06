//! Parity and GET-count matrix for [`ScanMachine`] (Phase 2c-1.3).
//!
//! The matrix compares the machine with the reference readers on the same bytes. Batches, rows
//! and row IDs must match, and the machine must never issue more GETs than the reference.
//!
//! # Shared fixtures and harness (read this before adding a case)
//!
//! Fixtures, each returning a [`Fixture`] (the `.cetra` bytes, plus the external pack when there
//! is one). Fixtures that must read on a remote reader are larger than the retained tail. Some
//! are not: the `.cetra` of [`build_fixture`] and the CR01 packs fit it, so their remote cases read
//! little or nothing (the per-case GET numbers show this). Check the reference GETs before relying
//! on a remote GET bound.
//! - [`build_fixture`] / [`build_fixture_with`]: 1,500 rows, `trace_id` lookups, `input` payload,
//!   `metadata` map. `profile` picks L0Fast (L0P2 payloads) or L1Compact; `embedded` puts the
//!   L1Compact pack inside the file. [`TsLayout`] picks sorted, shuffled or nullable `start_time`.
//! - [`build_cr01_fixture`] / [`build_cr01_fixture_with`]: 8,192 rows, one row group, `input` and
//!   `input2` external payloads with trigram-indexed frames (CR01). `inline_rows == true` mixes
//!   inline and external rows in each block (the SplitInline layout), `false` makes every payload
//!   external (`BLOCK_FLAG_NO_INLINE_PAYLOADS`), `big_row` adds the 10 KiB boundary row.
//! - [`build_nested_fixture`]: `messages: List<Struct<role, content>>` with `content` an external
//!   payload in a pack.
//! - [`build_spilled_lazy_dict_fixture`]: 30,000 rows whose `big_dict` column has a `Dict` lazy
//!   index spilled before the tail prefetch floor (`LAZY_DICT_ROWS`).
//!
//! Harness:
//! - [`assert_parity`] runs the reference ([`CetraScanIter`], counted) and the machine on one
//!   source, asserts equal batches, rows, row IDs and rows against [`CetraReader::scan`], and
//!   returns the GETs of both sides as [`Gets`]. Local comparisons also check rows against a plain
//!   uncounted [`SliceReader`] reference.
//! - [`run_reference`], [`run_machine`] and [`scan_rows`] are the lower-level pieces.
//! - GET rules: a remote source is a [`SimulatedS3Reader`] in `Direct` mode with the remote hint,
//!   so each range is one GET (`counters().gets`). A local source is [`CountingLocal`], a
//!   `SliceReader` wrapper with `supports_parallel_local_reads() == false`, so the machine and the
//!   reference take the same single-wave reads. The `.cetra` file and its pack are counted
//!   separately, and [`Gets::machine`] / [`Gets::reference`] are the sums.
//! - A case that is meant to read must assert `reference > 0`. A case that should read nothing
//!   asserts `0` on both sides.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test fixtures and harness: a failed setup step must panic with its own message"
)]

use std::collections::HashMap;
use std::io::Cursor;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::WriteProfile;
use crate::codec::{ZonePred, ZoneValue};
use crate::column::{
    DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, FixedBinaryBuffer, MapUtf8Buffer,
    RawUtf8Buffer, Utf8Buffer,
};
use crate::hooks::{AtomicCancelFlag, CancelFlag, FixedMemoryBudget, MemoryBudget};
use crate::io::{RangeReader, SimulatedS3Config, SimulatedS3Mode, SimulatedS3Reader, SliceReader};
use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
use crate::reader::{
    CetraReader, CoalesceMode, FilterExpr, IdLookup, InMemoryPackResolver, MapReadMode,
    PackResolver, Predicate, ScanRequest, SubstringQuery, TopKSpec,
};
use crate::sans_io::{
    IoTarget, OpenMachine, OpenStep, OpenedCetraMeta, ScanMachine, ScanStep, TakeRowsMachine,
    TargetRangeRequest, drive_scan_sync, drive_take_sync,
};
use crate::types::{FormatField, FormatSchema, PhysicalType, ScalarValue};
use crate::writer::{
    CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions, test_spans_write_options,
};

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

/// A written `.cetra` file and, for an external pack, its id and bytes.
pub(crate) struct Fixture {
    pub(crate) bytes: Vec<u8>,
    pub(crate) pack: Option<([u8; 16], Vec<u8>)>,
}

/// Rows of [`build_spilled_lazy_dict_fixture`].
pub(crate) const LAZY_DICT_ROWS: u64 = 30_000;

/// How the `start_time` column of [`build_fixture_with`] is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TsLayout {
    /// Ascending on disk: row groups have disjoint `start_time` ranges (the MB order is monotonic).
    Sorted,
    /// A permutation on disk: row-group bounds overlap.
    Shuffled,
    /// `Shuffled`, with every 11th `start_time` NULL and the first row group all NULL.
    ShuffledNullable,
}

/// Trace ID of row `row` in [`build_fixture`]: the row number plus one, little-endian in bytes 0..8.
pub(crate) fn trace_id_of(row: usize) -> [u8; 16] {
    let mut tid = [0u8; 16];
    tid[0..8].copy_from_slice(&(row as u64 + 1).to_le_bytes());
    tid
}

/// Pseudo-random lowercase text of `len` bytes, so payloads do not compress away.
pub(crate) fn noise(seed: usize, len: usize) -> String {
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(b'a' + (x % 26) as u8)
        })
        .collect()
}

/// Text of `len` bytes drawn from a 64-word vocabulary by a seeded walk. Random lowercase text
/// leaves pack frames unindexed (`unindexed_frames`), which makes the CR01 plan `None`; this text
/// keeps every frame indexed.
fn cr01_words(seed: usize, len: usize) -> String {
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = String::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push_str(&noise((x % 64) as usize, 6));
        out.push(' ');
    }
    out.truncate(len);
    out
}

/// The text of row `row` of [`build_cr01_fixture`]: a hit row starts with `NEEDLE_HIT_<row>_`.
fn cr01_row_text(row: usize) -> String {
    if row == 3 {
        format!("NEEDLE_HIT_3_{}", cr01_words(3, 10_240))
    } else {
        format!("NEEDLE_HIT_{row}_{}", cr01_words(row, 300))
    }
}

fn test_schema(nullable_ts: bool) -> Arc<FormatSchema> {
    FormatSchema::try_new_arc(vec![
        FormatField::new("start_time", PhysicalType::timestamp_utc(), nullable_ts),
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("status", PhysicalType::Utf8, false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("metadata", PhysicalType::map_utf8(), true),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap()
}

/// [`build_fixture_with`] with the sorted layout.
pub(crate) fn build_fixture(profile: WriteProfile, embedded: bool) -> Fixture {
    build_fixture_with(profile, embedded, TsLayout::Sorted)
}

/// 1,500 rows (`row_group_size` 96, `mini_block_size` 32) of spans with a `trace_id` (hot bloom),
/// `name` (narrow trigram), a `metadata` map and an `input` payload. Rows 0 mod 15 hold
/// `NEEDLE_HIT_<row>_`. `embedded` writes the L1Compact pack inside the `.cetra` file.
pub(crate) fn build_fixture_with(
    profile: WriteProfile,
    embedded: bool,
    layout: TsLayout,
) -> Fixture {
    let schema = test_schema(layout == TsLayout::ShuffledNullable);
    let mut ts_nulls: Vec<bool> = Vec::with_capacity(1_500);
    let n = 1_500usize;
    let mut ts = Vec::with_capacity(n);
    let mut tids: Vec<[u8; 16]> = Vec::with_capacity(n);
    let mut statuses = Vec::with_capacity(n);
    let mut names = Vec::with_capacity(n);
    let mut map_offsets = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    let mut inputs = Vec::with_capacity(n);
    for i in 0..n {
        let slot = match layout {
            TsLayout::Sorted => i,
            TsLayout::Shuffled | TsLayout::ShuffledNullable => (i * 7_919) % n,
        };
        ts.push(10_000 + slot as i64 * 100);
        ts_nulls.push(!(layout == TsLayout::ShuffledNullable && (i % 11 == 0 || i < 96)));
        tids.push(trace_id_of(i));
        statuses.push(if i % 3 == 0 { "ERROR" } else { "OK" });
        names.push(format!("span-op-{}", i % 10));
        map_keys.push("env");
        map_vals.push(if i % 2 == 0 { "prod" } else { "staging" });
        map_keys.push("tier");
        map_vals.push("gold");
        map_offsets.push(map_keys.len() as u32);
        if i % 15 == 0 {
            inputs.push(format!("NEEDLE_HIT_{i}_payload_{}", noise(i, 3_000)));
        } else {
            inputs.push(format!("normal_row_{i}_payload_{}", noise(i + n, 3_000)));
        }
    }
    let map_data = MapUtf8Buffer::try_new(
        map_offsets,
        RawUtf8Buffer::try_from_slices(map_keys).unwrap(),
        RawUtf8Buffer::try_from_slices(map_vals).unwrap(),
        None,
    )
    .unwrap();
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
                    (layout == TsLayout::ShuffledNullable).then(|| Bitmap::from_bools(&ts_nulls)),
                )
                .unwrap(),
            ),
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
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(statuses).unwrap()),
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
                DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_data)), None).unwrap(),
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

    let mut opts = test_spans_write_options(profile);
    opts.sort_cols = if layout == TsLayout::Sorted {
        vec![0]
    } else {
        Vec::new()
    };
    opts.row_group_size = 96;
    opts.mini_block_size = 32;

    if profile == WriteProfile::L1Compact && !embedded {
        let pack_id = [0x42u8; 16];
        opts.pack_id = Some(pack_id);
        let pb = ChunkPackBuilder::new_streaming(
            pack_id,
            PackWriteOptions {
                target_frame_raw_bytes: 32 * 1024,
                ..PackWriteOptions::default()
            },
            Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut writer =
            CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb))
                .unwrap();
        writer.write_batch(&batch).unwrap();
        let (statam_cursor, _stats, owned_pack) = writer.finish_into_inner().unwrap();
        let (pack_cursor, _pstats) = owned_pack.unwrap();
        Fixture {
            bytes: statam_cursor.into_inner(),
            pack: Some((pack_id, pack_cursor.into_inner())),
        }
    } else {
        if embedded {
            opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        }
        let mut out = Vec::new();
        let mut writer = CetraWriter::new(Cursor::new(&mut out), schema, opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
        Fixture {
            bytes: out,
            pack: None,
        }
    }
}

/// The CR01 fixture: 8,192 L1Compact rows in one row group of eight 1,024-row mini-blocks. `input`
/// and `input2` are external payloads in one pack (`embedded == false`) or in the file. Rows
/// 1, 501, 1001, ... hold `NEEDLE_HIT_<row>_`, row 3 a 10 KiB payload, and every 16th row a short
/// inline value.
pub(crate) fn build_cr01_fixture(embedded: bool) -> Fixture {
    build_cr01_fixture_with(embedded, true, true)
}

/// [`build_cr01_fixture`] with inline rows (`inline_rows`) and the 10 KiB row 3 (`big_row`)
/// optional. Without inline rows every payload is external, so the blocks carry
/// `BLOCK_FLAG_NO_INLINE_PAYLOADS`. Without the 10 KiB row the pack has no chunk-boundary edges.
pub(crate) fn build_cr01_fixture_with(embedded: bool, inline_rows: bool, big_row: bool) -> Fixture {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("trace_tag", PhysicalType::Utf8, false),
            FormatField::new("day", PhysicalType::Date32, false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("input2", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let n = 8_192usize;
    let mut ids = Vec::with_capacity(n);
    let mut tags = Vec::with_capacity(n);
    let mut days = Vec::with_capacity(n);
    let mut inputs = Vec::with_capacity(n);
    for i in 0..n {
        ids.push(i as i64);
        tags.push(format!("trace_{:04}", i % 64));
        days.push((i % 30) as i32);
        inputs.push(if inline_rows && i % 16 == 0 {
            format!("in_{i:05}")
        } else if (big_row && i == 3) || i % 500 == 1 {
            cr01_row_text(i)
        } else {
            format!("row_{i:06}_{}", cr01_words(i, 300))
        });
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
    let pack_id = [0x77u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned(), "input2".to_owned()];
    opts.mini_block_size = 1_024;
    opts.row_group_size = 8_192;
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 16 * 1024,
            codec: crate::format::Codec::Zstd,
            zstd_level: 1,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        },
    );
    if embedded {
        opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        let mut out = Vec::new();
        let mut writer =
            CetraWriter::new(Cursor::new(&mut out), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
        return Fixture {
            bytes: out,
            pack: None,
        };
    }
    let mut statam = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut statam),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    Fixture {
        bytes: statam,
        pack: Some((pack_id, pack_bytes)),
    }
}

/// `messages: List<Struct<role, content>>` with `content` an external payload (the shape of the
/// take.rs nested field-paths test). Rows 0..16 are NULL lists, 16..32 empty ones, 32..48 hold one
/// message each. Every third message starts with `NEEDLE_HIT_<row>_`, and each content is 160 KiB,
/// so the pack exceeds the 1 MiB remote S3 block prefetch (`S3_CACHE_BLOCK_BYTES`).
pub(crate) fn build_nested_fixture() -> Fixture {
    let msg_fields = vec![
        FormatField::new("role", PhysicalType::Utf8, false),
        FormatField::new("content", PhysicalType::Utf8, true),
    ];
    let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "messages",
            PhysicalType::List(Box::new(msg_struct_dt.clone())),
            true,
        ),
    ])
    .unwrap();

    let n = 48usize;
    let mut list_nulls = Bitmap::new_ones(n);
    for r in 0..16 {
        list_nulls.set(r, false).unwrap();
    }
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut roles: Vec<&str> = Vec::new();
    let mut contents: Vec<String> = Vec::new();
    for r in 0..n {
        if r >= 32 {
            roles.push(if r % 2 == 0 { "user" } else { "assistant" });
            let marker = if r % 3 == 0 {
                format!("NEEDLE_HIT_{r}_")
            } else {
                format!("plain_{r}_")
            };
            contents.push(format!("{marker}{}", noise(r, 160 * 1024)));
        }
        offsets.push(roles.len() as u32);
    }
    let content_refs: Vec<&str> = contents.iter().map(String::as_str).collect();
    let struct_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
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
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(content_refs).unwrap()),
                            Some(Bitmap::new_ones(contents.len())),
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
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(crate::column::DecodedList {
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
    let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 16;
    opts.row_group_size = n;
    opts.payload_cols = vec!["messages.content".to_owned()];
    let mut bytes = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut bytes),
            schema,
            opts,
            Some(&mut pack_builder),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack = Vec::new();
    pack_builder.finish(&mut pack).unwrap();
    Fixture {
        bytes,
        pack: Some((pack_id, pack)),
    }
}

/// `LAZY_DICT_ROWS` rows: `big_dict` is a Utf8 column of 7,500 distinct 60-byte values, each
/// repeated four times, whose `Dict` lazy index spills before the tail prefetch floor. `trigram_col`
/// has a narrow trigram index that lies inside the floor. The layout is the writer's
/// prefetch-floor case (writer/tests.rs), asserted below so a writer change fails here, not silently.
pub(crate) fn build_spilled_lazy_dict_fixture() -> Fixture {
    use crate::format::{DEFAULT_TAIL_HINT, LazyIndexKind};

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("big_dict", PhysicalType::Utf8, false),
        FormatField::new("trigram_col", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let distinct_count = 7_500usize;
    let rows_count = distinct_count * 4;
    assert_eq!(rows_count as u64, LAZY_DICT_ROWS);
    let distinct: Vec<String> = (0..distinct_count).map(|i| noise(i, 60)).collect();
    let dict_vals: Vec<&str> = (0..rows_count)
        .map(|i| distinct[i % distinct_count].as_str())
        .collect();
    let trigram_vals: Vec<String> = (0..rows_count)
        .map(|i| {
            format!(
                "worker.op_{i}_svc_{}_reg_{}_xyz",
                i.wrapping_mul(2_654_435_761) % 1_000,
                i % 37
            )
        })
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dict_vals).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(trigram_vals.iter().map(String::as_str))
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        rows_count,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.bloom_cols.clear();
    opts.hot_bloom_col = None;
    opts.narrow_trigram_cols = vec!["trigram_col".to_owned()];
    let mut file = Vec::new();
    let mut writer = CetraWriter::new(Cursor::new(&mut file), schema, opts, None).unwrap();
    writer.write_batch(&batch).unwrap();
    let (_, stats, written_meta, _) = writer.finish_with_meta().unwrap();

    assert!(stats.lazy_index_bytes > u64::from(DEFAULT_TAIL_HINT));
    let floor = written_meta
        .file_len
        .saturating_sub(u64::from(DEFAULT_TAIL_HINT));
    let dict_idx = written_meta
        .lazy_dir
        .iter()
        .position(|e| e.kind == LazyIndexKind::Dict)
        .expect("spilled Dict entry");
    let trigram_idx = written_meta
        .lazy_dir
        .iter()
        .position(|e| e.kind == LazyIndexKind::NarrowTrigram)
        .expect("NarrowTrigram entry");
    assert!(written_meta.lazy_dir[dict_idx].offset < floor);
    assert!(written_meta.lazy_dir[trigram_idx].offset >= floor);
    assert!(!written_meta.inline_lazy.contains_key(&dict_idx));
    Fixture {
        bytes: file,
        pack: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Byte sources and GET counting
// ---------------------------------------------------------------------------------------------

/// A local reader that counts the ranges it serves and reports
/// `supports_parallel_local_reads() == false`, so the machine and the reference take the same
/// single-wave reads (see the module docs).
pub(crate) struct CountingLocal {
    inner: SliceReader,
    requests: AtomicU64,
}

impl RangeReader for CountingLocal {
    fn file_len(&self) -> u64 {
        self.inner.file_len()
    }
    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.inner.read_range(range)
    }
    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        self.requests
            .fetch_add(ranges.len() as u64, Ordering::Relaxed);
        self.inner.read_ranges(ranges)
    }
    fn supports_parallel_local_reads(&self) -> bool {
        false
    }
}

/// One byte source (a `.cetra` file or a pack) and how its requests are counted.
#[derive(Clone)]
pub(crate) enum Counted {
    /// A [`SimulatedS3Reader`] in `Direct` mode with the remote hint: one range is one GET.
    Remote(Arc<SimulatedS3Reader>),
    /// A [`CountingLocal`]: one range is one request.
    Local(Arc<CountingLocal>),
    /// An uncounted [`SliceReader`], for row and row-ID parity on local sources.
    Plain(Arc<SliceReader>),
}

impl Counted {
    /// A counted source over `bytes` (`remote` selects the S3 simulation), or a plain one when
    /// `plain` is set and the source is local.
    pub(crate) fn open(bytes: &[u8], remote: bool, plain: bool) -> Self {
        if remote {
            let s3 = SimulatedS3Reader::from_bytes(
                bytes.to_vec(),
                SimulatedS3Config {
                    mode: SimulatedS3Mode::Direct {
                        coalesce_gap_bytes: 0,
                    },
                    ..SimulatedS3Config::default()
                },
            )
            .with_remote_hint(true);
            Self::Remote(Arc::new(s3))
        } else if plain {
            Self::Plain(Arc::new(SliceReader::new(bytes.to_vec())))
        } else {
            Self::Local(Arc::new(CountingLocal {
                inner: SliceReader::new(bytes.to_vec()),
                requests: AtomicU64::new(0),
            }))
        }
    }

    /// The source as a [`RangeReader`].
    pub(crate) fn reader(&self) -> Arc<dyn RangeReader> {
        match self {
            Self::Remote(r) => Arc::clone(r) as Arc<dyn RangeReader>,
            Self::Local(r) => Arc::clone(r) as Arc<dyn RangeReader>,
            Self::Plain(r) => Arc::clone(r) as Arc<dyn RangeReader>,
        }
    }

    /// Requests counted since the last [`Counted::reset`]. A `Plain` source counts nothing.
    pub(crate) fn gets(&self) -> u64 {
        match self {
            Self::Remote(r) => r.counters().gets,
            Self::Local(r) => r.requests.load(Ordering::Relaxed),
            Self::Plain(_) => 0,
        }
    }

    pub(crate) fn reset(&self) {
        match self {
            Self::Remote(r) => r.reset_counters(),
            Self::Local(r) => r.requests.store(0, Ordering::Relaxed),
            Self::Plain(_) => {}
        }
    }
}

/// The `.cetra` file and external pack of a fixture, each behind a [`Counted`], with the pack
/// registered in `resolver`. Opening the pack is not counted: call [`Sources::reset`] before a run.
pub(crate) struct Sources {
    pub(crate) cetra: Counted,
    pub(crate) pack: Option<Counted>,
    pub(crate) resolver: Arc<InMemoryPackResolver>,
}

impl Sources {
    pub(crate) fn new(fx: &Fixture, remote: bool, plain: bool) -> Self {
        let cetra = Counted::open(&fx.bytes, remote, plain);
        let mut resolver = InMemoryPackResolver::new();
        let pack = fx.pack.as_ref().map(|(pid, bytes)| {
            let counted = Counted::open(bytes, remote, plain);
            let pack = ChunkPackReader::open(counted.reader()).expect("open pack");
            resolver.insert(*pid, Arc::new(pack));
            counted
        });
        Self {
            cetra,
            pack,
            resolver: Arc::new(resolver),
        }
    }

    pub(crate) fn reset(&self) {
        self.cetra.reset();
        if let Some(p) = &self.pack {
            p.reset();
        }
    }

    /// `(.cetra GETs, pack GETs)` since the last reset.
    pub(crate) fn gets(&self) -> (u64, u64) {
        (
            self.cetra.gets(),
            self.pack.as_ref().map_or(0, Counted::gets),
        )
    }
}

/// Reads the `.cetra` tail with [`OpenMachine`], as a real caller does (the GETs are the caller's).
pub(crate) fn open_meta(src: &dyn RangeReader) -> OpenedCetraMeta {
    let mut machine = OpenMachine::new(src.file_len(), None).unwrap();
    loop {
        match machine.poll().unwrap() {
            OpenStep::NeedRange(range) => {
                let buf = src.read_range(range).unwrap();
                machine.feed(buf).unwrap();
            }
            OpenStep::Done(opened) => return *opened,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Runs and parity
// ---------------------------------------------------------------------------------------------

/// The batches of a run, with row IDs when the run asked for them.
pub(crate) type Batches = Vec<(DecodedBatch, Option<Vec<u64>>)>;

/// The outcome of one scan: its batches and the GETs of the scan alone (opens excluded).
pub(crate) struct Run {
    pub(crate) batches: Batches,
    pub(crate) cetra_gets: u64,
    pub(crate) pack_gets: u64,
}

impl Run {
    pub(crate) fn gets(&self) -> u64 {
        self.cetra_gets + self.pack_gets
    }
}

/// GETs of the machine and the reference on one case (`.cetra` and pack summed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gets {
    pub(crate) machine: u64,
    pub(crate) reference: u64,
}

/// Runs the reference `CetraScanIter` (the per-RG path that `ScanMachine` mirrors). `plain`
/// selects an uncounted local reader. Opening the reader is not counted.
pub(crate) fn run_reference(
    fx: &Fixture,
    remote: bool,
    req: ScanRequest,
    with_ids: bool,
    plain: bool,
) -> Run {
    let src = Sources::new(fx, remote, plain);
    let reader = Arc::new(
        CetraReader::open(
            src.cetra.reader(),
            Some(Arc::clone(&src.resolver) as Arc<dyn PackResolver>),
        )
        .expect("open reference"),
    );
    src.reset();
    let mut iter = reader.scan_iter(req).expect("scan_iter");
    let mut batches = Vec::new();
    if with_ids {
        while let Some((batch, ids)) = iter.next_batch_with_row_ids(None, None).expect("batch") {
            batches.push((batch, Some(ids)));
        }
    } else {
        while let Some(batch) = iter.next_batch(None, None).expect("batch") {
            batches.push((batch, None));
        }
    }
    let (cetra_gets, pack_gets) = src.gets();
    Run {
        batches,
        cetra_gets,
        pack_gets,
    }
}

/// Rows of `CetraReader::scan` (the whole-request path) on a plain local or a remote reader.
pub(crate) fn scan_rows(fx: &Fixture, remote: bool, req: &ScanRequest) -> Vec<Vec<ScalarValue>> {
    let src = Sources::new(fx, remote, !remote);
    let reader = CetraReader::open(
        src.cetra.reader(),
        Some(Arc::clone(&src.resolver) as Arc<dyn PackResolver>),
    )
    .expect("open scan reference");
    let batches: Batches = reader
        .scan(req)
        .expect("scan")
        .into_iter()
        .map(|b| (b, None))
        .collect();
    flatten_rows(&batches)
}

/// Runs a [`ScanMachine`] over the same source and its pack. With row IDs it uses
/// [`drive_collect`], otherwise the public [`drive_scan_sync`]. The machine's opens are not counted.
pub(crate) fn run_machine(fx: &Fixture, remote: bool, req: ScanRequest, with_ids: bool) -> Run {
    let src = Sources::new(fx, remote, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    src.reset();
    // A remote machine reads the same retained tail a real caller would keep from its open.
    let retained = remote.then_some((tail_start, tail));
    let mut machine =
        ScanMachine::new(Arc::new(meta), remote, retained, req, with_ids).expect("machine new");
    let packs: &dyn PackResolver = &*src.resolver;
    let batches: Batches = if with_ids {
        drive_collect(&mut machine, cetra.as_ref(), Some(packs)).expect("drive_collect")
    } else {
        drive_scan_sync(&mut machine, cetra.as_ref(), Some(packs), None, None)
            .expect("drive_scan_sync")
            .into_iter()
            .map(|b| (b, None))
            .collect()
    };
    let (cetra_gets, pack_gets) = src.gets();
    Run {
        batches,
        cetra_gets,
        pack_gets,
    }
}

/// Drives a [`ScanMachine`] to completion, keeping row IDs. Mirrors [`drive_scan_sync`], with the
/// same feeds for `NeedRanges` and `NeedPackOpen`.
fn drive_collect(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
) -> Result<Batches, FormatError> {
    let mut out = Vec::new();
    loop {
        match machine.poll(None, None)? {
            ScanStep::Done => return Ok(out),
            ScanStep::Batch { batch, row_ids } => out.push((batch, row_ids)),
            ScanStep::NeedRanges { requests, .. } => {
                let mut responses = Vec::with_capacity(requests.len());
                for req in requests {
                    let bufs = match req.target {
                        IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                        IoTarget::Pack(pack_id) => packs
                            .ok_or(FormatError::MissingPack { pack_id })?
                            .resolve(pack_id)?
                            .read_pack_ranges_raw(&req.ranges)?,
                    };
                    responses.push((req.target, bufs));
                }
                machine.feed_ranges(responses)?;
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|req| {
                        let toc = packs
                            .and_then(|p| p.resolve(req.pack_id).ok())
                            .map(|pack| pack.opened_pack_toc());
                        (req.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened)?;
            }
        }
    }
}

/// The rows of `batches`, one `Vec<ScalarValue>` per row (empty per row when unprojected).
pub(crate) fn flatten_rows(batches: &Batches) -> Vec<Vec<ScalarValue>> {
    let mut rows = Vec::new();
    for (b, _) in batches {
        let c = b.compact().unwrap();
        for r in 0..c.num_rows() {
            let mut vals = Vec::with_capacity(c.columns().len());
            for col in c.columns() {
                vals.push(col.get_scalar(r).unwrap());
            }
            rows.push(vals);
        }
    }
    rows
}

/// Asserts that the machine matches the reference on one request and returns both GET counts.
///
/// Checks, in order: batch count, rows (against the reference, plus a plain uncounted reference
/// for local sources), rows against `CetraReader::scan`, row IDs when `with_ids`, and
/// `machine GETs <= reference GETs`. A `"unstaged byte range"` error panics inside the run.
/// `mk` builds the request fresh for each run, since a request is consumed by its scan.
pub(crate) fn assert_parity(
    fx: &Fixture,
    remote: bool,
    label: &str,
    mk: &dyn Fn() -> ScanRequest,
    with_ids: bool,
) -> Gets {
    let expected = run_reference(fx, remote, mk(), with_ids, false);
    let plain = (!remote).then(|| run_reference(fx, remote, mk(), with_ids, true));
    let base = plain.as_ref().unwrap_or(&expected);
    let actual = run_machine(fx, remote, mk(), with_ids);

    assert_eq!(
        actual.batches.len(),
        base.batches.len(),
        "{label} (remote={remote}): batch count differs"
    );
    let rows = flatten_rows(&actual.batches);
    assert_eq!(
        rows,
        flatten_rows(&base.batches),
        "{label} (remote={remote}): rows differ from the reference"
    );
    assert_eq!(
        rows,
        scan_rows(fx, remote, &mk()),
        "{label} (remote={remote}): rows differ from CetraReader::scan"
    );
    if with_ids {
        let act: Vec<_> = actual.batches.iter().map(|(_, ids)| ids.clone()).collect();
        let exp: Vec<_> = base.batches.iter().map(|(_, ids)| ids.clone()).collect();
        assert_eq!(act, exp, "{label} (remote={remote}): row IDs differ");
    }
    assert!(
        actual.gets() <= expected.gets(),
        "{label} (remote={remote}): machine GETs {} (cetra {} + pack {}) > reference GETs {} (cetra {} + pack {})",
        actual.gets(),
        actual.cetra_gets,
        actual.pack_gets,
        expected.gets(),
        expected.cetra_gets,
        expected.pack_gets,
    );
    Gets {
        machine: actual.gets(),
        reference: expected.gets(),
    }
}

/// `ScanRequest` with a single substring clause on `column` and the given limit and projection.
pub(crate) fn substring_req(
    column: &str,
    needle: &str,
    limit: Option<usize>,
    projection: Vec<usize>,
) -> ScanRequest {
    ScanRequest {
        projection: Some(projection),
        substrings: vec![vec![SubstringQuery::like(column, needle)]],
        limit,
        ..ScanRequest::default()
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[test]
fn scan_machine_unfiltered_lazy_dict_and_count_star_zero_gets() {
    let fx = build_spilled_lazy_dict_fixture();
    let count_star = || ScanRequest {
        projection: Some(Vec::new()),
        ..ScanRequest::default()
    };
    for remote in [false, true] {
        for with_ids in [false, true] {
            let g = assert_parity(
                &fx,
                remote,
                "lazy dict unfiltered",
                &|| ScanRequest::default(),
                with_ids,
            );
            assert!(
                g.reference > 0,
                "lazy dict unfiltered (remote={remote}): the reference must read the blocks"
            );
        }

        // COUNT(*): no data is projected, so neither side reads any data GET.
        let g = assert_parity(&fx, remote, "lazy dict count(*)", &count_star, true);
        assert_eq!(
            g,
            Gets {
                machine: 0,
                reference: 0
            },
            "count(*) (remote={remote})"
        );
        let ids: Vec<u64> = run_machine(&fx, remote, count_star(), true)
            .batches
            .into_iter()
            .flat_map(|(_, ids)| ids.unwrap_or_default())
            .collect();
        assert_eq!(ids, (0..LAZY_DICT_ROWS).collect::<Vec<u64>>());
    }
}

#[test]
fn scan_machine_id_lookups_auto_local_vs_remote_point() {
    let present = trace_id_of(41);
    let absent = [0xFFu8; 16];
    let fixtures = [
        ("L0Fast", build_fixture(WriteProfile::L0Fast, false)),
        (
            "L1Compact external",
            build_fixture(WriteProfile::L1Compact, false),
        ),
        (
            "L1Compact embedded",
            build_fixture(WriteProfile::L1Compact, true),
        ),
    ];
    for (name, fx) in &fixtures {
        for remote in [false, true] {
            // Auto: late-materialised Scan on local readers, Point on remote readers (stream.rs).
            let auto = || ScanRequest {
                id_lookups: vec![IdLookup::eq("trace_id", present)],
                ..ScanRequest::default()
            };
            let g = assert_parity(fx, remote, &format!("{name} auto lookup"), &auto, true);
            assert!(
                g.reference > 0,
                "{name} auto lookup (remote={remote}): reference reads"
            );

            let point = || ScanRequest {
                id_lookups: vec![IdLookup::eq("trace_id", present)],
                coalesce_mode: CoalesceMode::Point,
                ..ScanRequest::default()
            };
            let g = assert_parity(fx, remote, &format!("{name} point lookup"), &point, true);
            assert!(
                g.reference > 0,
                "{name} point lookup (remote={remote}): reference reads"
            );

            // Point with a payload substring: per-MB payload search and local_retained (State 7).
            let point_payload = || ScanRequest {
                id_lookups: vec![IdLookup::eq("trace_id", present)],
                coalesce_mode: CoalesceMode::Point,
                substrings: vec![vec![SubstringQuery::like("input", "normal_row_41_")]],
                projection: Some(vec![0, 5]),
                ..ScanRequest::default()
            };
            let g = assert_parity(
                fx,
                remote,
                &format!("{name} point payload"),
                &point_payload,
                true,
            );
            assert!(
                g.reference > 0,
                "{name} point payload (remote={remote}): reference reads"
            );

            // An absent trace ID is pruned by the hot bloom: neither side reads data.
            let miss = || ScanRequest {
                id_lookups: vec![IdLookup::eq("trace_id", absent)],
                ..ScanRequest::default()
            };
            let g = assert_parity(fx, remote, &format!("{name} bloom miss"), &miss, true);
            assert_eq!(
                g,
                Gets {
                    machine: 0,
                    reference: 0
                },
                "{name} bloom miss (remote={remote})"
            );
        }
    }
}

#[test]
fn scan_machine_field_paths_map_projections_limit_desc_and_rg_indices() {
    // Nested `List<Struct<role, content>>`: field paths narrow the projection, and a substring on
    // the external `content` payload runs through the ancestor chain map.
    let nested = build_nested_fixture();
    for remote in [false, true] {
        let role_only = || ScanRequest {
            projection: Some(vec![1]),
            field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
            ..ScanRequest::default()
        };
        assert_parity(&nested, remote, "nested role only", &role_only, true);

        let content_hits = || substring_req("messages.content", "NEEDLE_HIT_", None, vec![0, 1]);
        let g = assert_parity(&nested, remote, "nested content hits", &content_hits, true);
        assert!(
            g.reference > 0,
            "nested content hits (remote={remote}): reference reads"
        );
    }

    // Flat map projections on the `metadata` column, and an RG subset.
    let flat = build_fixture(WriteProfile::L1Compact, false);
    for remote in [false, true] {
        for mode in [
            MapReadMode::KeysOnly,
            MapReadMode::Keys(vec!["env".to_owned()]),
            MapReadMode::Full,
        ] {
            let mk = move || {
                ScanRequest {
                    projection: Some(vec![0, 4]),
                    ..ScanRequest::default()
                }
                .with_map_mode("metadata", mode.clone())
            };
            assert_parity(&flat, remote, "map projection", &mk, true);
        }

        // The `.cetra` file fits the retained tail, so only the payload projection (the pack, 4.5 MB)
        // reads on a remote reader.
        let rg_subset = || ScanRequest {
            projection: Some(vec![0, 5]),
            rg_indices: Some(vec![1]),
            ..ScanRequest::default()
        };
        let g = assert_parity(&flat, remote, "rg subset", &rg_subset, true);
        assert!(
            g.reference > 0,
            "rg subset (remote={remote}): reference reads"
        );
    }

    // `limit` with `sort_desc_hint`, on sorted (monotonic: `desc_limit`) and shuffled layouts
    // (`remaining_limit` suppressed). `limit == 0` is `early_empty`: no GET on either side.
    for layout in [
        TsLayout::Sorted,
        TsLayout::Shuffled,
        TsLayout::ShuffledNullable,
    ] {
        let fx = build_fixture_with(WriteProfile::L1Compact, false, layout);
        for remote in [false, true] {
            let desc = || ScanRequest {
                projection: Some(vec![0, 2]),
                sort_desc_hint: true,
                limit: Some(50),
                ..ScanRequest::default()
            };
            assert_parity(&fx, remote, &format!("{layout:?} desc limit"), &desc, true);

            let asc = || ScanRequest {
                projection: Some(vec![0, 2]),
                limit: Some(50),
                ..ScanRequest::default()
            };
            assert_parity(&fx, remote, &format!("{layout:?} asc limit"), &asc, true);

            let zero = || ScanRequest {
                projection: Some(vec![0, 2]),
                limit: Some(0),
                ..ScanRequest::default()
            };
            let g = assert_parity(&fx, remote, &format!("{layout:?} limit 0"), &zero, true);
            assert_eq!(
                g,
                Gets {
                    machine: 0,
                    reference: 0
                },
                "{layout:?} limit 0 (remote={remote})"
            );
        }
    }
}

/// The CR01 layouts (external, embedded, mixed inline, no boundary row) scan unfiltered with full
/// payload projection and exact parity on both readers. Each layout reads its pack or file (GETs
/// on the reference are `> 0` on remote readers). This is the smoke test for the 2c-1.3c builders.
#[test]
fn cr01_fixture_layouts_scan_unfiltered_at_parity() {
    let layouts = [
        ("external", build_cr01_fixture(false)),
        ("embedded", build_cr01_fixture(true)),
        (
            "external, all payloads external",
            build_cr01_fixture_with(false, false, false),
        ),
    ];
    for (name, fx) in &layouts {
        for remote in [false, true] {
            // Parity only: these fixtures are small enough that the remote reference makes at most
            // 2 GETs (the external pack makes 0, it fits the retained tail), so the GET bound is
            // vacuous here. The 2c-1.3c CR01 remote cases need larger fixtures.
            let full = || ScanRequest::default();
            assert_parity(fx, remote, &format!("cr01 {name}"), &full, false);
        }
    }
}

// ---- 2c-1.3c ----

/// A named CNF request: name, clauses, projection, and the hit row whose payload is checked.
type CnfCase = (&'static str, Vec<Vec<SubstringQuery>>, Vec<usize>, usize);

/// [`build_cr01_fixture_with`] with `n` rows (inline rows and the 10 KiB row 3 on), the
/// remote-reading variant: `n` is a multiple of 8,192, so the pack exceeds the retained tail and
/// the reference reads it (2c-1.3c). Same row texts as [`build_cr01_fixture`].
fn c_build_big_cr01_fixture(embedded: bool, n: usize) -> Fixture {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("trace_tag", PhysicalType::Utf8, false),
            FormatField::new("day", PhysicalType::Date32, false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("input2", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let mut ids = Vec::with_capacity(n);
    let mut tags = Vec::with_capacity(n);
    let mut days = Vec::with_capacity(n);
    let mut inputs = Vec::with_capacity(n);
    for i in 0..n {
        ids.push(i as i64);
        tags.push(format!("trace_{:04}", i % 64));
        days.push((i % 30) as i32);
        inputs.push(if i % 16 == 0 {
            format!("in_{i:05}")
        } else if i == 3 || i % 500 == 1 {
            cr01_row_text(i)
        } else {
            format!("row_{i:06}_{}", cr01_words(i, 300))
        });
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
    let pack_id = [0x77u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned(), "input2".to_owned()];
    opts.mini_block_size = 1_024;
    opts.row_group_size = 8_192;
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 16 * 1024,
            codec: crate::format::Codec::Zstd,
            zstd_level: 1,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        },
    );
    if embedded {
        opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        let mut out = Vec::new();
        let mut writer =
            CetraWriter::new(Cursor::new(&mut out), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
        return Fixture {
            bytes: out,
            pack: None,
        };
    }
    let mut statam = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut statam),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    Fixture {
        bytes: statam,
        pack: Some((pack_id, pack_bytes)),
    }
}

/// The raw chunks of the external pack of `fx`, in chunk-id order.
fn c_pack_chunks(fx: &Fixture) -> Vec<Vec<u8>> {
    let (_, bytes) = fx.pack.as_ref().expect("an external pack");
    let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
    let ids: Vec<u32> = (0..reader.postscript().chunk_count).collect();
    let map = reader.read_chunks(&ids).unwrap();
    ids.iter()
        .map(|id| map.get(id).cloned().unwrap_or_default())
        .collect()
}

/// Byte offset of the first occurrence of `needle` in `hay`.
fn c_find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// A `len`-byte needle inside row 3 of `fx` (the 10 KiB row) that crosses a chunk boundary of the
/// external pack. The row's text is contiguous in the chunk stream, so a needle whose byte range
/// contains a boundary strictly inside it lies in no single chunk. The first one is proven below:
/// no chunk contains it, and it occurs in the chunk stream.
fn c_proven_straddle(fx: &Fixture, len: usize) -> String {
    let chunks = c_pack_chunks(fx);
    let stream: Vec<u8> = chunks.concat();
    let text = cr01_row_text(3);
    let pos = c_find(&stream, text.as_bytes()).expect("row 3 text in the chunk stream");
    let mut ends = Vec::with_capacity(chunks.len());
    let mut acc = 0usize;
    for c in &chunks {
        acc += c.len();
        ends.push(acc);
    }
    for off in 0..=text.len() - len {
        let (s, e) = (pos + off, pos + off + len);
        if ends.iter().any(|&b| s < b && b < e) {
            let needle = &text.as_bytes()[off..off + len];
            assert!(
                chunks.iter().all(|c| c_find(c, needle).is_none()),
                "straddle needle must be in no single chunk"
            );
            assert!(c_find(&stream, needle).is_some());
            return text[off..off + len].to_string();
        }
    }
    panic!("no {len}-byte needle of row 3 straddles a chunk boundary");
}

/// The first `len` bytes of hit row 1001 (`NEEDLE_HIT_1001_...`), a needle of the short or long
/// plan by its length.
fn c_hit_prefix(len: usize) -> String {
    cr01_row_text(1001)[..len].to_string()
}

#[test]
fn scan_machine_cr01_short_long_boundary_and_2byte_fallback() {
    let small = build_cr01_fixture(false);
    let small_embedded = build_cr01_fixture(true);
    let big = c_build_big_cr01_fixture(false, 32_768);

    // Needles of the plans: short (<= 64 B, LIKE and ILIKE), exact 64, long (> 64 B), a 70-byte
    // and a 100-byte needle that straddle a chunk boundary of the big pack (proven), the 2-byte
    // fallback, the non-probeable 3-byte fallback, and a needle that occurs nowhere.
    let small_cases: Vec<(&str, Vec<Vec<SubstringQuery>>)> = vec![
        (
            "short like",
            vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
        ),
        (
            "short ilike",
            vec![vec![SubstringQuery::ilike("input", "needle_hit_1001_")]],
        ),
        (
            "exact 64",
            vec![vec![SubstringQuery::like("input", c_hit_prefix(64))]],
        ),
        (
            "long 100",
            vec![vec![SubstringQuery::like("input", c_hit_prefix(100))]],
        ),
        ("two byte", vec![vec![SubstringQuery::like("input", "_9")]]),
        (
            "non-probeable",
            vec![vec![SubstringQuery::ilike("input", "~~~")]],
        ),
        (
            "zero hit",
            vec![vec![SubstringQuery::like("input", "ZZZ_NOT_IN_ANY_ROW_QQ")]],
        ),
    ];
    let straddle70 = c_proven_straddle(&big, 70);
    let straddle64 = c_proven_straddle(&big, 64);
    let straddle100 = c_proven_straddle(&big, 100);
    let big_cases: Vec<(&str, Vec<Vec<SubstringQuery>>)> = vec![
        (
            "short like",
            vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
        ),
        (
            "exact 64 straddle",
            vec![vec![SubstringQuery::like("input", straddle64.as_str())]],
        ),
        (
            "long 100 straddle",
            vec![vec![SubstringQuery::like("input", straddle100.as_str())]],
        ),
        (
            "straddle 70",
            vec![vec![SubstringQuery::like("input", straddle70.as_str())]],
        ),
        ("two byte", vec![vec![SubstringQuery::like("input", "_9")]]),
        (
            "non-probeable",
            vec![vec![SubstringQuery::ilike("input", "~~~")]],
        ),
        (
            "zero hit",
            vec![vec![SubstringQuery::like("input", "ZZZ_NOT_IN_ANY_ROW_QQ")]],
        ),
    ];

    // Parity with the reference on the small fixtures, local and remote.
    for (fx_name, fx) in [("external", &small), ("embedded", &small_embedded)] {
        for (name, subs) in &small_cases {
            for remote in [false, true] {
                let mk = || c_req(subs.clone(), vec![0, 1]);
                let g = assert_parity(fx, remote, &format!("cr01 {fx_name} {name}"), &mk, false);
                if name == &"zero hit" && !remote && fx_name == "external" {
                    assert_eq!(
                        g,
                        Gets {
                            machine: 0,
                            reference: 0
                        }
                    );
                }
            }
        }
    }
    // Pinned: the small embedded pack costs one cold GET on a remote reader, and nothing extra
    // for a needle that occurs nowhere (its header proves no match). The external pack is in the
    // retained tail, so both sides read nothing.
    let zero = || {
        c_req(
            vec![vec![SubstringQuery::like("input", "ZZZ_NOT_IN_ANY_ROW_QQ")]],
            vec![0, 1],
        )
    };
    assert_eq!(
        assert_parity(
            &small_embedded,
            true,
            "cr01 small embedded zero",
            &zero,
            false
        ),
        Gets {
            machine: 1,
            reference: 1
        }
    );
    assert_eq!(
        assert_parity(&small, true, "cr01 small external zero", &zero, false),
        Gets {
            machine: 0,
            reference: 0
        }
    );

    // The big external pack: every remote case reads on the reference (`reference > 0`), and the
    // machine never exceeds it.
    for (name, subs) in &big_cases {
        for remote in [false, true] {
            let mk = || c_req(subs.clone(), vec![0, 1]);
            let g = assert_parity(&big, remote, &format!("cr01 big {name}"), &mk, false);
            if remote && *name != "zero hit" {
                assert!(
                    g.reference > 0,
                    "cr01 big {name}: the reference must read the pack"
                );
            }
            if *name == "zero hit" {
                assert_eq!(
                    g,
                    Gets {
                        machine: 0,
                        reference: 0
                    }
                );
            }
            if name.contains("straddle") {
                let rows = flatten_rows(&run_machine(&big, remote, mk(), false).batches);
                assert!(
                    rows.iter().any(|r| r[0] == ScalarValue::Int64(3)),
                    "cr01 big {name} (remote={remote}): row 3 must match across the boundary"
                );
            }
        }
    }
}

/// A machine over `fx` with the same setup as [`run_machine`], returned unstarted with its
/// sources. Remote machines keep the retained tail a real caller would hold.
fn c_machine(
    fx: &Fixture,
    remote: bool,
    req: ScanRequest,
    with_ids: bool,
) -> (ScanMachine, Sources) {
    let src = Sources::new(fx, remote, false);
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(src.cetra.reader().as_ref());
    let retained = remote.then_some((tail_start, tail));
    let machine =
        ScanMachine::new(Arc::new(meta), remote, retained, req, with_ids).expect("machine new");
    (machine, src)
}

/// Answers one `NeedRanges` or `NeedPackOpen` step of `machine` from `reader` and `packs`.
fn c_answer(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    step: ScanStep,
) -> Result<(), FormatError> {
    match step {
        ScanStep::Done | ScanStep::Batch { .. } => Ok(()),
        ScanStep::NeedRanges { requests, .. } => {
            let mut responses = Vec::with_capacity(requests.len());
            for req in requests {
                let bufs = match req.target {
                    IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                    IoTarget::Pack(pack_id) => packs
                        .ok_or(FormatError::MissingPack { pack_id })?
                        .resolve(pack_id)?
                        .read_pack_ranges_raw(&req.ranges)?,
                };
                responses.push((req.target, bufs));
            }
            machine.feed_ranges(responses)
        }
        ScanStep::NeedPackOpen { packs: to_open } => {
            let opened = to_open
                .into_iter()
                .map(|req| {
                    let toc = packs
                        .and_then(|p| p.resolve(req.pack_id).ok())
                        .map(|pack| pack.opened_pack_toc());
                    (req.pack_id, toc)
                })
                .collect();
            machine.feed_pack_opens(opened)
        }
    }
}

/// Polls `machine` until it asks for bytes while in `state` (its `Debug` form names the state),
/// leaving that request pending: the next poll returns the same request. Returns `false` if the
/// scan ends first.
fn c_await(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    state: &str,
) -> bool {
    let tag = format!("state: \"{state}\"");
    for _ in 0..10_000 {
        let in_state = format!("{machine:?}").contains(&tag);
        match machine.poll(None, None).expect("poll before the wait") {
            ScanStep::Done | ScanStep::Batch { .. } => return false,
            step @ (ScanStep::NeedRanges { .. } | ScanStep::NeedPackOpen { .. }) => {
                if in_state {
                    return true;
                }
                c_answer(machine, reader, packs, step).expect("answer");
            }
        }
    }
    false
}

/// Drives `machine` to `Done`, answering every request from `reader` and `packs`, and collects
/// its batches with their row IDs.
fn c_finish(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
) -> Result<Batches, FormatError> {
    let mut out = Vec::new();
    loop {
        match machine.poll(None, None)? {
            ScanStep::Done => return Ok(out),
            ScanStep::Batch { batch, row_ids } => out.push((batch, row_ids)),
            step => c_answer(machine, reader, packs, step)?,
        }
    }
}

/// `ScanRequest` with the given CNF substring clauses, no limit, and the given projection.
fn c_req(substrings: Vec<Vec<SubstringQuery>>, projection: Vec<usize>) -> ScanRequest {
    ScanRequest {
        projection: Some(projection),
        substrings,
        ..ScanRequest::default()
    }
}

/// Drives a machine like [`c_finish`], counting its `NeedPackOpen` steps. `packs: None` answers
/// every pack open as unavailable (`drive_scan_sync` without a resolver).
fn c_drive_counting(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
) -> Result<(Batches, u64), FormatError> {
    let mut out = Vec::new();
    let mut opens = 0u64;
    loop {
        match machine.poll(None, None)? {
            ScanStep::Done => return Ok((out, opens)),
            ScanStep::Batch { batch, row_ids } => out.push((batch, row_ids)),
            step => {
                if let ScanStep::NeedPackOpen { ref packs } = step {
                    opens += packs.len() as u64;
                }
                c_answer(machine, reader, packs, step)?;
            }
        }
    }
}

#[test]
fn scan_machine_non_cr01_short_boundary_retained_dedup_empty_needle_and_missing_pack() {
    let big = c_build_big_cr01_fixture(false, 32_768);
    let straddle70 = c_proven_straddle(&big, 70);

    // Projected payload: the `input` column is projected, so CR01 is off and the 5c path runs.
    // The 70-byte needle straddles a chunk boundary; the OR clause reads both payload columns, so
    // the same chunks are retained for the second column (RetainedPackChunks dedup).
    // (name, clauses, projection, the hit row and its text).
    let projected: Vec<CnfCase> = vec![
        (
            "projected straddle",
            vec![vec![SubstringQuery::like("input", straddle70.as_str())]],
            vec![0, 3],
            3,
        ),
        (
            "projected short",
            vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
            vec![0, 3],
            501,
        ),
        (
            "or two columns",
            vec![vec![
                SubstringQuery::like("input", straddle70.as_str()),
                SubstringQuery::like("input2", straddle70.as_str()),
            ]],
            vec![0, 3, 4],
            3,
        ),
    ];
    for (name, subs, proj, hit) in &projected {
        let hit_text = cr01_row_text(*hit);
        for remote in [false, true] {
            let mk = || c_req(subs.clone(), proj.clone());
            let g = assert_parity(&big, remote, &format!("non-cr01 {name}"), &mk, false);
            if remote {
                assert!(
                    g.reference > 0,
                    "non-cr01 {name}: the reference must read the pack"
                );
            }
            let rows = flatten_rows(&run_machine(&big, remote, mk(), false).batches);
            // The hit row comes back with its full payload (the straddle is rebuilt across chunks).
            assert!(
                rows.iter().any(|r| r[0] == ScalarValue::Int64(*hit as i64)
                    && r[1..]
                        .iter()
                        .all(|v| *v == ScalarValue::Utf8(hit_text.clone()))),
                "non-cr01 {name} (remote={remote}): row {hit} must match with its payload"
            );
        }
    }

    // Empty needle: every row matches, and an unprojected scan needs no pack at all. The machine
    // opens no pack (0 NeedPackOpen steps) and runs with no resolver.
    for remote in [false, true] {
        let mk = || c_req(vec![vec![SubstringQuery::like("input", b"")]], vec![0, 1]);
        assert_parity(&big, remote, "empty needle", &mk, false);
        assert_eq!(
            run_machine(&big, remote, mk(), false).pack_gets,
            0,
            "empty needle reads no pack bytes (remote={remote})"
        );
        let (mut machine, src) = c_machine(&big, remote, mk(), false);
        src.reset();
        let (batches, opens) =
            c_drive_counting(&mut machine, src.cetra.reader().as_ref(), None).unwrap();
        assert_eq!(opens, 0, "empty needle opens no pack (remote={remote})");
        assert_eq!(
            src.gets().1,
            0,
            "empty needle reads no pack GET (remote={remote})"
        );
        assert_eq!(flatten_rows(&batches).len(), 32_768);
    }

    // No resolver, on an inline-only hit (row 1024) and on a needle that occurs nowhere. On this
    // fixture the external rows of the same mini-blocks need the pack to be ruled out, so the
    // reference and the machine both fail with `MissingPack`: the outcome must match.
    for remote in [false, true] {
        for (needle, proj) in [
            ("in_01024", vec![0, 3]),
            ("ZZZ_NOT_IN_ANY_ROW_QQ", vec![0, 1]),
        ] {
            let mk = || {
                c_req(
                    vec![vec![SubstringQuery::like("input", needle)]],
                    proj.clone(),
                )
            };
            let src = Sources::new(&big, remote, false);
            let reader = Arc::new(CetraReader::open(src.cetra.reader(), None).unwrap());
            let mut iter = reader.scan_iter(mk()).unwrap();
            let reference = iter.next_batch(None, None).map(|_| ());
            let (mut machine, src2) = c_machine(&big, remote, mk(), false);
            let machine_res =
                c_drive_counting(&mut machine, src2.cetra.reader().as_ref(), None).map(|_| ());
            assert!(
                matches!(reference, Err(FormatError::MissingPack { .. })),
                "{needle} (remote={remote}): reference {reference:?}"
            );
            assert!(
                matches!(machine_res, Err(FormatError::MissingPack { .. })),
                "{needle} (remote={remote}): machine {machine_res:?}"
            );
        }
    }

    // External chunks are needed and no pack is available: `MissingPack`, with one NeedPackOpen
    // for the pack (no duplicate after the unavailable answer).
    for remote in [false, true] {
        let mk = || {
            c_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
                vec![0, 3],
            )
        };
        let (mut machine, src) = c_machine(&big, remote, mk(), false);
        let reader = src.cetra.reader();
        let mut opens = 0u64;
        let err = loop {
            match machine.poll(None, None) {
                Ok(ScanStep::Batch { .. }) => {}
                Ok(ScanStep::Done) => panic!("the scan must need the pack (remote={remote})"),
                Ok(step) => {
                    if matches!(step, ScanStep::NeedPackOpen { .. }) {
                        opens += 1;
                    }
                    c_answer(&mut machine, reader.as_ref(), None, step).unwrap();
                }
                Err(e) => break e,
            }
        };
        assert!(
            matches!(err, FormatError::MissingPack { .. }),
            "got {err:?}"
        );
        assert_eq!(
            opens, 1,
            "one NeedPackOpen, not repeated after MissingPack (remote={remote})"
        );
    }
}

/// A cancelled flag.
fn c_cancelled() -> Arc<dyn CancelFlag> {
    let flag = Arc::new(AtomicCancelFlag::new());
    flag.cancel();
    flag
}

/// A `top_k` request over column `col_idx`.
fn c_top_k(col_idx: usize, descending: bool, limit: usize) -> ScanRequest {
    ScanRequest {
        top_k: Some(TopKSpec {
            col_idx,
            descending,
            limit,
        }),
        ..ScanRequest::default()
    }
}

/// A request on `build_fixture_with(L1Compact, external, Sorted)` with the `status == ERROR`
/// predicate, so Wave 1 reads the filter column; `payload` adds a payload substring, which runs
/// State 5 after Wave 1, and projects `input` (column 5) so Wave 2 reads it.
fn c_filtered_req(payload: bool) -> ScanRequest {
    ScanRequest {
        projection: Some(vec![0, 5]),
        predicates: vec![Predicate::new(
            "status",
            ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
        )],
        substrings: if payload {
            vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]]
        } else {
            Vec::new()
        },
        ..ScanRequest::default()
    }
}

/// A fixture for the batched narrow-to-zero branch: `name` (narrow trigram) holds `abc-<i>` on even
/// rows and `bcd-<i>` on odd rows, so every trigram of the needle `abcd` is in the row group while
/// no row contains it. `input` is an external payload with no hit. 256 rows, 96 per row group,
/// 32 per mini-block, so each row group has three surviving mini-blocks.
fn c_narrow_zero_fixture() -> Fixture {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 256usize;
    let names: Vec<String> = (0..n)
        .map(|i| {
            if i % 2 == 0 {
                format!("abc-{i}")
            } else {
                format!("bcd-{i}")
            }
        })
        .collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| format!("payload_{i}_{}", noise(i, 2_000)))
        .collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let input_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(name_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(input_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();
    let pack_id = [0x63u8; 16];
    let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 32;
    opts.row_group_size = 96;
    opts.narrow_trigram_cols = vec!["name".to_owned()];
    opts.payload_cols = vec!["input".to_owned()];
    let mut bytes = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut bytes),
            schema,
            opts,
            Some(&mut pack_builder),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack = Vec::new();
    pack_builder.finish(&mut pack).unwrap();
    Fixture {
        bytes,
        pack: Some((pack_id, pack)),
    }
}

#[test]
fn scan_machine_batched_narrow_to_zero_reads_no_pack() {
    // Narrow CNF clause `name LIKE 'abcd'` (no row matches; the trigrams are all present), and a
    // payload clause with no hit. The batched follow-up runs the narrow stage over every surviving
    // mini-block, empties them all, and returns without a pack. Not observed directly: the branch
    // is reached by construction (no limit, three mini-blocks per row group), see the report.
    let fx = c_narrow_zero_fixture();
    let mk = || {
        c_req(
            vec![
                vec![SubstringQuery::like("name", "abcd")],
                vec![SubstringQuery::like("input", "NEEDLE_HIT_")],
            ],
            vec![0, 1],
        )
    };
    for remote in [false, true] {
        assert_parity(&fx, remote, "batched narrow to zero", &mk, true);
        let reference = run_reference(&fx, remote, mk(), true, false);
        assert_eq!(
            reference.pack_gets, 0,
            "the reference reads no pack (remote={remote})"
        );
        let (mut machine, src) = c_machine(&fx, remote, mk(), false);
        let resolver = Arc::clone(&src.resolver);
        src.reset();
        let (batches, opens) =
            c_drive_counting(&mut machine, src.cetra.reader().as_ref(), Some(&*resolver)).unwrap();
        assert!(flatten_rows(&batches).is_empty());
        // One open of the pack for the payload pre-probe (its header and TOC, not data GETs).
        assert_eq!(
            opens, 1,
            "the pre-probe opens the pack once (remote={remote})"
        );
        assert_eq!(src.gets().1, 0, "no pack data GET (remote={remote})");
    }
}

#[test]
fn scan_machine_and_take_cancel_budget_rollback_and_protocol_errors() {
    let filtered = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let top_k_fx = build_fixture_with(WriteProfile::L0Fast, false, TsLayout::Shuffled);

    // Cancellation while the machine awaits bytes in each state: the next poll fails with
    // `Cancelled`. `c_await` returns true only when the state really asked for bytes.
    // The remote filtered scan reads its filter column from the retained tail, so Wave 1 and
    // Wave 2 await bytes on a local reader; the payload follow-up awaits the pack on a remote one.
    let cases: Vec<(&str, &Fixture, bool, ScanRequest)> = vec![
        ("RgWave1", &filtered, false, c_filtered_req(false)),
        ("RgWave1Followup", &filtered, true, c_filtered_req(true)),
        ("RgWave2", &filtered, false, c_filtered_req(false)),
        ("TopKScanRg", &top_k_fx, true, c_top_k(0, true, 40)),
        ("TopKTake", &top_k_fx, true, c_top_k(0, true, 40)),
    ];
    for (state, fx, remote, req) in cases {
        let (mut machine, src) = c_machine(fx, remote, req, true);
        let resolver = Arc::clone(&src.resolver);
        assert!(
            c_await(
                &mut machine,
                src.cetra.reader().as_ref(),
                Some(&*resolver),
                state
            ),
            "{state}: the machine never awaited bytes there"
        );
        let cancelled = c_cancelled();
        assert!(
            matches!(
                machine.poll(Some(&cancelled), None),
                Err(FormatError::Cancelled)
            ),
            "{state}: cancel must fail with Cancelled"
        );
    }

    // Cancellation of a take, mid-way: after its first request is fed, the next poll is `Cancelled`.
    // (`TakeRowsMachine::poll` returns a pending request without checking the flag first; see the
    // report for the `ScanMachine` divergence. Not asserted here.)
    {
        let (src, _) = (Counted::open(&filtered.bytes, true, false), ());
        let meta = open_meta(src.reader().as_ref()).meta;
        let mut take = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &[3, 500, 1_000],
            ScanRequest {
                projection: Some(vec![0, 5]),
                ..ScanRequest::default()
            },
        )
        .unwrap();
        let ScanStep::NeedRanges { requests, .. } = take.poll(None, None).unwrap() else {
            panic!("the take awaits its first range");
        };
        let responses = requests
            .into_iter()
            .map(|req| (req.target, src.reader().read_ranges(&req.ranges).unwrap()))
            .collect();
        take.feed_ranges(responses).unwrap();
        // Mid-take: the next step after a feed observes the flag before any further work.
        let cancelled = c_cancelled();
        assert!(matches!(
            take.poll(Some(&cancelled), None),
            Err(FormatError::Cancelled)
        ));
    }

    // Budget: a streaming scan that does not fit the budget fails with `MemoryExceeded`, and the
    // budget goes back to the size it had before the drive (`PRE`, reserved by the caller).
    const PRE: usize = 1_000;
    let req = || ScanRequest {
        projection: Some(vec![0, 5]),
        ..ScanRequest::default()
    };
    let (mut machine, src) = c_machine(&filtered, true, req(), false);
    let mut all = FixedMemoryBudget::new(usize::MAX);
    let batches = drive_scan_sync(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&*src.resolver),
        None,
        Some(&mut all),
    )
    .unwrap();
    assert!(
        batches.len() >= 2,
        "the streaming scan yields several batches"
    );
    let total = all.size();
    let (mut machine, src) = c_machine(&filtered, true, req(), false);
    let mut tight = FixedMemoryBudget::new(total + PRE - 1);
    tight.try_grow(PRE).unwrap();
    let err = drive_scan_sync(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&*src.resolver),
        None,
        Some(&mut tight),
    )
    .unwrap_err();
    assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
    assert_eq!(
        tight.size(),
        PRE,
        "a failed streaming scan returns to its entry size"
    );

    // The same on a take: its rows do not fit, so the take fails and the budget goes back to `PRE`.
    let take_req = || ScanRequest {
        projection: Some(vec![0, 5]),
        ..ScanRequest::default()
    };
    let row_ids: Vec<u64> = (0..1_500).step_by(3).collect();
    let mk_take = || {
        let src = Sources::new(&filtered, false, false);
        let meta = open_meta(src.cetra.reader().as_ref()).meta;
        let take = TakeRowsMachine::new(Arc::new(meta), false, None, &row_ids, take_req()).unwrap();
        (take, src)
    };
    let (mut take, src) = mk_take();
    let mut all = FixedMemoryBudget::new(usize::MAX);
    let taken = drive_take_sync(
        &mut take,
        src.cetra.reader().as_ref(),
        Some(&*src.resolver),
        None,
        Some(&mut all),
    )
    .unwrap();
    // This take yields one batch: the 500 rows of 16 row groups fit one batch. A multi-batch take
    // needs a result over the wave split (128 MiB), which this fixture does not reach.
    assert_eq!(taken.len(), 1, "the take yields one batch on this fixture");
    let total = all.size();
    let (mut take, src) = mk_take();
    let mut tight = FixedMemoryBudget::new(total + PRE - 1);
    tight.try_grow(PRE).unwrap();
    let err = drive_take_sync(
        &mut take,
        src.cetra.reader().as_ref(),
        Some(&*src.resolver),
        None,
        Some(&mut tight),
    )
    .unwrap_err();
    assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
    assert_eq!(tight.size(), PRE, "a failed take returns to its entry size");

    // `top_k` out of memory with a non-zero budget at entry: the take reservations roll back to
    // the entry size, not to zero.
    let (mut machine, src) = c_machine(&top_k_fx, true, c_top_k(0, false, 300), true);
    let mut tight = FixedMemoryBudget::new(PRE + 64);
    tight.try_grow(PRE).unwrap();
    let err = drive_scan_sync(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&*src.resolver),
        None,
        Some(&mut tight),
    )
    .unwrap_err();
    assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
    assert_eq!(
        tight.size(),
        PRE,
        "a failed top_k returns to the entry size"
    );

    // Protocol errors on a scan awaiting `.cetra` bytes: a wrong target, a wrong buffer count and
    // a wrong buffer length are refused, the request stays pending, and the correct feed then
    // completes the scan with the reference's rows.
    let (mut machine, src) = c_machine(&filtered, false, c_filtered_req(false), false);
    let reader = src.cetra.reader();
    let resolver = Arc::clone(&src.resolver);
    assert!(c_await(
        &mut machine,
        reader.as_ref(),
        Some(&*resolver),
        "RgWave1"
    ));
    let ScanStep::NeedRanges { mut requests, .. } = machine.poll(None, None).unwrap() else {
        panic!("the awaited request is still pending");
    };
    assert_eq!(requests.len(), 1);
    let req = requests.pop().unwrap();
    let (target, ranges) = (req.target, req.ranges);
    assert_eq!(target, IoTarget::Cetra);
    let bufs = reader.read_ranges(&ranges).unwrap();
    assert!(matches!(
        machine.feed_ranges(vec![(IoTarget::Pack([9; 16]), bufs.clone())]),
        Err(FormatError::Corrupt { .. })
    ));
    assert!(matches!(
        machine.feed_ranges(vec![(IoTarget::Cetra, Vec::new())]),
        Err(FormatError::Corrupt { .. })
    ));
    let mut short = bufs.clone();
    short[0] = short[0].slice(..short[0].len() - 1);
    assert!(matches!(
        machine.feed_ranges(vec![(IoTarget::Cetra, short)]),
        Err(FormatError::Corrupt { .. })
    ));
    match machine.poll(None, None).unwrap() {
        ScanStep::NeedRanges { requests: r2, .. } => assert!(
            r2.len() == 1 && r2[0].target == IoTarget::Cetra && r2[0].ranges == ranges,
            "the same request stays pending"
        ),
        other => panic!("expected the pending request, got {other:?}"),
    }
    machine.feed_ranges(vec![(IoTarget::Cetra, bufs)]).unwrap();
    let got = c_finish(&mut machine, reader.as_ref(), Some(&*resolver)).unwrap();
    let expected = run_reference(&filtered, false, c_filtered_req(false), false, false);
    assert_eq!(flatten_rows(&got), flatten_rows(&expected.batches));
    assert!(matches!(machine.poll(None, None).unwrap(), ScanStep::Done));
    assert!(matches!(machine.poll(None, None).unwrap(), ScanStep::Done));

    // A wrong pack id in `feed_pack_opens` is refused and the pending open survives.
    let (mut machine, src) = c_machine(&filtered, false, c_filtered_req(true), false);
    let reader = src.cetra.reader();
    let resolver = Arc::clone(&src.resolver);
    let pending = loop {
        match machine.poll(None, None).unwrap() {
            ScanStep::NeedPackOpen { mut packs } => {
                assert_eq!(packs.len(), 1);
                break packs.pop().unwrap().pack_id;
            }
            ScanStep::Done => panic!("the payload scan must open its pack"),
            step => c_answer(&mut machine, reader.as_ref(), Some(&*resolver), step).unwrap(),
        }
    };
    assert!(matches!(
        machine.feed_pack_opens(vec![([0xEE; 16], None)]),
        Err(FormatError::Corrupt { .. })
    ));
    let ScanStep::NeedPackOpen { packs } = machine.poll(None, None).unwrap() else {
        panic!("the pending pack open stays pending");
    };
    assert_eq!(packs.len(), 1);
    let pack_id = packs[0].pack_id;
    assert_eq!(pack_id, pending);
    let opened = resolver.resolve(pack_id).unwrap().opened_pack_toc();
    machine
        .feed_pack_opens(vec![(pack_id, Some(opened))])
        .unwrap();
    let got = c_finish(&mut machine, reader.as_ref(), Some(&*resolver)).unwrap();
    let expected = run_reference(&filtered, false, c_filtered_req(true), false, false);
    assert_eq!(flatten_rows(&got), flatten_rows(&expected.batches));

    // A wrong buffer count inside `TopKTake` fails the machine: its next poll is `Corrupt`.
    let (mut machine, src) = c_machine(&top_k_fx, true, c_top_k(0, true, 40), true);
    let resolver = Arc::clone(&src.resolver);
    assert!(c_await(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&*resolver),
        "TopKTake"
    ));
    let ScanStep::NeedRanges { mut requests, .. } = machine.poll(None, None).unwrap() else {
        panic!("TopKTake awaits bytes");
    };
    assert_eq!(requests.len(), 1);
    let target = requests.pop().unwrap().target;
    assert!(matches!(
        machine.feed_ranges(vec![(target, Vec::new())]),
        Err(FormatError::Corrupt { .. })
    ));
    assert!(format!("{machine:?}").contains("Failed"));
    assert!(matches!(
        machine.poll(None, None),
        Err(FormatError::Corrupt { .. })
    ));
}

// ---- 2c-1.3b ----

/// Rows of [`b_build_topk_fixture`]: 313 row groups of 96 rows (the last one holds 48).
const B_TOPK_ROWS: usize = 30_000;

/// Row group of [`b_build_topk_fixture`] whose `start_time` is NULL in every row (its best bound is
/// `None`), away from the first and last row groups.
const B_TOPK_NULL_RG: usize = 50;

/// `start_time` (order column, shuffled, with NULLs), a spilled lazy Dict column `big_dict` and an
/// external payload `input` of 300-byte rows (1 row in 1,000 holds `NEEDLE_HIT_<row>_`). Row groups of 96 rows
/// overlap on `start_time`. NULLs: every 11th row, and row group [`B_TOPK_NULL_RG`].
///
/// The order column cannot be the spilled dict: top_k rejects Utf8 order columns, and the writer
/// gives Int64 columns no file dict (probed). So the spilled dict is a side column.
fn b_build_topk_fixture() -> Fixture {
    use crate::format::{DEFAULT_TAIL_HINT, LazyIndexKind};

    let n = B_TOPK_ROWS;
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("start_time", PhysicalType::timestamp_utc(), true),
        FormatField::new("big_dict", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let distinct_count = 7_500usize;
    let mut ts = Vec::with_capacity(n);
    let mut nulls = Vec::with_capacity(n);
    let mut dict_vals: Vec<String> = Vec::with_capacity(n);
    let mut inputs: Vec<String> = Vec::with_capacity(n);
    for i in 0..n {
        let slot = (i * 7_919) % n;
        ts.push(10_000 + slot as i64 * 100);
        nulls.push(!(i % 11 == 0 || (i / 96) == B_TOPK_NULL_RG));
        dict_vals.push(noise(i % distinct_count, 60));
        // 300 bytes: above `INLINE_PAYLOAD_THRESHOLD` (256), so every row is an external chunk.
        inputs.push(if i % 1_000 == 7 {
            format!("NEEDLE_HIT_{i}_{}", noise(i, 300))
        } else {
            format!("row_{i}_{}", noise(i + n, 300))
        });
    }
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
                    Some(Bitmap::from_bools(&nulls)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(dict_vals.iter().map(String::as_str)).unwrap(),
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

    let pack_id = [0x61u8; 16];
    let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned()];
    opts.row_group_size = 96;
    opts.mini_block_size = 32;
    opts.bloom_cols.clear();
    opts.hot_bloom_col = None;
    let mut file = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut file),
            Arc::clone(&schema),
            opts,
            Some(&mut pack_builder),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack = Vec::new();
    pack_builder.finish(&mut pack).unwrap();

    // The spilled Dict index of `big_dict` lies before the tail prefetch floor.
    let mut probe_opts = WriteOptions::new(WriteProfile::L1Compact);
    probe_opts.bloom_cols.clear();
    probe_opts.hot_bloom_col = None;
    let mut probe = Vec::new();
    let dict_only = FormatSchema::try_new_arc(vec![FormatField::new(
        "big_dict",
        PhysicalType::Utf8,
        false,
    )])
    .unwrap();
    let dict_batch = DecodedBatch::try_new_all(
        Arc::clone(&dict_only),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(dict_vals.iter().map(String::as_str)).unwrap(),
                ),
                None,
            )
            .unwrap(),
        )],
        n,
    )
    .unwrap();
    let mut dict_writer =
        CetraWriter::new(Cursor::new(&mut probe), dict_only, probe_opts, None).unwrap();
    dict_writer.write_batch(&dict_batch).unwrap();
    let (_, dict_stats, dict_meta, _) = dict_writer.finish_with_meta().unwrap();
    assert!(dict_stats.lazy_index_bytes > u64::from(DEFAULT_TAIL_HINT));
    let floor = dict_meta
        .file_len
        .saturating_sub(u64::from(DEFAULT_TAIL_HINT));
    let dict_entry = dict_meta
        .lazy_dir
        .iter()
        .find(|e| e.kind == LazyIndexKind::Dict)
        .expect("spilled Dict entry");
    assert!(dict_entry.offset < floor, "the Dict index must spill");

    Fixture {
        bytes: file,
        pack: Some((pack_id, pack)),
    }
}

/// The step counts of driving a [`ScanMachine`] by hand, and the GETs of the run.
#[derive(Debug)]
struct BSteps {
    need_ranges: usize,
    need_ranges_pack: usize,
    need_pack_open: usize,
    batches: usize,
    rows: usize,
    machine_gets: u64,
}

/// Drives a [`ScanMachine`] over `fx` by hand (no `drive_scan_sync`), counting each step kind.
/// `remote` selects the simulated S3 reader for both sides. The machine's opens are not counted.
fn b_machine_steps(fx: &Fixture, remote: bool, req: ScanRequest) -> BSteps {
    let src = Sources::new(fx, remote, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    src.reset();
    let retained = remote.then_some((tail_start, tail));
    let mut machine = ScanMachine::new(Arc::new(meta), remote, retained, req, false).unwrap();
    let packs: &dyn PackResolver = &*src.resolver;
    let mut steps = BSteps {
        need_ranges: 0,
        need_ranges_pack: 0,
        need_pack_open: 0,
        batches: 0,
        rows: 0,
        machine_gets: 0,
    };
    loop {
        match machine.poll(None, None).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { batch, .. } => {
                steps.batches += 1;
                steps.rows += batch.compact().unwrap().num_rows();
            }
            ScanStep::NeedRanges { requests, .. } => {
                steps.need_ranges += 1;
                let mut responses = Vec::with_capacity(requests.len());
                for req in requests {
                    let bufs = match req.target {
                        IoTarget::Cetra => cetra.read_ranges(&req.ranges).unwrap(),
                        IoTarget::Pack(pack_id) => {
                            steps.need_ranges_pack += 1;
                            packs
                                .resolve(pack_id)
                                .unwrap()
                                .read_pack_ranges_raw(&req.ranges)
                                .unwrap()
                        }
                    };
                    responses.push((req.target, bufs));
                }
                machine.feed_ranges(responses).unwrap();
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                steps.need_pack_open += 1;
                let opened = to_open
                    .into_iter()
                    .map(|req| {
                        let toc = packs
                            .resolve(req.pack_id)
                            .ok()
                            .map(|pack| pack.opened_pack_toc());
                        (req.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).unwrap();
            }
        }
    }
    let (cetra_gets, pack_gets) = src.gets();
    steps.machine_gets = cetra_gets + pack_gets;
    steps
}

/// The `(encoding, codec, first body byte)` of each block of the column `name` in every row group,
/// read from the file bytes. The first body byte of a split-inline payload-refs block is
/// `PAYLOAD_REFS_MODE_SPLIT_INLINE` (3).
fn b_block_modes(
    fx: &Fixture,
    name: &str,
) -> Vec<(crate::format::Encoding, crate::format::Codec, u8)> {
    let src = Counted::open(&fx.bytes, false, true);
    let OpenedCetraMeta { meta, .. } = open_meta(src.reader().as_ref());
    let pidx = meta
        .schema_meta
        .schema
        .fields()
        .iter()
        .position(|f| f.name == name)
        .expect("column");
    let reader = src.reader();
    let mut out = Vec::new();
    for rg in 0..meta.rg_dir.len() {
        for blk in meta.rg_blocks(pidx, rg) {
            let start = blk.offset + crate::format::BLOCK_FRAME_HEADER_LEN as u64;
            let first = reader
                .read_range(start..start + 1)
                .unwrap()
                .first()
                .copied()
                .unwrap_or(0);
            out.push((blk.encoding, blk.codec, first));
        }
    }
    out
}

/// The SplitInline fixture: 8,192 L1Compact rows in one row group of eight 1,024-row mini-blocks.
/// `input` is an external payload whose blocks mix inline rows (even rows, `in_<row>_` and 200
/// bytes of words, which stay under `INLINE_PAYLOAD_THRESHOLD`) and chunk rows, so each block is
/// split-inline. The inline stream alone is larger than the retained tail. Rows 1, 501, ... hold `NEEDLE_HIT_<row>_`. The texts come
/// from the 64-word vocabulary, so frames are trigram-indexed, and each row is about 1 KiB, so the
/// pack exceeds the retained tail. `trace_tag` has a narrow trigram index.
fn b_build_split_inline_fixture() -> Fixture {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("trace_tag", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let n = 8_192usize;
    let mut tags = Vec::with_capacity(n);
    let mut inputs = Vec::with_capacity(n);
    for i in 0..n {
        tags.push(format!("trace_{:04}", i % 64));
        inputs.push(if i % 2 == 0 {
            // Inline (under the 256-byte threshold): about 4,096 x 213 bytes in the `.cetra` file.
            format!("in_{i:05}_{}", cr01_words(i, 200))
        } else if i % 500 == 1 {
            format!("NEEDLE_HIT_{i}_{}", cr01_words(i, 1_024))
        } else {
            format!("row_{i:06}_{}", cr01_words(i, 1_024))
        });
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
    let pack_id = [0x62u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned()];
    opts.mini_block_size = 1_024;
    opts.row_group_size = 8_192;
    opts.narrow_trigram_cols = vec!["trace_tag".to_owned()];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 16 * 1024,
            codec: crate::format::Codec::Zstd,
            zstd_level: 1,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        },
    );
    let mut statam = Vec::new();
    {
        let mut writer = CetraWriter::new(
            Cursor::new(&mut statam),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    Fixture {
        bytes: statam,
        pack: Some((pack_id, pack_bytes)),
    }
}

fn b_topk_req(col_idx: usize, descending: bool, limit: usize) -> ScanRequest {
    ScanRequest {
        top_k: Some(TopKSpec {
            col_idx,
            descending,
            limit,
        }),
        ..ScanRequest::default()
    }
}

fn b_status_error(req: ScanRequest) -> ScanRequest {
    ScanRequest {
        predicates: vec![Predicate::new(
            "status",
            ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
        )],
        ..req
    }
}

#[test]
fn scan_machine_local_embedded_time_range_and_payload_sub_no_pre_open() {
    let fx = build_fixture(WriteProfile::L1Compact, true);
    // Sorted `start_time` is `10_000 + row * 100`: rows 300..=900. The substring hits rows 0 mod
    // 15, so 41 rows (300, 315, ..., 900) survive both filters.
    let mk = || ScanRequest {
        time_range: crate::reader::TimeRange {
            column: Some("start_time".to_owned()),
            min_ns: Some(10_000 + 300 * 100),
            max_ns: Some(10_000 + 900 * 100),
        },
        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
        projection: Some(vec![0, 5]),
        ..ScanRequest::default()
    };
    let g = assert_parity(&fx, false, "local embedded time+payload", &mk, true);
    assert!(g.reference > 0, "the reference must read the embedded pack");
    let steps = b_machine_steps(&fx, false, mk());
    assert_eq!(steps.need_pack_open, 0, "an embedded pack is never opened");
    assert_eq!(steps.rows, 41, "time range and payload substring rows");
    assert!(
        steps.machine_gets > 0,
        "the machine must read the embedded pack"
    );
}

#[test]
fn b_topk_fixture_has_the_shape_the_case_needs() {
    let fx = b_build_topk_fixture();
    let src = Counted::open(&fx.bytes, false, true);
    let OpenedCetraMeta { meta: src_meta, .. } = open_meta(src.reader().as_ref());
    // Row group 50 is NULL in every `start_time` row (best bound None); its neighbours are not.
    let ts = src_meta
        .schema_meta
        .schema
        .fields()
        .iter()
        .position(|f| f.name == "start_time")
        .expect("start_time");
    let null_rg = src_meta.rg_blocks(ts, B_TOPK_NULL_RG);
    assert!(
        null_rg
            .iter()
            .all(|b| u32::from(b.null_count) == u32::from(b.row_count)),
        "row group {B_TOPK_NULL_RG} must be all NULL"
    );
    for rg in [B_TOPK_NULL_RG - 1, B_TOPK_NULL_RG + 1] {
        assert!(
            src_meta
                .rg_blocks(ts, rg)
                .iter()
                .any(|b| u32::from(b.null_count) < u32::from(b.row_count)),
            "row group {rg} must hold values"
        );
    }
    assert_eq!(src_meta.rg_dir.len(), B_TOPK_ROWS.div_ceil(96));
}

/// A top_k case: its name, its request, and the rows it must return.
type BCase = (&'static str, Box<dyn Fn() -> ScanRequest>, usize);

#[test]
fn scan_machine_top_k_overlapping_rgs_lazy_dict_nulls_and_payload_sub() {
    let fx = b_build_topk_fixture();
    // Each case: (name, request, expected rows). A substring keeps the 30 `NEEDLE_HIT_` rows, so
    // `k` above 30 returns 30; NULL `start_time`s sort last and fill the tail when `k` exceeds
    // the non-NULL rows (about 27,000), which `k = 28_000` does.
    let needle = || vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]];
    let cases: Vec<BCase> = vec![
        ("asc 7", Box::new(|| b_topk_req(0, false, 7)), 7),
        ("desc 7", Box::new(|| b_topk_req(0, true, 7)), 7),
        ("asc 2000", Box::new(|| b_topk_req(0, false, 2_000)), 2_000),
        (
            "desc 28000 NULLs last",
            Box::new(|| b_topk_req(0, true, 28_000)),
            28_000,
        ),
        (
            "desc 50, lazy dict projected",
            Box::new(|| ScanRequest {
                projection: Some(vec![0, 1]),
                ..b_topk_req(0, true, 50)
            }),
            50,
        ),
        (
            "desc 20, payload sub projected",
            Box::new(move || ScanRequest {
                projection: Some(vec![0, 2]),
                substrings: needle(),
                ..b_topk_req(0, true, 20)
            }),
            20,
        ),
        (
            "asc 20, payload sub not projected",
            Box::new(move || ScanRequest {
                projection: Some(vec![0, 1]),
                substrings: needle(),
                ..b_topk_req(0, false, 20)
            }),
            20,
        ),
        (
            "desc 2000, payload sub, all matches",
            Box::new(move || ScanRequest {
                projection: Some(vec![0, 2]),
                substrings: needle(),
                ..b_topk_req(0, true, 2_000)
            }),
            30,
        ),
        (
            "asc 20, req.limit 5 caps the spec",
            Box::new(|| ScanRequest {
                limit: Some(5),
                ..b_topk_req(0, false, 20)
            }),
            5,
        ),
        (
            "asc 20, count only",
            Box::new(|| ScanRequest {
                projection: Some(vec![]),
                ..b_topk_req(0, false, 20)
            }),
            20,
        ),
    ];
    for remote in [false, true] {
        for (name, mk, expected_rows) in &cases {
            let label = format!("b top_k {name}");
            let g = assert_parity(&fx, remote, &label, mk.as_ref(), true);
            let rows = b_machine_steps(&fx, remote, mk()).rows;
            assert_eq!(rows, *expected_rows, "{label} (remote={remote}): row count");
            let reads_pack_or_dict = name.contains("payload") || name.contains("lazy dict");
            if remote && reads_pack_or_dict {
                assert!(
                    g.reference > 0,
                    "{label}: the remote reference must read ({g:?})"
                );
            }
        }
    }
}

#[test]
fn b_top_k_overlapping_candidates_share_one_need_ranges() {
    // Count only: no payload is read, so Phase 2 issues no range and every NeedRanges is Phase 1.
    // Shuffled `start_time` makes every row group overlap the first candidate, so the shared wave
    // covers them all.
    let fx = b_build_topk_fixture();
    for remote in [false, true] {
        for k in [20usize, 2_000] {
            let req = || ScanRequest {
                projection: Some(vec![]),
                ..b_topk_req(0, true, k)
            };
            let steps = b_machine_steps(&fx, remote, req());
            assert_eq!(
                steps.need_ranges, 1,
                "remote={remote} k={k}: the shared Phase-1 wave is one NeedRanges"
            );
            assert_eq!(steps.need_ranges_pack, 0);
            assert_eq!(steps.rows, k);
            let g = assert_parity(&fx, remote, "b shared wave", &req, true);
            assert!(steps.machine_gets <= g.reference);
        }
    }
}

#[test]
fn b_top_k_take_rolls_back_to_a_nonzero_reservation() {
    // The budget already holds 1,000 bytes when the scan starts, and its cap leaves 1 byte for the
    // Phase-2 take. The take's growth fails, and the machine must give back exactly its own
    // reservations: the size must return to 1,000, not to 0.
    let fx = b_build_topk_fixture();
    for remote in [false, true] {
        let src = Sources::new(&fx, remote, false);
        let cetra = src.cetra.reader();
        let OpenedCetraMeta {
            meta,
            tail_start,
            tail,
        } = open_meta(cetra.as_ref());
        let retained = remote.then_some((tail_start, tail));
        let mut machine = ScanMachine::new(
            Arc::new(meta),
            remote,
            retained,
            ScanRequest {
                projection: Some(vec![0, 2]),
                ..b_topk_req(0, true, 40)
            },
            false,
        )
        .unwrap();
        let mut budget = FixedMemoryBudget::new(1_001);
        MemoryBudget::try_grow(&mut budget, 1_000).unwrap();
        let packs: &dyn PackResolver = &*src.resolver;
        let (err, last_state) = loop {
            let state = format!("{machine:?}");
            match machine.poll(None, Some(&mut budget)) {
                Ok(ScanStep::NeedRanges { requests, .. }) => {
                    let mut responses = Vec::with_capacity(requests.len());
                    for req in requests {
                        let bufs = match req.target {
                            IoTarget::Cetra => cetra.read_ranges(&req.ranges).unwrap(),
                            IoTarget::Pack(pack_id) => packs
                                .resolve(pack_id)
                                .unwrap()
                                .read_pack_ranges_raw(&req.ranges)
                                .unwrap(),
                        };
                        responses.push((req.target, bufs));
                    }
                    machine.feed_ranges(responses).unwrap();
                }
                Ok(ScanStep::NeedPackOpen { packs: to_open }) => {
                    let opened = to_open
                        .into_iter()
                        .map(|req| {
                            let toc = packs.resolve(req.pack_id).ok().map(|p| p.opened_pack_toc());
                            (req.pack_id, toc)
                        })
                        .collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
                Ok(other) => {
                    panic!("remote={remote}: expected the take to run out of memory, got {other:?}")
                }
                Err(e) => break (e, state),
            }
        };
        assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
        assert!(
            last_state.contains("TopKTake"),
            "the failing poll must run in TopKTake, was {last_state}"
        );
        assert_eq!(
            MemoryBudget::size(&budget),
            1_000,
            "remote={remote}: rollback to res_before (1,000), not to 0"
        );
    }
}

#[test]
fn scan_machine_split_inline_l0p2_folded_p2_and_mixed_nested_clauses() {
    // (a) SplitInline: every block of `input` must be a split-inline payload-refs block (mode 3).
    let split = b_build_split_inline_fixture();
    let modes = b_block_modes(&split, "input");
    assert_eq!(modes.len(), 8, "eight 1,024-row mini-blocks");
    assert!(
        modes.iter().all(|(_, _, mode)| *mode == 3),
        "every block must be SplitInline, got {modes:?}"
    );
    let needle = || ScanRequest {
        projection: Some(vec![0, 2]),
        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
        ..ScanRequest::default()
    };
    // Rows 1, 501, ..., 8001 hold the needle (17 rows; they are odd, so never inline).
    let limited = || ScanRequest {
        limit: Some(3),
        ..needle()
    };
    // Narrow trigram on `trace_tag` ORed with the payload substring: `trace_0007` is 128 rows
    // (row 7 mod 64), `NEEDLE_HIT_1_` is row 1 only, so 129 rows.
    let mixed = || ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![
            SubstringQuery::like("trace_tag", "trace_0007"),
            SubstringQuery::like("input", "NEEDLE_HIT_1_"),
        ]],
        ..ScanRequest::default()
    };
    // `in_00` occurs only in the inline rows (even rows below 1,000: 500 rows) and in no chunk, so
    // every packed frame short-circuits and the inline fast path runs.
    let inline_only = || ScanRequest {
        projection: Some(vec![0, 2]),
        substrings: vec![vec![SubstringQuery::like("input", "in_00")]],
        ..ScanRequest::default()
    };
    let inline_only_limited = || ScanRequest {
        limit: Some(3),
        ..inline_only()
    };
    for remote in [false, true] {
        let g = assert_parity(
            &split,
            remote,
            "split-inline inline-only",
            &inline_only,
            true,
        );
        assert_eq!(b_machine_steps(&split, remote, inline_only()).rows, 500);
        if remote {
            assert!(g.reference > 0, "inline-only: remote reference reads");
        }
        assert_parity(
            &split,
            remote,
            "split-inline inline-only limit 3",
            &inline_only_limited,
            true,
        );
        assert_eq!(
            b_machine_steps(&split, remote, inline_only_limited()).rows,
            3
        );
    }
    for remote in [false, true] {
        let g = assert_parity(&split, remote, "split-inline needle", &needle, true);
        assert_eq!(b_machine_steps(&split, remote, needle()).rows, 17);
        if remote {
            assert!(
                g.reference > 0,
                "split-inline needle: remote reference reads"
            );
        }
        assert_parity(
            &split,
            remote,
            "split-inline needle limit 3",
            &limited,
            true,
        );
        assert_eq!(b_machine_steps(&split, remote, limited()).rows, 3);
        let g = assert_parity(
            &split,
            remote,
            "split-inline narrow OR payload",
            &mixed,
            true,
        );
        assert_eq!(b_machine_steps(&split, remote, mixed()).rows, 129);
        if remote {
            assert!(g.reference > 0, "mixed clause: remote reference reads");
        }
    }

    // (b) L0Fast: the payload lives in the L0 region of the `.cetra` file (L0P2).
    let l0 = build_fixture(WriteProfile::L0Fast, false);
    let l0_needle = || ScanRequest {
        projection: Some(vec![0, 5]),
        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
        ..ScanRequest::default()
    };
    // `status = ERROR` with a projected payload and no substring: the payload is folded into P1.
    let l0_projected = || {
        b_status_error(ScanRequest {
            projection: Some(vec![0, 5]),
            ..ScanRequest::default()
        })
    };
    for remote in [false, true] {
        let g = assert_parity(&l0, remote, "L0Fast needle", &l0_needle, true);
        assert_eq!(b_machine_steps(&l0, remote, l0_needle()).rows, 100);
        if remote {
            assert!(g.reference > 0, "L0Fast needle: remote reference reads");
        }
        let g = assert_parity(
            &l0,
            remote,
            "L0Fast status with payload",
            &l0_projected,
            true,
        );
        assert_eq!(b_machine_steps(&l0, remote, l0_projected()).rows, 500);
        if remote {
            assert!(
                g.reference > 0,
                "L0Fast projected payload: remote reference reads"
            );
        }
    }

    // (c) Nested `List<Struct<role, content>>`: CNF of an OR (`NEEDLE_HIT_` or `plain_`) and
    // `NEEDLE_HIT_`. Rows 32..48 each hold one message; rows 33, 36, 39, 42, 45 are needles.
    let nested = build_nested_fixture();
    let cnf = || ScanRequest {
        projection: Some(vec![0, 1]),
        substrings: vec![
            vec![
                SubstringQuery::like("messages.content", "NEEDLE_HIT_"),
                SubstringQuery::like("messages.content", "plain_"),
            ],
            vec![SubstringQuery::like("messages.content", "NEEDLE_HIT_")],
        ],
        ..ScanRequest::default()
    };
    for remote in [false, true] {
        let g = assert_parity(&nested, remote, "nested CNF", &cnf, true);
        assert_eq!(b_machine_steps(&nested, remote, cnf()).rows, 5);
        if remote {
            assert!(g.reference > 0, "nested CNF: remote reference reads");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hardening: cancel and failure ordering, the limit, and pack caching
// ---------------------------------------------------------------------------------------------

/// A [`PackResolver`] that counts its `resolve` calls over an [`InMemoryPackResolver`].
struct CountingResolver {
    inner: Arc<InMemoryPackResolver>,
    resolves: AtomicU64,
}

impl PackResolver for CountingResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolves.fetch_add(1, Ordering::Relaxed);
        self.inner.resolve(pack_id)
    }
}

#[test]
fn scan_machine_empty_scan_checks_cancel_before_done() {
    // `limit == Some(0)` makes the scan empty before any I/O (`early_empty`).
    let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let empty = || ScanRequest {
        limit: Some(0),
        projection: Some(vec![0]),
        ..ScanRequest::default()
    };
    let cancelled = c_cancelled();

    // The first poll checks `cancel` even though the scan has nothing to read.
    let (mut machine, _src) = c_machine(&fx, false, empty(), false);
    assert!(matches!(
        machine.poll(Some(&cancelled), None),
        Err(FormatError::Cancelled)
    ));

    // Without a cancel the scan is `Done` at once with no GET, and stays `Done` after a later cancel.
    let (mut machine, src) = c_machine(&fx, false, empty(), false);
    src.reset();
    assert!(matches!(machine.poll(None, None), Ok(ScanStep::Done)));
    assert!(matches!(
        machine.poll(Some(&cancelled), None),
        Ok(ScanStep::Done)
    ));
    assert_eq!(src.gets(), (0, 0), "an empty scan reads nothing");
}

#[test]
fn scan_machine_limit_reached_then_cancelled_poll_is_done() {
    let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let req = ScanRequest {
        limit: Some(10),
        projection: Some(vec![0]),
        ..ScanRequest::default()
    };
    let (mut machine, src) = c_machine(&fx, false, req, false);
    let reader = src.cetra.reader();
    let packs = Arc::clone(&src.resolver);
    let mut rows = 0;
    while rows < 10 {
        match machine.poll(None, None).unwrap() {
            ScanStep::Batch { batch, .. } => rows += batch.num_rows(),
            ScanStep::Done => panic!("the scan ended before its limit"),
            step => c_answer(&mut machine, reader.as_ref(), Some(&*packs), step).unwrap(),
        }
    }
    assert_eq!(rows, 10, "the last batch is cut to the limit");

    // The limit is reached, so the machine is `Done` and a cancelled poll still returns `Done`.
    let cancelled = c_cancelled();
    assert!(matches!(
        machine.poll(Some(&cancelled), None),
        Ok(ScanStep::Done)
    ));
}

#[test]
fn scan_machine_cancel_while_awaiting_ranges_is_sticky() {
    let filtered = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let (mut machine, src) = c_machine(&filtered, false, c_filtered_req(false), true);
    let resolver = Arc::clone(&src.resolver);
    assert!(c_await(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&*resolver),
        "RgWave1"
    ));
    let cancelled = c_cancelled();
    assert!(matches!(
        machine.poll(Some(&cancelled), None),
        Err(FormatError::Cancelled)
    ));
    // The machine is failed: the request is dropped, and later polls are errors, never batches.
    assert!(matches!(
        machine.poll(None, None),
        Err(FormatError::Corrupt { .. })
    ));
    assert!(
        machine
            .feed_ranges(vec![(IoTarget::Cetra, Vec::new())])
            .is_err(),
        "the cancelled request is gone, so feeding it fails"
    );
}

#[test]
fn scan_machine_top_k_take_cancel_and_failed_feed_roll_budget_back() {
    // A `top_k` scan whose take reserves budget while it awaits bytes. Both ends (a cancelled
    // poll, and a bad feed followed by a poll) give the budget back to its size before the take.
    let fx = build_fixture_with(WriteProfile::L0Fast, false, TsLayout::Shuffled);
    const PRE: usize = 500;
    for bad_feed in [false, true] {
        let (mut machine, src) = c_machine(&fx, false, c_top_k(0, true, 40), false);
        let reader = src.cetra.reader();
        let packs = Arc::clone(&src.resolver);
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(PRE).unwrap();

        // Drive until the take awaits its first range, leaving that request pending.
        let mut awaiting = None;
        for _ in 0..10_000 {
            let step = machine.poll(None, Some(&mut budget)).unwrap();
            let in_take = format!("{machine:?}").contains("state: \"TopKTake\"");
            match step {
                ScanStep::NeedRanges { mut requests, .. } if in_take => {
                    assert_eq!(requests.len(), 1);
                    awaiting = Some(requests.pop().unwrap().target);
                    break;
                }
                step => c_answer(&mut machine, reader.as_ref(), Some(&*packs), step).unwrap(),
            }
        }
        let target = awaiting.expect("the top_k take never awaited bytes");
        // This fixture's take queues no batch before its first read, so the reservation of the
        // batches it has already taken is simulated on the budget (as the scan.rs unit test does).
        assert_eq!(budget.size(), PRE, "the take has not reserved yet");
        budget.try_grow(4096).unwrap();

        if bad_feed {
            // A feed that does not fit the request fails the take; the next poll rolls back.
            assert!(machine.feed_ranges(vec![(target, Vec::new())]).is_err());
            assert!(matches!(
                machine.poll(None, Some(&mut budget)),
                Err(FormatError::Corrupt { .. })
            ));
        } else {
            let cancelled = c_cancelled();
            assert!(matches!(
                machine.poll(Some(&cancelled), Some(&mut budget)),
                Err(FormatError::Cancelled)
            ));
        }
        assert_eq!(
            budget.size(),
            PRE,
            "the take gives its reservations back (bad_feed={bad_feed})"
        );
    }
}

#[test]
fn scan_drive_resolves_each_pack_once() {
    // A substring search over the external pack of the CR01 fixture: the drive asks the resolver
    // once for the pack, then reads its ranges from the cached handle.
    let fx = build_cr01_fixture(false);
    let needle = || substring_req("input", "NEEDLE_HIT_501_", None, vec![0]);
    let src = Sources::new(&fx, false, false);
    let OpenedCetraMeta { meta, .. } = open_meta(src.cetra.reader().as_ref());
    src.reset();
    let mut machine = ScanMachine::new(Arc::new(meta), false, None, needle(), false).unwrap();
    let counting = CountingResolver {
        inner: Arc::clone(&src.resolver),
        resolves: AtomicU64::new(0),
    };
    let batches = drive_scan_sync(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&counting),
        None,
        None,
    )
    .unwrap();
    let rows: usize = batches.iter().map(DecodedBatch::num_rows).sum();
    assert!(rows > 0, "the needle hits rows");
    let (_, pack_gets) = src.gets();
    assert!(pack_gets > 0, "the search reads the pack");
    assert_eq!(
        counting.resolves.load(Ordering::Relaxed),
        1,
        "one resolve for the one pack"
    );
    assert_parity(&fx, false, "cr01 pack resolved once", &needle, false);
}

// ---------------------------------------------------------------------------------------------
// Filter expressions, projections, empty files, prefetch and missing packs
// ---------------------------------------------------------------------------------------------

/// `start_time <pred> 10_000 + 100 * row` on `build_fixture_with(_, _, Sorted)`, where row `i`
/// has `start_time == 10_000 + 100 * i`.
fn c_start_time_at(make: fn(ZoneValue) -> ZonePred, row: i64) -> FilterExpr {
    FilterExpr::Pred(Predicate::new(
        "start_time",
        make(ZoneValue::TimestampNs(10_000 + 100 * row)),
    ))
}

/// A named filter expression built by a non-capturing closure.
type FilterCase = (&'static str, fn() -> FilterExpr);

/// A `status == "ERROR"` predicate (every third row of the fixture).
fn c_error_status() -> FilterExpr {
    FilterExpr::Pred(Predicate::new(
        "status",
        ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
    ))
}

#[test]
fn scan_machine_filter_expr_and_or_not_parity() {
    // Each filter keeps some rows and drops others, so some row groups are pruned by their zone
    // maps and the rest are read.
    let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let total = scan_rows(&fx, false, &ScanRequest::default()).len();
    let cases: [FilterCase; 3] = [
        ("AND", || {
            FilterExpr::And(vec![c_start_time_at(ZonePred::Ge, 400), c_error_status()])
        }),
        ("OR", || {
            FilterExpr::Or(vec![
                c_start_time_at(ZonePred::Lt, 100),
                c_start_time_at(ZonePred::Gt, 1_300),
            ])
        }),
        ("NOT", || {
            FilterExpr::Not(Box::new(c_start_time_at(ZonePred::Ge, 700)))
        }),
    ];
    for (name, expr) in &cases {
        for remote in [false, true] {
            let req = || ScanRequest {
                filter_exprs: vec![expr()],
                projection: Some(vec![0, 2]),
                ..ScanRequest::default()
            };
            assert_parity(&fx, remote, &format!("filter {name}"), &req, true);
            let kept = scan_rows(&fx, remote, &req()).len();
            assert!(
                kept > 0 && kept < total,
                "filter {name} (remote={remote}) keeps {kept} of {total} rows: it must keep some and drop some"
            );
        }
    }
}

#[test]
fn scan_machine_duplicate_and_reordered_projection_parity() {
    // The reader accepts duplicate and reordered projections (`payload.rs` assembles them with
    // `remaining_uses`), so the machine must return the same columns in the same order.
    let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    for projection in [vec![2, 0, 2], vec![5, 0, 5, 1], vec![3, 3]] {
        for remote in [false, true] {
            let req = || ScanRequest {
                projection: Some(projection.clone()),
                ..ScanRequest::default()
            };
            assert_parity(
                &fx,
                remote,
                &format!("projection {projection:?}"),
                &req,
                true,
            );
        }
    }
}

#[test]
fn scan_machine_zero_row_file_is_done_without_gets() {
    // A file written with no batches: the machine is `Done` at once and reads nothing past the open.
    let schema = test_schema(false);
    let mut file = Vec::new();
    let writer = CetraWriter::new(
        Cursor::new(&mut file),
        schema,
        WriteOptions::new(WriteProfile::L1Compact),
        None,
    )
    .unwrap();
    writer.finish_with_meta().unwrap();
    let fx = Fixture {
        bytes: file,
        pack: None,
    };

    for remote in [false, true] {
        let (mut machine, src) = c_machine(&fx, remote, ScanRequest::default(), true);
        src.reset();
        let reader = src.cetra.reader();
        let batches = drive_collect(&mut machine, reader.as_ref(), None).unwrap();
        assert!(
            batches.is_empty(),
            "a 0-row file yields no batches (remote={remote})"
        );
        assert_eq!(
            src.gets(),
            (0, 0),
            "a 0-row file reads nothing (remote={remote})"
        );
        assert_parity(&fx, remote, "0-row file", &ScanRequest::default, true);
    }
}

#[test]
fn scan_machine_prefetch_packs_fetch_and_match_reference() {
    // An id lookup on a remote external-pack file is an eligible query: the machine may prefetch the
    // pack. A substring-only remote scan is not eligible. Both must match the reference, and the
    // pack GETs of the eligible scan must actually happen.
    let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Sorted);
    let present = trace_id_of(41);
    let lookup = || ScanRequest {
        id_lookups: vec![IdLookup::eq("trace_id", present)],
        ..ScanRequest::default()
    };
    let g = assert_parity(&fx, true, "prefetch lookup", &lookup, true);
    assert!(g.reference > 0, "the reference reads the lookup");
    let run = run_machine(&fx, true, lookup(), true);
    assert!(
        run.pack_gets > 0,
        "the eligible remote lookup reads its external pack (pack GETs {})",
        run.pack_gets
    );
    assert_eq!(
        flatten_rows(&run.batches),
        flatten_rows(&run_reference(&fx, true, lookup(), true, false).batches),
        "prefetch rows match the reference"
    );

    let substring = || substring_req("input", "NEEDLE_HIT_501_", None, vec![0, 5]);
    assert_parity(&fx, true, "no prefetch substring", &substring, true);
}

#[test]
fn scan_machine_missing_pack_keeps_row_groups_like_the_reference() {
    // The resolver has none of the file's packs, so a payload filter cannot prune through them:
    // the machine must keep the row groups and return what the reference returns (rows or error).
    let fx = build_cr01_fixture(false);
    let req = || substring_req("input", "NEEDLE_HIT_501_", None, vec![0]);
    let src = Sources::new(&fx, false, true);

    let reader = CetraReader::open(
        src.cetra.reader(),
        Some(Arc::new(InMemoryPackResolver::new()) as Arc<dyn PackResolver>),
    )
    .expect("open reference");
    let reference = reader
        .scan(&req())
        .map(|batches| batches.into_iter().map(|b| (b, None)).collect::<Batches>());

    let OpenedCetraMeta { meta, .. } = open_meta(src.cetra.reader().as_ref());
    let mut machine = ScanMachine::new(Arc::new(meta), false, None, req(), false).unwrap();
    let missing = InMemoryPackResolver::new();
    let actual = drive_scan_sync(
        &mut machine,
        src.cetra.reader().as_ref(),
        Some(&missing),
        None,
        None,
    )
    .map(|batches| batches.into_iter().map(|b| (b, None)).collect::<Batches>());

    match (actual, reference) {
        (Ok(a), Ok(r)) => assert_eq!(
            flatten_rows(&a),
            flatten_rows(&r),
            "rows with a missing pack differ from the reference"
        ),
        (Err(a), Err(r)) => assert_eq!(
            std::mem::discriminant(&a),
            std::mem::discriminant(&r),
            "errors with a missing pack differ: {a:?} vs {r:?}"
        ),
        (a, r) => panic!(
            "machine and reference disagree with a missing pack: machine {:?}, reference {:?}",
            a.map(|b| b.len()),
            r.map(|b| b.len())
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Multi-pack batching and CR01 cross-RG cache tests (M4a.3)
// ---------------------------------------------------------------------------------------------

struct MultiPackSources {
    cetra: Counted,
    packs: Vec<([u8; 16], Counted)>,
    resolver: Arc<InMemoryPackResolver>,
}

impl MultiPackSources {
    fn new(file: &[u8], pack_blobs: &[([u8; 16], Vec<u8>)], remote: bool, plain: bool) -> Self {
        let cetra = Counted::open(file, remote, plain);
        let mut resolver = InMemoryPackResolver::new();
        let mut packs = Vec::with_capacity(pack_blobs.len());
        for (pid, bytes) in pack_blobs {
            let counted = Counted::open(bytes, remote, plain);
            let pack = ChunkPackReader::open(counted.reader()).expect("open pack");
            resolver.insert(*pid, Arc::new(pack));
            packs.push((*pid, counted));
        }
        Self {
            cetra,
            packs,
            resolver: Arc::new(resolver),
        }
    }

    fn reset(&self) {
        self.cetra.reset();
        for (_, p) in &self.packs {
            p.reset();
        }
    }

    fn gets(&self) -> (u64, u64) {
        let pack_gets: u64 = self.packs.iter().map(|(_, p)| p.gets()).sum();
        (self.cetra.gets(), pack_gets)
    }
}

type MultiPackFixture = (Vec<u8>, Vec<([u8; 16], Vec<u8>)>);

struct MultiPackStepTrace {
    open_waves: Vec<Vec<[u8; 16]>>,
    range_waves: Vec<Vec<IoTarget>>,
    batches: Batches,
}

fn assert_multi_pack_parity(
    file: &[u8],
    pack_blobs: &[([u8; 16], Vec<u8>)],
    remote: bool,
    label: &str,
    mk: &dyn Fn() -> ScanRequest,
    with_ids: bool,
) -> (Gets, Batches) {
    let run_ref = |plain: bool| -> Run {
        let src = MultiPackSources::new(file, pack_blobs, remote, plain);
        let reader = Arc::new(
            CetraReader::open(
                src.cetra.reader(),
                Some(Arc::clone(&src.resolver) as Arc<dyn PackResolver>),
            )
            .expect("open multi-pack reference"),
        );
        src.reset();
        let mut iter = reader.scan_iter(mk()).expect("scan_iter");
        let mut batches = Vec::new();
        if with_ids {
            while let Some((batch, ids)) = iter.next_batch_with_row_ids(None, None).expect("batch")
            {
                batches.push((batch, Some(ids)));
            }
        } else {
            while let Some(batch) = iter.next_batch(None, None).expect("batch") {
                batches.push((batch, None));
            }
        }
        let (cetra_gets, pack_gets) = src.gets();
        Run {
            batches,
            cetra_gets,
            pack_gets,
        }
    };

    let expected = run_ref(false);
    let plain = (!remote).then(|| run_ref(true));
    let base = plain.as_ref().unwrap_or(&expected);

    let src = MultiPackSources::new(file, pack_blobs, remote, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    src.reset();
    let retained = remote.then_some((tail_start, tail));
    let mut machine =
        ScanMachine::new(Arc::new(meta), remote, retained, mk(), with_ids).expect("machine new");
    let packs_dyn: &dyn PackResolver = &*src.resolver;
    let batches = drive_collect(&mut machine, cetra.as_ref(), Some(packs_dyn)).expect("collect");
    let (cetra_gets, pack_gets) = src.gets();
    let actual = Run {
        batches,
        cetra_gets,
        pack_gets,
    };

    assert_eq!(
        actual.batches.len(),
        base.batches.len(),
        "{label} (remote={remote}): batch count differs"
    );
    let rows = flatten_rows(&actual.batches);
    assert_eq!(
        rows,
        flatten_rows(&base.batches),
        "{label} (remote={remote}): rows differ from reference"
    );

    let scan_src = MultiPackSources::new(file, pack_blobs, remote, !remote);
    let scan_reader = CetraReader::open(
        scan_src.cetra.reader(),
        Some(Arc::clone(&scan_src.resolver) as Arc<dyn PackResolver>),
    )
    .expect("open scan ref");
    let scan_batches: Batches = scan_reader
        .scan(&mk())
        .expect("scan")
        .into_iter()
        .map(|b| (b, None))
        .collect();
    assert_eq!(
        rows,
        flatten_rows(&scan_batches),
        "{label} (remote={remote}): rows differ from CetraReader::scan"
    );

    if with_ids {
        let act: Vec<_> = actual.batches.iter().map(|(_, ids)| ids.clone()).collect();
        let exp: Vec<_> = base.batches.iter().map(|(_, ids)| ids.clone()).collect();
        assert_eq!(act, exp, "{label} (remote={remote}): row IDs differ");
    }

    assert!(
        actual.gets() <= expected.gets(),
        "{label} (remote={remote}): machine GETs {} (cetra {} + pack {}) > reference GETs {} (cetra {} + pack {})",
        actual.gets(),
        actual.cetra_gets,
        actual.pack_gets,
        expected.gets(),
        expected.cetra_gets,
        expected.pack_gets,
    );

    (
        Gets {
            machine: actual.gets(),
            reference: expected.gets(),
        },
        actual.batches,
    )
}

fn build_three_pack_fixture(include_inline_row: bool) -> MultiPackFixture {
    use crate::payload::PayloadRefRow;

    let pack_ids = [[0xE1u8; 16], [0xE2u8; 16], [0xE3u8; 16]];
    let mut packs = Vec::with_capacity(pack_ids.len());
    for (p_idx, &pack_id) in pack_ids.iter().enumerate() {
        let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        // 12 x 200 KiB chunks of 26-letter noise (~1.4 MiB Zstd-compressed > 1 MiB
        // S3_CACHE_BLOCK_BYTES) so chunk 0 sits outside the retained tail and triggers real
        // `NeedRanges` reads even on remote readers.
        let hit = format!(
            "RARE_MULTI_PACK_NEEDLE_1#_p{p_idx}_{}",
            noise(p_idx * 100 + 1, 200 * 1024)
        );
        assert_eq!(builder.intern_chunk(hit.as_bytes()).unwrap(), 0);
        for c_idx in 1..12usize {
            let chunk = format!(
                "plain_pack_{p_idx}_chunk_{c_idx}_{}",
                noise(p_idx * 100 + c_idx + 1, 200 * 1024)
            );
            assert_eq!(
                builder.intern_chunk(chunk.as_bytes()).unwrap(),
                c_idx as u32
            );
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        assert!(
            pack_bytes.len() > 1_048_576,
            "pack must exceed S3_CACHE_BLOCK_BYTES (got {})",
            pack_bytes.len()
        );
        packs.push((pack_id, pack_bytes));
    }

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let n = 30usize;
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(vec![""; n]).unwrap()),
                    Some(Bitmap::new_ones(n)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned()];
    opts.row_group_size = n;
    opts.mini_block_size = n;

    let mut file = Vec::new();
    {
        let mut w = CetraWriter::new_with_owned_pack(
            Cursor::new(&mut file),
            schema,
            opts,
            None::<ChunkPackBuilder>,
        )
        .unwrap();
        w.set_pack_ids(pack_ids.to_vec());
        let mut refs = Vec::with_capacity(n);
        for r in 0..n {
            if include_inline_row && r == n - 1 {
                refs.push(PayloadRefRow::Inline(b"inline_row_marker".to_vec()));
            } else if r < 3 {
                refs.push(PayloadRefRow::Chunks(vec![(r as u16, 0)]));
            } else {
                let p_idx = (r % 3) as u16;
                let c_idx = ((r / 3) % 11 + 1) as u32;
                refs.push(PayloadRefRow::Chunks(vec![(p_idx, c_idx)]));
            }
        }
        let mut prechunked = HashMap::new();
        prechunked.insert(1usize, refs);
        w.write_batch_with_prechunked_refs(&batch, &prechunked, None)
            .unwrap();
        w.finish().unwrap();
    }
    (file, packs)
}

fn collect_multi_pack_steps(
    file: &[u8],
    pack_blobs: &[([u8; 16], Vec<u8>)],
    remote: bool,
    req: ScanRequest,
) -> MultiPackStepTrace {
    let src = MultiPackSources::new(file, pack_blobs, remote, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    let retained = remote.then_some((tail_start, tail));
    let mut machine =
        ScanMachine::new(Arc::new(meta), remote, retained, req, false).expect("machine new");
    let mut pack_open_waves = Vec::new();
    let mut range_waves = Vec::new();
    let mut batches = Vec::new();
    loop {
        match machine.poll(None, None).expect("poll") {
            ScanStep::Done => break,
            ScanStep::Batch { batch, row_ids } => batches.push((batch, row_ids)),
            ScanStep::NeedPackOpen { packs: to_open } => {
                pack_open_waves.push(to_open.iter().map(|r| r.pack_id).collect());
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = src
                            .resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).expect("feed_pack_opens");
            }
            ScanStep::NeedRanges { requests, .. } => {
                range_waves.push(requests.iter().map(|r| r.target).collect());
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra.read_ranges(&r.ranges).expect("read cetra"),
                        IoTarget::Pack(pid) => src
                            .resolver
                            .resolve(pid)
                            .expect("resolve pack")
                            .read_pack_ranges_raw(&r.ranges)
                            .expect("read pack"),
                    };
                    responses.push((r.target, bufs));
                }
                machine.feed_ranges(responses).expect("feed_ranges");
            }
        }
    }
    MultiPackStepTrace {
        open_waves: pack_open_waves,
        range_waves,
        batches,
    }
}

#[test]
fn scan_machine_batches_multi_pack_opens_and_substring_waves() {
    let (file, packs) = build_three_pack_fixture(false);
    let pack_ids: Vec<[u8; 16]> = packs.iter().map(|(id, _)| *id).collect();

    // 1. Absent substring scan (PreProbe): 1 NeedPackOpen with all 3 packs and exact parity.
    let absent_req = || substring_req("input", "ABSENT_MULTI_PACK_NEEDLE_XYZ", None, vec![0]);
    for remote in [false, true] {
        let MultiPackStepTrace {
            open_waves,
            batches,
            ..
        } = collect_multi_pack_steps(&file, &packs, remote, absent_req());
        assert_eq!(
            open_waves,
            vec![pack_ids.clone()],
            "PreProbe should open all 3 packs in 1 NeedPackOpen (remote={remote})"
        );
        assert!(batches.is_empty());
        assert_multi_pack_parity(
            &file,
            &packs,
            remote,
            "multi-pack absent",
            &absent_req,
            true,
        );
    }

    // 2. Rare substring scan hitting rows across all 3 packs (SubstringBatch lockstep):
    // 1 NeedPackOpen for all 3 packs, 1 multi-target NeedRanges per search wave, exact parity.
    let rare_req = || substring_req("input", "RARE_MULTI_PACK_NEEDLE_", None, vec![0]);
    for remote in [false, true] {
        let MultiPackStepTrace {
            open_waves,
            range_waves,
            batches,
        } = collect_multi_pack_steps(&file, &packs, remote, rare_req());
        assert_eq!(
            open_waves,
            vec![pack_ids.clone()],
            "rare substring should open all 3 packs in 1 NeedPackOpen (remote={remote})"
        );
        let pack_range_waves: Vec<&Vec<IoTarget>> = range_waves
            .iter()
            .filter(|w| w.iter().any(|t| matches!(t, IoTarget::Pack(_))))
            .collect();
        assert!(
            !pack_range_waves.is_empty(),
            "rare substring must read the 3 packs (remote={remote})"
        );
        let expected_targets: Vec<IoTarget> =
            pack_ids.iter().copied().map(IoTarget::Pack).collect();
        for wave in pack_range_waves {
            assert_eq!(
                wave, &expected_targets,
                "each lockstep search wave must target all 3 packs in 1 NeedRanges (remote={remote})"
            );
        }
        assert_eq!(flatten_rows(&batches).len(), 3);
        assert_multi_pack_parity(&file, &packs, remote, "multi-pack rare", &rare_req, true);
    }

    // 3. Projection scan reading payloads across all 3 packs (open_packs + pack_wire_need):
    // 1 NeedPackOpen and 1 multi-target NeedRanges across all 3 packs.
    let proj_req = || ScanRequest {
        projection: Some(vec![0, 1]),
        ..ScanRequest::default()
    };
    for remote in [false, true] {
        let MultiPackStepTrace {
            open_waves,
            range_waves,
            batches,
        } = collect_multi_pack_steps(&file, &packs, remote, proj_req());
        assert_eq!(
            open_waves,
            vec![pack_ids.clone()],
            "projection should open all 3 packs in 1 NeedPackOpen (remote={remote})"
        );
        let expected_targets: Vec<IoTarget> =
            pack_ids.iter().copied().map(IoTarget::Pack).collect();
        let pack_range_waves: Vec<&Vec<IoTarget>> = range_waves
            .iter()
            .filter(|w| w.iter().any(|t| matches!(t, IoTarget::Pack(_))))
            .collect();
        assert_eq!(
            pack_range_waves,
            vec![&expected_targets],
            "projection should read all 3 packs in 1 multi-target NeedRanges (remote={remote})"
        );
        assert_eq!(flatten_rows(&batches).len(), 30);
        assert_multi_pack_parity(&file, &packs, remote, "multi-pack proj", &proj_req, true);
    }

    // 4. Inline row present (no narrow predicate): PreProbe skips, InlineState::Probe
    // batch-opens all 3 packs in 1 NeedPackOpen, and SubstringBatch locks step all 3 packs.
    let (file_inline, packs_inline) = build_three_pack_fixture(true);
    let MultiPackStepTrace {
        open_waves,
        range_waves,
        batches,
    } = collect_multi_pack_steps(&file_inline, &packs_inline, true, rare_req());
    assert_eq!(
        open_waves,
        vec![pack_ids.clone()],
        "InlineState::Probe should open all 3 packs in 1 NeedPackOpen"
    );
    let expected_targets: Vec<IoTarget> = pack_ids.iter().copied().map(IoTarget::Pack).collect();
    let pack_range_waves: Vec<&Vec<IoTarget>> = range_waves
        .iter()
        .filter(|w| w.iter().any(|t| matches!(t, IoTarget::Pack(_))))
        .collect();
    assert!(!pack_range_waves.is_empty());
    for wave in pack_range_waves {
        assert_eq!(wave, &expected_targets);
    }
    assert_eq!(flatten_rows(&batches).len(), 3);
    assert_multi_pack_parity(
        &file_inline,
        &packs_inline,
        true,
        "multi-pack InlineState::Probe",
        &rare_req,
        true,
    );

    // 5. Two-byte needle: PreProbe and InlineState::Probe both skip (`needle.len() < 3`),
    // so SubstringBatch::PacksInit itself emits 1 NeedPackOpen for all 3 packs.
    let two_byte_req = || substring_req("input", "1#", None, vec![0]);
    let MultiPackStepTrace {
        open_waves,
        range_waves,
        batches,
    } = collect_multi_pack_steps(&file, &packs, true, two_byte_req());
    assert_eq!(
        open_waves,
        vec![pack_ids],
        "SubstringBatch::PacksInit should open all 3 packs in 1 NeedPackOpen"
    );
    let pack_range_waves: Vec<&Vec<IoTarget>> = range_waves
        .iter()
        .filter(|w| w.iter().any(|t| matches!(t, IoTarget::Pack(_))))
        .collect();
    assert!(!pack_range_waves.is_empty());
    for wave in pack_range_waves {
        assert_eq!(wave, &expected_targets);
    }
    assert_eq!(flatten_rows(&batches).len(), 3);
    assert_multi_pack_parity(
        &file,
        &packs,
        true,
        "multi-pack SubstringBatch::PacksInit",
        &two_byte_req,
        true,
    );
}

#[test]
fn scan_machine_caches_cr01_pack_plan_across_row_groups() {
    let fx = c_build_big_cr01_fixture(false, 32_768);
    let (_, pack_bytes) = fx.pack.as_ref().expect("external cr01 pack");
    assert!(
        pack_bytes.len() > 256 * 1024,
        "pack must exceed PACK_DEFAULT_TAIL_HINT (got {} bytes)",
        pack_bytes.len()
    );

    let needle = "NEEDLE_HIT_1_";
    let req = || substring_req("input", needle, None, vec![0]);

    for remote in [false, true] {
        let src = Sources::new(&fx, remote, false);
        let cetra = src.cetra.reader();
        let OpenedCetraMeta {
            meta,
            tail_start,
            tail,
        } = open_meta(cetra.as_ref());
        let total_rgs = meta.rg_dir.len();
        assert!(
            total_rgs >= 3,
            "fixture must have >= 3 RGs (got {total_rgs})"
        );
        src.reset();

        let retained = remote.then_some((tail_start, tail));
        let mut machine =
            ScanMachine::new(Arc::new(meta), remote, retained, req(), false).expect("machine");

        let mut rg_pack_gets = vec![0u64; total_rgs];
        let mut batches = Vec::new();
        loop {
            let dbg = format!("{machine:?}");
            assert!(
                !dbg.contains(needle),
                "ScanMachine Debug must never leak search needle: {dbg}"
            );
            let step = machine.poll(None, None).expect("poll");
            let dbg_after = format!("{machine:?}");
            assert!(
                !dbg_after.contains(needle),
                "ScanMachine Debug must never leak search needle: {dbg_after}"
            );
            match step {
                ScanStep::Done => break,
                ScanStep::Batch { batch, row_ids } => batches.push((batch, row_ids)),
                other => {
                    let rem_marker = "remaining_rgs: ";
                    let rem_start =
                        dbg_after.find(rem_marker).expect("remaining_rgs") + rem_marker.len();
                    let rem_len = dbg_after[rem_start..]
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(dbg_after[rem_start..].len());
                    let remaining_rgs: usize = dbg_after[rem_start..rem_start + rem_len]
                        .parse()
                        .expect("parse remaining_rgs");
                    let cur_rg = total_rgs.saturating_sub(1).saturating_sub(remaining_rgs);
                    let (_, before_pack) = src.gets();
                    c_answer(&mut machine, cetra.as_ref(), Some(&*src.resolver), other)
                        .expect("answer");
                    let (_, after_pack) = src.gets();
                    rg_pack_gets[cur_rg] += after_pack - before_pack;
                }
            }
        }

        assert!(
            rg_pack_gets[0] > 0,
            "RG 0 must build Cr01PackPlan with > 0 pack GETs (remote={remote})"
        );
        for (rg, &gets) in rg_pack_gets.iter().enumerate().skip(1) {
            assert_eq!(
                gets, 0,
                "RG {rg} must reuse cached Cr01PackPlan with 0 pack GETs (remote={remote})"
            );
        }
        assert_eq!(
            machine.cr01_plan_runs(),
            1,
            "Cr01PackPlanStepper must run once in RG 0 and hit cache in RGs 1..N (remote={remote})"
        );
        assert_eq!(flatten_rows(&batches), vec![vec![ScalarValue::Int64(1)]]);
        assert_parity(&fx, remote, "cr01 cross-rg cache", &req, false);

        // High-frequency >=3B needle exceeds CR01_MAX_PB02_SURVIVING_CIDS, so Cr01PackPlanStepper
        // returns `None` in RG 0 and caches `None` so RGs 1..N fall back without re-running it.
        let none_needle = "row_";
        let none_req = || substring_req("input", none_needle, None, vec![0]);
        let (pack_id, _) = fx.pack.as_ref().expect("external cr01 pack");
        let src_none = Sources::new(&fx, remote, false);
        let cetra_none = src_none.cetra.reader();
        let OpenedCetraMeta {
            meta: meta_none,
            tail_start: tail_start_none,
            tail: tail_none,
        } = open_meta(cetra_none.as_ref());
        src_none.reset();
        let retained_none = remote.then_some((tail_start_none, tail_none));
        let mut none_machine = ScanMachine::new(
            Arc::new(meta_none),
            remote,
            retained_none,
            none_req(),
            false,
        )
        .expect("machine");
        loop {
            let dbg = format!("{none_machine:?}");
            assert!(
                !dbg.contains(none_needle),
                "ScanMachine Debug must never leak search needle: {dbg}"
            );
            let step = none_machine.poll(None, None).expect("poll");
            match step {
                ScanStep::Done => break,
                ScanStep::Batch { .. } => {}
                other => {
                    c_answer(
                        &mut none_machine,
                        cetra_none.as_ref(),
                        Some(&*src_none.resolver),
                        other,
                    )
                    .expect("answer");
                }
            }
        }
        assert!(
            none_machine.cr01_cached_is_none(*pack_id, none_needle.as_bytes(), false),
            "CR01 cache must record `None` for non-probeable/high-freq needle (remote={remote})"
        );
        assert_eq!(
            none_machine.cr01_plan_runs(),
            1,
            "RGs 1..N must reuse cached `None` without re-running Cr01PackPlanStepper (remote={remote})"
        );
        assert_parity(&fx, remote, "cr01 cross-rg none cache", &none_req, false);
    }
}

#[test]
fn scan_machine_multi_pack_row_spanning_boundary_preserves_parity() {
    use crate::payload::PayloadRefRow;

    let pack_a = [0xF1u8; 16];
    let pack_b = [0xF2u8; 16];

    let mut builder_a = ChunkPackBuilder::new(pack_a, PackWriteOptions::default());
    let a_c0 = format!("SPAN_ROW_HIT_A_{}", noise(101, 200 * 1024));
    let a_c1 = format!("SINGLE_A_HIT_{}", noise(102, 200 * 1024));
    assert_eq!(builder_a.intern_chunk(a_c0.as_bytes()).unwrap(), 0);
    assert_eq!(builder_a.intern_chunk(a_c1.as_bytes()).unwrap(), 1);
    for c in 2..12usize {
        assert_eq!(
            builder_a
                .intern_chunk(noise(100 + c, 200 * 1024).as_bytes())
                .unwrap(),
            c as u32
        );
    }
    let mut bytes_a = Vec::new();
    builder_a.finish(&mut bytes_a).unwrap();

    let mut builder_b = ChunkPackBuilder::new(pack_b, PackWriteOptions::default());
    let b_c0 = format!("SPAN_ROW_HIT_B_{}", noise(201, 200 * 1024));
    let b_c1 = format!("SINGLE_B_HIT_{}", noise(202, 200 * 1024));
    assert_eq!(builder_b.intern_chunk(b_c0.as_bytes()).unwrap(), 0);
    assert_eq!(builder_b.intern_chunk(b_c1.as_bytes()).unwrap(), 1);
    for c in 2..12usize {
        assert_eq!(
            builder_b
                .intern_chunk(noise(200 + c, 200 * 1024).as_bytes())
                .unwrap(),
            c as u32
        );
    }
    let mut bytes_b = Vec::new();
    builder_b.finish(&mut bytes_b).unwrap();

    let packs = vec![(pack_a, bytes_a), (pack_b, bytes_b)];

    // Schema: `id`, `body` (phys_col 1), `messages: List<Struct<role, content>>` (phys_col 2 =
    // list header, phys_col 3 = `messages.role`, phys_col 4 = `messages.content` payload). Row 0
    // has 2 list items spanning `pack_a` (item 0) and `pack_b` (item 1).
    let msg_fields = vec![
        FormatField::new("role", PhysicalType::Utf8, false),
        FormatField::new("content", PhysicalType::Utf8, true),
    ];
    let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
            FormatField::new(
                "messages",
                PhysicalType::List(Box::new(msg_struct_dt.clone())),
                true,
            ),
        ])
        .unwrap(),
    );

    let n = 8usize;
    let total_items = n + 1;
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    offsets.push(2u32);
    for r in 1..n {
        offsets.push((r + 2) as u32);
    }
    let roles = vec!["user"; total_items];
    let contents = vec![""; total_items];
    let struct_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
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
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(contents).unwrap()),
                            Some(Bitmap::new_ones(total_items)),
                        )
                        .unwrap(),
                    ),
                ],
                row_count: total_items,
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
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(vec![""; n]).unwrap()),
                    Some(Bitmap::new_ones(n)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(crate::column::DecodedList {
                        item_type: msg_struct_dt,
                        offsets,
                        values: Box::new(struct_col),
                    })),
                    Some(Bitmap::new_ones(n)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.payload_cols = vec!["body".to_owned(), "messages.content".to_owned()];
    opts.row_group_size = n;
    opts.mini_block_size = n;

    let mut file = Vec::new();
    {
        let mut w = CetraWriter::new_with_owned_pack(
            Cursor::new(&mut file),
            schema,
            opts,
            None::<ChunkPackBuilder>,
        )
        .unwrap();
        w.set_pack_ids(vec![pack_a, pack_b]);
        let mut prechunked = HashMap::new();
        prechunked.insert(
            1usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, 1)]),
                PayloadRefRow::Chunks(vec![(1, 1)]),
                PayloadRefRow::Chunks(vec![(0, 2)]),
                PayloadRefRow::Chunks(vec![(1, 2)]),
                PayloadRefRow::Chunks(vec![(0, 3)]),
                PayloadRefRow::Chunks(vec![(1, 3)]),
                PayloadRefRow::Chunks(vec![(0, 4)]),
                PayloadRefRow::Chunks(vec![(1, 4)]),
            ],
        );
        prechunked.insert(
            4usize,
            vec![
                PayloadRefRow::Chunks(vec![(0, 0)]),
                PayloadRefRow::Chunks(vec![(1, 0)]),
                PayloadRefRow::Chunks(vec![(0, 2)]),
                PayloadRefRow::Chunks(vec![(1, 2)]),
                PayloadRefRow::Chunks(vec![(0, 3)]),
                PayloadRefRow::Chunks(vec![(1, 3)]),
                PayloadRefRow::Chunks(vec![(0, 4)]),
                PayloadRefRow::Chunks(vec![(1, 4)]),
                PayloadRefRow::Chunks(vec![(0, 5)]),
            ],
        );
        w.write_batch_with_prechunked_refs(&batch, &prechunked, None)
            .unwrap();
        w.finish().unwrap();
    }

    let cases: [(&str, &str, &str, Vec<i64>); 4] = [
        (
            "nested item in pack_a",
            "messages.content",
            "SPAN_ROW_HIT_A_",
            vec![0],
        ),
        (
            "nested item in pack_b",
            "messages.content",
            "SPAN_ROW_HIT_B_",
            vec![0],
        ),
        ("body single pack b", "body", "SINGLE_B_HIT_", vec![1]),
        (
            "absent",
            "messages.content",
            "NO_SUCH_SPANNING_NEEDLE",
            vec![],
        ),
    ];
    for (label, col, needle, expected_ids) in cases {
        let mk = || substring_req(col, needle, None, vec![0]);
        for remote in [false, true] {
            for with_ids in [false, true] {
                let (_, batches) =
                    assert_multi_pack_parity(&file, &packs, remote, label, &mk, with_ids);
                let got_ids: Vec<i64> = flatten_rows(&batches)
                    .into_iter()
                    .map(|r| match r[0] {
                        ScalarValue::Int64(v) => v,
                        ref other => panic!("unexpected scalar {other:?}"),
                    })
                    .collect();
                assert_eq!(got_ids, expected_ids, "{label} (remote={remote})");
            }
        }
    }

    let or_mk = || ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![
            SubstringQuery::like("body", "SINGLE_B_HIT_"),
            SubstringQuery::like("messages.content", "SPAN_ROW_HIT_A_"),
        ]],
        ..ScanRequest::default()
    };
    for remote in [false, true] {
        let (_, batches) =
            assert_multi_pack_parity(&file, &packs, remote, "multi-pack OR group", &or_mk, true);
        let got_ids: Vec<i64> = flatten_rows(&batches)
            .into_iter()
            .map(|r| match r[0] {
                ScalarValue::Int64(v) => v,
                ref other => panic!("unexpected scalar {other:?}"),
            })
            .collect();
        assert_eq!(got_ids, vec![0, 1], "OR group (remote={remote})");
    }
}

#[test]
fn scan_machine_rg_wide_payload_batching_eliminates_per_mb_re_reads() {
    use crate::async_io::{
        AsyncCetraReader, AsyncPackResolver, AsyncRangeReader, AsyncSliceReader, BoxFuture,
    };

    struct AsyncS3Reader(Arc<SimulatedS3Reader>);

    impl AsyncRangeReader for AsyncS3Reader {
        fn file_len(&self) -> u64 {
            self.0.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            Box::pin(std::future::ready(self.0.read_range(range)))
        }

        fn read_ranges<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
        ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
            Box::pin(std::future::ready(self.0.read_ranges(ranges)))
        }

        fn is_remote(&self) -> bool {
            self.0.is_remote()
        }
    }

    struct SingleAsyncPackResolver {
        pack_id: [u8; 16],
        reader: Arc<dyn AsyncRangeReader>,
    }

    impl AsyncPackResolver for SingleAsyncPackResolver {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            _relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            Box::pin(std::future::ready(if pack_id == self.pack_id {
                Ok(Arc::clone(&self.reader))
            } else {
                Err(FormatError::MissingPack { pack_id })
            }))
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 256usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let inputs: Vec<String> = (0..n).map(|i| noise(i + 1, 8_000)).collect();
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

    let pack_id = [0x77u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = n;
    opts.mini_block_size = 64; // 4 mini-blocks in 1 RG
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 128 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer =
        CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb)).unwrap();
    writer.write_batch(&batch).unwrap();
    let (statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();
    let statam_bytes = statam_cursor.into_inner();
    let pack_bytes = pack_cursor.into_inner();
    assert!(
        pack_bytes.len() > 1024 * 1024,
        "pack must exceed S3_CACHE_BLOCK_BYTES (1 MiB) so remote open does not retain the whole pack (got {} B)",
        pack_bytes.len()
    );

    let fx = Fixture {
        bytes: statam_bytes,
        pack: Some((pack_id, pack_bytes.clone())),
    };
    let req = || ScanRequest {
        projection: Some(vec![0, 1]),
        ..ScanRequest::default()
    };

    // 1. Sync parity (`machine_gets <= reference_gets`) on both local and remote readers.
    let _local_gets = assert_parity(&fx, false, "rg-wide payload batching", &req, true);
    let remote_gets = assert_parity(&fx, true, "rg-wide payload batching", &req, true);
    assert!(remote_gets.reference > 0);
    assert!(remote_gets.machine <= remote_gets.reference);

    // 2. Explicit ScanMachine verification: 1 NeedRanges pack wave, 0 duplicate frame GETs,
    //    exact MemoryBudget tracking, and mid-RG CancelFlag stops immediately.
    let cetra_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            fx.bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra_s3.as_ref());
    let meta = Arc::new(meta);

    let pack_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::clone(&pack_s3) as Arc<dyn RangeReader>).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);

    pack_s3.reset_counters();
    let mut machine = ScanMachine::new(
        Arc::clone(&meta),
        true,
        Some((tail_start, tail.clone())),
        req(),
        true,
    )
    .unwrap();
    let mut res = FixedMemoryBudget::new(64 * 1024 * 1024);
    let mut pack_range_waves = 0usize;
    let mut batches: Batches = Vec::new();
    loop {
        match machine.poll(None, Some(&mut res)).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { batch, row_ids } => {
                assert_eq!(res.size(), batch.memory_bytes());
                res.shrink(batch.memory_bytes());
                assert_eq!(res.size(), 0);
                batches.push((batch, row_ids));
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                if requests
                    .iter()
                    .any(|r| matches!(r.target, IoTarget::Pack(_)))
                {
                    pack_range_waves += 1;
                }
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra_s3.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    responses.push((r.target, bufs));
                }
                machine.feed_ranges(responses).unwrap();
            }
        }
    }
    assert_eq!(res.size(), 0);
    assert_eq!(batches.len(), 4);
    assert_eq!(pack_range_waves, 1);
    assert_eq!(flatten_rows(&batches), scan_rows(&fx, true, &req()));
    let counters = pack_s3.counters();
    assert!(
        counters.gets >= 1 && counters.gets < 4,
        "expected coalesced pack GET for entire RG (got {} GETs)",
        counters.gets
    );
    assert!(
        counters.bytes_from_s3 <= pack_bytes.len() as u64,
        "shared frames must be fetched at most once ({} B > {} B)",
        counters.bytes_from_s3,
        pack_bytes.len()
    );

    // Mid-RG cancel after 2 batches stops immediately with Cancelled and 0 extra pack GETs.
    let cancel_flag = Arc::new(AtomicCancelFlag::new());
    let cancel: Arc<dyn CancelFlag> = Arc::clone(&cancel_flag) as Arc<dyn CancelFlag>;
    let mut machine_cancel = ScanMachine::new(
        Arc::clone(&meta),
        true,
        Some((tail_start, tail)),
        req(),
        true,
    )
    .unwrap();
    let mut yielded = 0usize;
    while yielded < 2 {
        match machine_cancel.poll(Some(&cancel), Some(&mut res)).unwrap() {
            ScanStep::Batch { batch, .. } => {
                assert_eq!(res.size(), batch.memory_bytes());
                res.shrink(batch.memory_bytes());
                yielded += 1;
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine_cancel.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra_s3.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    responses.push((r.target, bufs));
                }
                machine_cancel.feed_ranges(responses).unwrap();
            }
            ScanStep::Done => panic!("expected 4 batches before Done"),
        }
    }
    assert_eq!(res.size(), 0);
    cancel_flag.cancel();
    let gets_before_cancel = pack_s3.counters().gets;
    let err = machine_cancel
        .poll(Some(&cancel), Some(&mut res))
        .unwrap_err();
    assert!(matches!(err, FormatError::Cancelled));
    assert_eq!(res.size(), 0);
    assert_eq!(pack_s3.counters().gets, gets_before_cancel);
    assert!(matches!(
        machine_cancel.poll(None, Some(&mut res)).unwrap_err(),
        FormatError::Corrupt { .. }
    ));

    // 3. AsyncCetraReader::scan_stream (remote = true) parity, wave count, budget, and cancel.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let async_pack_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let async_resolver: Arc<dyn AsyncPackResolver> = Arc::new(SingleAsyncPackResolver {
        pack_id,
        reader: Arc::new(AsyncS3Reader(Arc::clone(&async_pack_s3))),
    });
    let async_reader = rt
        .block_on(AsyncCetraReader::open(
            Arc::new(AsyncSliceReader::new(fx.bytes.clone()).with_remote_hint(true)),
            Some(async_resolver),
        ))
        .unwrap();

    async_pack_s3.reset_counters();
    let stream_batches = rt.block_on(async {
        let mut stream = async_reader.scan_stream(req()).unwrap();
        let mut out = Vec::new();
        while let Some((b, ids)) = stream
            .next_batch_with_row_ids(None, Some(&mut res))
            .await
            .unwrap()
        {
            assert_eq!(res.size(), b.memory_bytes());
            res.shrink(b.memory_bytes());
            assert_eq!(res.size(), 0);
            out.push((b, Some(ids)));
        }
        assert!(
            stream
                .next_batch_with_row_ids(None, Some(&mut res))
                .await
                .unwrap()
                .is_none()
        );
        out
    });
    assert_eq!(res.size(), 0);
    assert_eq!(stream_batches.len(), 4);
    assert_eq!(flatten_rows(&stream_batches), scan_rows(&fx, true, &req()));
    let async_counters = async_pack_s3.counters();
    assert_eq!(
        async_counters.waves, 1,
        "expected 0 pack open waves (inline TOC) + 1 RG payload wave"
    );
    assert!(
        async_counters.bytes_from_s3 <= pack_bytes.len() as u64,
        "async stream must fetch shared frames at most once ({} B > {} B)",
        async_counters.bytes_from_s3,
        pack_bytes.len()
    );

    let async_cancel_flag = Arc::new(AtomicCancelFlag::new());
    let async_cancel: Arc<dyn CancelFlag> = Arc::clone(&async_cancel_flag) as Arc<dyn CancelFlag>;
    rt.block_on(async {
        let mut stream = async_reader.scan_stream(req()).unwrap();
        let (b0, _) = stream
            .next_batch_with_row_ids(Some(&async_cancel), Some(&mut res))
            .await
            .unwrap()
            .unwrap();
        res.shrink(b0.memory_bytes());
        let (b1, _) = stream
            .next_batch_with_row_ids(Some(&async_cancel), Some(&mut res))
            .await
            .unwrap()
            .unwrap();
        res.shrink(b1.memory_bytes());
        assert_eq!(res.size(), 0);

        async_cancel_flag.cancel();
        let gets_before = async_pack_s3.counters().gets;
        let err = stream
            .next_batch_with_row_ids(Some(&async_cancel), Some(&mut res))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
        assert_eq!(res.size(), 0);
        assert_eq!(async_pack_s3.counters().gets, gets_before);
    });
}

#[test]
fn scan_machine_and_iter_multi_wave_rg_payload_parity() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 144usize; // 3 mini-blocks * 48 rows
    let ids: Vec<i64> = (0..n as i64).collect();
    let one_mib = "m".repeat(1_048_576);
    let inputs: Vec<&str> = vec![one_mib.as_str(); n];
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(inputs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x88u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = n;
    opts.mini_block_size = 48; // 3 mini-blocks in 1 RG
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions::default(),
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer =
        CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb)).unwrap();
    writer.write_batch(&batch).unwrap();
    let (statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();

    let fx = Fixture {
        bytes: statam_cursor.into_inner(),
        pack: Some((pack_id, pack_cursor.into_inner())),
    };
    let req = || ScanRequest {
        projection: Some(vec![0, 1]),
        ..ScanRequest::default()
    };

    for remote in [false, true] {
        let gets = assert_parity(&fx, remote, "multi-wave RG payload parity", &req, true);
        assert!(
            gets.machine <= gets.reference,
            "remote={remote}: machine_gets {} > reference_gets {}",
            gets.machine,
            gets.reference
        );

        let src = Sources::new(&fx, remote, false);
        let cetra = src.cetra.reader();
        let OpenedCetraMeta {
            meta,
            tail_start,
            tail,
        } = open_meta(cetra.as_ref());
        let retained = remote.then_some((tail_start, tail));
        let mut machine = ScanMachine::new(Arc::new(meta), remote, retained, req(), true).unwrap();
        let mut res = FixedMemoryBudget::new(256 * 1024 * 1024);
        let mut batches = Vec::new();
        let mut row_ids = Vec::new();
        loop {
            match machine.poll(None, Some(&mut res)).unwrap() {
                ScanStep::Done => break,
                ScanStep::Batch {
                    batch,
                    row_ids: ids,
                } => {
                    assert_eq!(res.size(), batch.memory_bytes());
                    res.shrink(batch.memory_bytes());
                    assert_eq!(res.size(), 0);
                    let ids = ids.unwrap();
                    assert_eq!(ids.len(), batch.num_rows());
                    row_ids.extend_from_slice(&ids);
                    batches.push((batch, None));
                }
                ScanStep::NeedPackOpen { packs: to_open } => {
                    let opened = to_open
                        .into_iter()
                        .map(|r| {
                            let toc = src
                                .resolver
                                .resolve(r.pack_id)
                                .ok()
                                .map(|p| p.opened_pack_toc());
                            (r.pack_id, toc)
                        })
                        .collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
                ScanStep::NeedRanges { requests, .. } => {
                    let mut responses = Vec::with_capacity(requests.len());
                    for r in requests {
                        let bufs = match r.target {
                            IoTarget::Cetra => cetra.read_ranges(&r.ranges).unwrap(),
                            IoTarget::Pack(pid) => src
                                .resolver
                                .resolve(pid)
                                .unwrap()
                                .read_pack_ranges_raw(&r.ranges)
                                .unwrap(),
                        };
                        responses.push((r.target, bufs));
                    }
                    machine.feed_ranges(responses).unwrap();
                }
            }
        }
        assert_eq!(res.size(), 0);
        assert_eq!(batches.len(), 4);
        assert_eq!(row_ids, (0..n as u64).collect::<Vec<_>>());
        assert_eq!(flatten_rows(&batches), scan_rows(&fx, remote, &req()));
    }
}

#[test]
fn scan_machine_point_payload_unbounded_batches_pack_reads_rg_wide() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 256usize;
    let target_tid = [0xAAu8; 16];
    let other_tid = [0xBBu8; 16];
    let tids: Vec<[u8; 16]> = (0..n)
        .map(|i| if i % 2 == 0 { target_tid } else { other_tid })
        .collect();
    let inputs: Vec<String> = (0..n).map(|i| noise(i + 1, 8_000)).collect();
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
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n;
    opts.mini_block_size = 64; // 4 mini-blocks in 1 RG
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 128 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer =
        CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb)).unwrap();
    writer.write_batch(&batch).unwrap();
    let (statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();
    let pack_bytes = pack_cursor.into_inner();
    assert!(
        pack_bytes.len() > 1024 * 1024,
        "pack must exceed S3_CACHE_BLOCK_BYTES (1 MiB), got {} B",
        pack_bytes.len()
    );

    let fx = Fixture {
        bytes: statam_cursor.into_inner(),
        pack: Some((pack_id, pack_bytes.clone())),
    };
    let req = || ScanRequest {
        id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
        coalesce_mode: CoalesceMode::Point,
        projection: None,
        limit: None,
        ..ScanRequest::default()
    };

    for remote in [false, true] {
        let gets = assert_parity(&fx, remote, "point payload unbounded RG-wide", &req, true);
        assert!(gets.reference > 0);
        assert!(gets.machine <= gets.reference);
    }

    let cetra_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            fx.bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra_s3.as_ref());
    let meta = Arc::new(meta);

    let pack_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::clone(&pack_s3) as Arc<dyn RangeReader>).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);

    pack_s3.reset_counters();
    let mut machine = ScanMachine::new(
        Arc::clone(&meta),
        true,
        Some((tail_start, tail.clone())),
        req(),
        true,
    )
    .unwrap();
    let mut res = FixedMemoryBudget::new(64 * 1024 * 1024);
    let mut pack_range_waves = 0usize;
    let mut batches: Batches = Vec::new();
    loop {
        match machine.poll(None, Some(&mut res)).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { batch, row_ids } => {
                assert_eq!(res.size(), batch.memory_bytes());
                res.shrink(batch.memory_bytes());
                assert_eq!(res.size(), 0);
                batches.push((batch, row_ids));
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                if requests
                    .iter()
                    .any(|r| matches!(r.target, IoTarget::Pack(_)))
                {
                    pack_range_waves += 1;
                }
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra_s3.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    responses.push((r.target, bufs));
                }
                machine.feed_ranges(responses).unwrap();
            }
        }
    }
    assert_eq!(res.size(), 0);
    assert_eq!(batches.len(), 4);
    assert_eq!(pack_range_waves, 1);
    assert_eq!(flatten_rows(&batches), scan_rows(&fx, true, &req()));
    let counters = pack_s3.counters();
    assert!(
        counters.gets >= 1 && counters.gets < 4,
        "expected coalesced pack GET for entire RG (got {} GETs)",
        counters.gets
    );
    assert!(
        counters.bytes_from_s3 <= pack_bytes.len() as u64,
        "shared frames must be fetched at most once ({} B > {} B)",
        counters.bytes_from_s3,
        pack_bytes.len()
    );

    // Mid-RG cancel after 2 batches stops immediately with Cancelled, 0 extra pack GETs, and
    // exact budget rollback.
    let cancel_flag = Arc::new(AtomicCancelFlag::new());
    let cancel: Arc<dyn CancelFlag> = Arc::clone(&cancel_flag) as Arc<dyn CancelFlag>;
    let mut machine_cancel =
        ScanMachine::new(meta, true, Some((tail_start, tail)), req(), true).unwrap();
    let mut yielded = 0usize;
    while yielded < 2 {
        match machine_cancel.poll(Some(&cancel), Some(&mut res)).unwrap() {
            ScanStep::Batch { batch, .. } => {
                assert_eq!(res.size(), batch.memory_bytes());
                res.shrink(batch.memory_bytes());
                yielded += 1;
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine_cancel.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra_s3.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    responses.push((r.target, bufs));
                }
                machine_cancel.feed_ranges(responses).unwrap();
            }
            ScanStep::Done => panic!("expected 4 batches before Done"),
        }
    }
    assert_eq!(res.size(), 0);
    cancel_flag.cancel();
    let gets_before_cancel = pack_s3.counters().gets;
    let err = machine_cancel
        .poll(Some(&cancel), Some(&mut res))
        .unwrap_err();
    assert!(matches!(err, FormatError::Cancelled));
    assert_eq!(res.size(), 0);
    assert_eq!(pack_s3.counters().gets, gets_before_cancel);
    assert!(matches!(
        machine_cancel.poll(None, Some(&mut res)).unwrap_err(),
        FormatError::Corrupt { .. }
    ));
}

#[test]
fn scan_machine_top_k_underfilled_and_dynamic_rebatch_and_staged_handoff() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Int64, false),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();

    // Part 1: 4-RG fixture with `k = 50` where RG 0 has only 20 surviving rows (`tag == 1` on
    // MB 0 only, `tag == 0` on MB 1) and RGs 1..3 have 40 rows each (`tag == 1`), with
    // non-overlapping descending `ts` bounds. `plan_shared_top_k_p1_wave` anchors across RG 0 +
    // RG 1 in 1 shared wave, and `TopKTake` reuses staged `ts` + `tag` blocks with 0 extra
    // `.cetra` GETs.
    let mut bytes_underfilled = Vec::new();
    {
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 40,
            mini_block_size: 20,
            ..WriteOptions::default()
        };
        let mut w = CetraWriter::new(
            Cursor::new(&mut bytes_underfilled),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        // Unique incompressible slice per row within an RG (> 1 MiB per RG) so every RG's
        // `ts` + `tag` blocks sit strictly below `tail_start`.
        let pool = noise(7, 40 * 32 * 1024).into_bytes();
        for rg in 0..4usize {
            let base_ts = (4 - rg as i64) * 1_000;
            let ts_vals: Vec<i64> = (0..40).map(|i| base_ts + i as i64).collect();
            let tags: Vec<i64> = (0..40)
                .map(|i| if rg == 0 && i >= 20 { 0 } else { 1 })
                .collect();
            let pads: Vec<&[u8]> = (0..40)
                .map(|i| {
                    let off = i * 32 * 1024;
                    &pool[off..off + 32 * 1024]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ts_vals), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(tags), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                40,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let fx_underfilled = Fixture {
        bytes: bytes_underfilled,
        pack: None,
    };
    let req_underfilled = || ScanRequest {
        projection: Some(vec![0, 1]),
        predicates: vec![Predicate::new("tag", ZonePred::Eq(ZoneValue::I64(1)))],
        top_k: Some(TopKSpec::desc(0, 50)),
        ..ScanRequest::default()
    };

    for remote in [false, true] {
        let g = assert_parity(
            &fx_underfilled,
            remote,
            "top_k underfilled RG 0 + RG 1",
            &req_underfilled,
            true,
        );
        if remote {
            assert!(g.reference > 0);
        }
        let steps = b_machine_steps(&fx_underfilled, remote, req_underfilled());
        assert_eq!(steps.rows, 50);
        assert_eq!(
            steps.need_ranges, 1,
            "remote={remote}: RG 0 + RG 1 Phase-1 shared wave + TopKTake reuse must be 1 NeedRanges total"
        );
    }

    // Part 2: 4-RG fixture with `k = 50` (30 rows per RG, non-overlapping descending `ts`) where
    // a selective filter (`tag == 1`) leaves `heap.len() == 10 < 50` after wave 0 (`in_shared`
    // covers only RGs 0..1), triggering dynamic re-batching of RGs 2..3 on `remote = true`.
    let mut bytes_rebatch = Vec::new();
    {
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 30,
            mini_block_size: 15,
            ..WriteOptions::default()
        };
        let mut w = CetraWriter::new(
            Cursor::new(&mut bytes_rebatch),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let pool = noise(19, 30 * 42 * 1024).into_bytes();
        for rg in 0..4usize {
            let base_ts = (4 - rg as i64) * 1_000;
            let ts_vals: Vec<i64> = (0..30).map(|i| base_ts + i as i64).collect();
            // Spread `tag == 1` across both MBs of each RG so zone-map pruning keeps all RGs/MBs,
            // leaving 5 hits in RG 0, 5 in RG 1 (`heap.len() == 10 < 50`), and 20 each in RGs 2..3.
            let hits_in_rg = if rg < 2 { 5 } else { 20 };
            let tags: Vec<i64> = (0..30)
                .map(|i| {
                    let in_first = i < hits_in_rg / 2;
                    let in_second = i >= 15 && i < 15 + (hits_in_rg - hits_in_rg / 2);
                    i64::from(in_first || in_second)
                })
                .collect();
            let pads: Vec<&[u8]> = (0..30)
                .map(|i| {
                    let off = i * 42 * 1024;
                    &pool[off..off + 42 * 1024]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ts_vals), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(tags), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                30,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let fx_rebatch = Fixture {
        bytes: bytes_rebatch,
        pack: None,
    };
    let req_rebatch = || ScanRequest {
        projection: Some(vec![0, 1]),
        predicates: vec![Predicate::new("tag", ZonePred::Eq(ZoneValue::I64(1)))],
        top_k: Some(TopKSpec::desc(0, 50)),
        ..ScanRequest::default()
    };

    let g = assert_parity(
        &fx_rebatch,
        true,
        "top_k dynamic rebatch RGs 2..3",
        &req_rebatch,
        true,
    );
    assert!(g.reference > 0);
    let steps_rebatch = b_machine_steps(&fx_rebatch, true, req_rebatch());
    assert_eq!(steps_rebatch.rows, 50);
    // Wave 1 (RGs 0..1) + Wave 2 (re-batched RGs 2..3) + TopKTake (only RGs 0..1 need re-fetch,
    // since RGs 2..3 remain staged in `staged_cetra`): 3 NeedRanges total (vs 4 without rebatch).
    assert_eq!(steps_rebatch.need_ranges, 3);
}

#[test]
fn scan_machine_remote_unfiltered_cross_rg_wave_batches_gets_and_respects_limit() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Int64, false),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();
    // 4 RGs × 40 rows (2 MBs of 20) × 16 KiB unique incompressible noise = ~640 KiB/RG (> tail),
    // sorted `ts` so `sort_desc_hint` triggers `desc_limit`.
    let mut bytes = Vec::new();
    {
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 40,
            mini_block_size: 20,
            sort_cols: vec![0],
            ..WriteOptions::default()
        };
        let mut w =
            CetraWriter::new(Cursor::new(&mut bytes), Arc::clone(&schema), opts, None).unwrap();
        let pool = noise(31, 160 * 16 * 1024).into_bytes();
        for rg in 0..4usize {
            let base = rg as i64 * 40;
            let ts: Vec<i64> = (0..40).map(|i| base + i as i64).collect();
            let tags: Vec<i64> = (0..40).map(|i| base + i as i64).collect();
            let pads: Vec<&[u8]> = (0..40)
                .map(|i| {
                    let off = (rg * 40 + i) * 16 * 1024;
                    &pool[off..off + 16 * 1024]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ts), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(tags), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                40,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let fx = Fixture { bytes, pack: None };

    let req_unbounded = || ScanRequest {
        projection: Some(vec![0, 1, 2]),
        ..ScanRequest::default()
    };
    let g_unbounded = assert_parity(
        &fx,
        true,
        "remote unfiltered cross-rg unbounded",
        &req_unbounded,
        true,
    );
    assert!(g_unbounded.machine < g_unbounded.reference);
    let m_unbounded = run_machine(&fx, true, req_unbounded(), true);
    let r_unbounded = run_reference(&fx, true, req_unbounded(), true, false);
    assert!(m_unbounded.cetra_gets < r_unbounded.cetra_gets);
    let steps_unbounded = b_machine_steps(&fx, true, req_unbounded());
    assert_eq!(steps_unbounded.need_ranges, 1);
    assert_eq!(steps_unbounded.rows, 160);

    // Ascending limit 50: touches only RGs 0..1 in 1 `.cetra` wave without fetching RGs 2..3.
    let req_lim_asc = || ScanRequest {
        projection: Some(vec![0, 1, 2]),
        limit: Some(50),
        ..ScanRequest::default()
    };
    let g_asc = assert_parity(
        &fx,
        true,
        "remote unfiltered cross-rg limit asc",
        &req_lim_asc,
        true,
    );
    assert!(g_asc.machine < g_asc.reference);
    let steps_asc = b_machine_steps(&fx, true, req_lim_asc());
    assert_eq!(steps_asc.need_ranges, 1);
    assert_eq!(steps_asc.rows, 50);

    // Verify no byte beyond RG 1's end is requested on `limit: Some(50)` ascending.
    let src = Sources::new(&fx, true, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    let rg2_min_off = (0..schema.len())
        .flat_map(|c| meta.rg_blocks(c, 2).iter().map(|b| b.offset))
        .min()
        .unwrap();
    let mut m_asc = ScanMachine::new(
        Arc::new(meta),
        true,
        Some((tail_start, tail)),
        req_lim_asc(),
        false,
    )
    .unwrap();
    loop {
        match m_asc.poll(None, None).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { .. } => {}
            ScanStep::NeedRanges { requests, .. } => {
                for r in &requests {
                    for range in &r.ranges {
                        assert!(
                            range.end <= rg2_min_off,
                            "asc limit=50 must not read RG 2..3 (range {range:?}, rg2_min_off={rg2_min_off})"
                        );
                    }
                }
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                m_asc.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } => unreachable!(),
        }
    }

    // Descending limit 50: touches only RG 3 + RG 2 MB 1 in 1 `.cetra` wave without RG 0..1 or RG 2 MB 0.
    let req_lim_desc = || ScanRequest {
        projection: Some(vec![0, 1, 2]),
        limit: Some(50),
        sort_desc_hint: true,
        ..ScanRequest::default()
    };
    let g_desc = assert_parity(
        &fx,
        true,
        "remote unfiltered cross-rg limit desc",
        &req_lim_desc,
        true,
    );
    assert!(g_desc.machine < g_desc.reference);
    let steps_desc = b_machine_steps(&fx, true, req_lim_desc());
    assert_eq!(steps_desc.need_ranges, 1);
    assert_eq!(steps_desc.rows, 50);

    let OpenedCetraMeta {
        meta: meta_desc,
        tail_start: tail_start_desc,
        tail: tail_desc,
    } = open_meta(cetra.as_ref());
    let rg2_mb1_min_off = (0..schema.len())
        .map(|c| meta_desc.rg_blocks(c, 2)[1].offset)
        .min()
        .unwrap();
    let mut m_desc = ScanMachine::new(
        Arc::new(meta_desc),
        true,
        Some((tail_start_desc, tail_desc)),
        req_lim_desc(),
        false,
    )
    .unwrap();
    loop {
        match m_desc.poll(None, None).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { .. } => {}
            ScanStep::NeedRanges { requests, .. } => {
                for r in &requests {
                    for range in &r.ranges {
                        assert!(
                            range.start >= rg2_mb1_min_off,
                            "desc limit=50 must not read RG 0..1 or RG 2 MB 0 (range {range:?}, rg2_mb1_min_off={rg2_mb1_min_off})"
                        );
                    }
                }
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                m_desc.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } => unreachable!(),
        }
    }
}

#[test]
fn scan_machine_remote_point_cross_rg_wave_batches_gets() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("val", PhysicalType::Int64, false),
        FormatField::new("wide", PhysicalType::Binary, false),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();
    let mut bytes = Vec::new();
    {
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 40,
            mini_block_size: 20,
            ..WriteOptions::default()
        };
        let mut w =
            CetraWriter::new(Cursor::new(&mut bytes), Arc::clone(&schema), opts, None).unwrap();
        // Projected `wide` (~200 KiB/RG) vs unprojected `pad` (~40 KiB/RG): total ~960 KiB (> tail),
        // and cross-RG gap (~40 KiB) <= 192 KiB and <= `wide` (~200 KiB), so cross-RG Point
        // coalesces RGs into fewer S3 GETs AND 1 NeedRanges wave.
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let pool: Vec<u8> = (0..160 * 5 * 1024 + 4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect();
        for rg in 0..4usize {
            let ids: Vec<[u8; 16]> = (0..40).map(|i| trace_id_of(rg * 40 + i)).collect();
            let vals: Vec<i64> = (0..40).map(|i| (rg * 40 + i) as i64).collect();
            let wides: Vec<&[u8]> = (0..40)
                .map(|i| {
                    let off = (rg * 40 + i) * 5 * 1024;
                    &pool[off..off + 5 * 1024]
                })
                .collect();
            let pads: Vec<&[u8]> = (0..40)
                .map(|i| {
                    let off = (rg * 40 + i) * 1024;
                    &pool[off..off + 1024]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(
                                FixedBinaryBuffer::try_new(16, ids.into_flattened()).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(vals), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(wides).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                40,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let fx = Fixture { bytes, pack: None };
    let target_ids = vec![
        trace_id_of(5).to_vec(),
        trace_id_of(25).to_vec(),
        trace_id_of(45).to_vec(),
        trace_id_of(65).to_vec(),
        trace_id_of(85).to_vec(),
        trace_id_of(105).to_vec(),
        trace_id_of(125).to_vec(),
        trace_id_of(145).to_vec(),
    ];
    let req = || ScanRequest {
        projection: Some(vec![0, 1, 2]),
        id_lookups: vec![IdLookup {
            column: "id".to_owned(),
            values: target_ids.clone(),
        }],
        coalesce_mode: CoalesceMode::Point,
        ..ScanRequest::default()
    };

    let g = assert_parity(&fx, true, "remote point cross-rg", &req, true);
    assert!(g.machine < g.reference);
    let m = run_machine(&fx, true, req(), true);
    let r = run_reference(&fx, true, req(), true, false);
    assert!(m.cetra_gets < r.cetra_gets);
    let steps = b_machine_steps(&fx, true, req());
    assert_eq!(steps.need_ranges, 1);
    assert_eq!(steps.rows, 8);
}

#[test]
fn scan_machine_remote_filtered_cross_rg_per_rg_p2_fold_and_interleaved_order() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Int64, false),
        FormatField::new("wide", PhysicalType::Binary, false),
    ])
    .unwrap();

    let build_rgs = |wide_bytes_per_rg: &[usize]| -> Fixture {
        let mut bytes = Vec::new();
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 40,
            mini_block_size: 20,
            ..WriteOptions::default()
        };
        let mut w =
            CetraWriter::new(Cursor::new(&mut bytes), Arc::clone(&schema), opts, None).unwrap();
        let max_wide = wide_bytes_per_rg.iter().copied().max().unwrap_or(0);
        // Raw pseudo-random bytes (8 bits/byte) so Zstd does not shrink `1.8 MiB` below `1.5 MiB`.
        let mut x = 0xD1B5_4A32_D192_ED03u64;
        let pool: Vec<u8> = (0..max_wide + 4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect();
        for (rg, &rg_wide) in wide_bytes_per_rg.iter().enumerate() {
            let row_len = (rg_wide / 40).max(16);
            let ids: Vec<i64> = (0..40).map(|i| (rg * 40 + i) as i64).collect();
            // 2 hits per MB so every MB survives zone-map pruning.
            let tags: Vec<i64> = (0..40).map(|i| i64::from(i == 0 || i == 20)).collect();
            let wides: Vec<&[u8]> = (0..40)
                .map(|i| {
                    let off = (i * row_len) % (pool.len() - row_len);
                    &pool[off..off + row_len]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(tags), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(wides).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                40,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
        Fixture { bytes, pack: None }
    };

    let req = || ScanRequest {
        projection: Some(vec![0, 2]),
        predicates: vec![Predicate::new("tag", ZonePred::Eq(ZoneValue::I64(1)))],
        ..ScanRequest::default()
    };

    // Part 1: 4-RG narrow filter with small P2 (~400 KiB/RG < 1.5 MiB) folds all 4 RGs into 1 Wave 1.
    let fx_4rg = build_rgs(&[400 * 1024; 4]);
    let g_4rg = assert_parity(&fx_4rg, true, "remote filtered 4-RG P2 fold", &req, true);
    assert!(g_4rg.machine < g_4rg.reference);
    let steps_4rg = b_machine_steps(&fx_4rg, true, req());
    assert_eq!(steps_4rg.need_ranges, 1);
    assert_eq!(steps_4rg.rows, 8);

    // Part 2: Per-RG fold edge case (1.0 MiB + 1.0 MiB > 1.5 MiB): each RG's P2 <= 1.5 MiB,
    // sum ~2.0 MiB > 1.5 MiB -> BOTH RGs fold into Wave 1 (`cetra_gets == 1`).
    let fx_2rg = build_rgs(&[1024 * 1024, 1024 * 1024]);
    let g_2rg = assert_parity(
        &fx_2rg,
        true,
        "remote filtered 2-RG per-RG fold 1.0+1.0",
        &req,
        true,
    );
    assert!(g_2rg.machine <= g_2rg.reference);
    let m_2rg = run_machine(&fx_2rg, true, req(), true);
    assert_eq!(m_2rg.cetra_gets, 1);
    let steps_2rg = b_machine_steps(&fx_2rg, true, req());
    assert_eq!(steps_2rg.need_ranges, 1);

    // Part 3: Interleaved folded + unfolded RGs:
    // RG 0 & RG 2 have > 1.5 MiB P2 (`NeedsP2`), RG 1 & RG 3 have < 1.5 MiB P2 (`Ready`).
    // Must emit Wave 1 + Wave 2 (2 NeedRanges) and yield rows in strict ascending RG order [0, 1, 2, 3].
    let fx_interleaved = build_rgs(&[1800 * 1024, 100 * 1024, 1800 * 1024, 100 * 1024]);
    let g_interleaved = assert_parity(
        &fx_interleaved,
        true,
        "remote filtered interleaved NeedsP2/Ready order",
        &req,
        true,
    );
    assert!(g_interleaved.machine < g_interleaved.reference);
    let steps_interleaved = b_machine_steps(&fx_interleaved, true, req());
    assert_eq!(steps_interleaved.need_ranges, 2);
    let m_interleaved = run_machine(&fx_interleaved, true, req(), true);
    let got_ids: Vec<i64> = flatten_rows(&m_interleaved.batches)
        .into_iter()
        .map(|row| match row[0] {
            ScalarValue::Int64(v) => v,
            ref other => panic!("expected Int64 id, got {other:?}"),
        })
        .collect();
    assert_eq!(got_ids, vec![0, 20, 40, 60, 80, 100, 120, 140]);
}

#[test]
fn scan_machine_remote_has_payload_sub_cross_rg_wave1_staging_preserves_parity() {
    // 3-RG L1Compact fixture with external `.ctpk` pack, Wave-1 `filter_str` (~100 KiB/RG) and
    // Wave-2 `pad` (~40 KiB/RG): total ~420 KiB > `DEFAULT_TAIL_HINT` (192 KiB), while gaps
    // between RGs (`~40 KiB <= 64 KiB`) allow `SubWaveStage` to coalesce Wave 1 into fewer GETs.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Int64, false),
        FormatField::new("filter_str", PhysicalType::Utf8, false),
        FormatField::new("pad", PhysicalType::Binary, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let pack_id = [0x71u8; 16];
    let opts = WriteOptions {
        profile: WriteProfile::L1Compact,
        pack_mode: PackMode::External,
        row_group_size: 40,
        mini_block_size: 20,
        pack_id: Some(pack_id),
        payload_cols: vec!["input".to_owned()],
        ..WriteOptions::default()
    };
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 32 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut w = CetraWriter::new_with_owned_pack(
        Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts,
        Some(pb),
    )
    .unwrap();
    let mut x = 0x517C_C1B7_2722_0A95u64;
    let pool: Vec<u8> = (0..120 * 1024 + 4096)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect();
    for rg in 0..3usize {
        let ids: Vec<i64> = (0..40).map(|i| (rg * 40 + i) as i64).collect();
        let tags: Vec<i64> = (0..40).map(|i| i64::from(i % 10 == 0)).collect();
        let filter_strs: Vec<String> = (0..40)
            .map(|i| {
                if i == 10 {
                    "hit".to_owned()
                } else if i % 2 == 0 {
                    format!("aaa_{rg}_{i}_{}", noise(rg * 200 + i, 3_500))
                } else {
                    format!("zzz_{rg}_{i}_{}", noise(rg * 200 + i, 3_500))
                }
            })
            .collect();
        let pads: Vec<&[u8]> = (0..40)
            .map(|i| {
                let off = (rg * 40 + i) * 1024;
                &pool[off..off + 1024]
            })
            .collect();
        let inputs: Vec<String> = (0..40)
            .map(|i| {
                if i == 10 {
                    format!("NEEDLE_HIT_{rg}_payload_{}", noise(rg * 100 + i, 3_500))
                } else {
                    format!(
                        "filler_{rg}_{i}_payload_{}",
                        noise(rg * 100 + i + 50, 3_500)
                    )
                }
            })
            .collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(tags), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(filter_strs.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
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
            40,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
    }
    let (cetra_cursor, _stats, owned_pack) = w.finish_into_inner().unwrap();
    let (pack_cursor, _pstats) = owned_pack.unwrap();
    let fx = Fixture {
        bytes: cetra_cursor.into_inner(),
        pack: Some((pack_id, pack_cursor.into_inner())),
    };

    // Narrow predicates + payload substring (`!PreProbe` because `predicates` is non-empty),
    // projecting `id` and `pad` (`filter_str` is decoded in Wave 1 across all 3 RGs).
    let req = || ScanRequest {
        projection: Some(vec![0, 3]),
        predicates: vec![
            Predicate::new("tag", ZonePred::Eq(ZoneValue::I64(1))),
            Predicate::new(
                "filter_str",
                ZonePred::Eq(ZoneValue::Bytes(b"hit".to_vec())),
            ),
        ],
        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT")]],
        ..ScanRequest::default()
    };

    let g = assert_parity(
        &fx,
        true,
        "remote has_payload_sub cross-rg wave1",
        &req,
        true,
    );
    assert!(g.machine < g.reference);
    let m = run_machine(&fx, true, req(), true);
    let r = run_reference(&fx, true, req(), true, false);
    assert!(m.cetra_gets < r.cetra_gets);

    // Verify `remaining_rgs` in `Debug` never underflows and Wave 1 across all 3 RGs stages once.
    let src = Sources::new(&fx, true, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_meta(cetra.as_ref());
    let total_rgs = meta.rg_dir.len();
    assert_eq!(total_rgs, 3);
    src.reset();
    let mut machine =
        ScanMachine::new(Arc::new(meta), true, Some((tail_start, tail)), req(), true).unwrap();
    let mut saw_sub_wave_stage = false;
    loop {
        let step = machine.poll(None, None).unwrap();
        let dbg = format!("{machine:?}");
        if dbg.contains("SubWaveStage") {
            saw_sub_wave_stage = true;
        }
        let rem_marker = "remaining_rgs: ";
        let rem_start = dbg.find(rem_marker).unwrap() + rem_marker.len();
        let rem_len = dbg[rem_start..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(dbg[rem_start..].len());
        let remaining_rgs: usize = dbg[rem_start..rem_start + rem_len].parse().unwrap();
        assert!(
            remaining_rgs < total_rgs,
            "remaining_rgs ({remaining_rgs}) must stay < total_rgs ({total_rgs}): {dbg}"
        );
        match step {
            ScanStep::Done => break,
            ScanStep::Batch { .. } => {}
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|p| {
                        let toc = src
                            .resolver
                            .resolve(p.pack_id)
                            .ok()
                            .map(|pack| pack.opened_pack_toc());
                        (p.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                let mut resps = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => src
                            .resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    resps.push((r.target, bufs));
                }
                machine.feed_ranges(resps).unwrap();
            }
        }
    }
    assert!(
        saw_sub_wave_stage,
        "expected SubWaveStage for 3-RG payload_sub scan"
    );
}

#[test]
fn scan_machine_local_mode_remains_per_rg_for_cancel_and_streaming() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();
    let mut bytes = Vec::new();
    {
        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            row_group_size: 20,
            mini_block_size: 20,
            ..WriteOptions::default()
        };
        let mut w =
            CetraWriter::new(Cursor::new(&mut bytes), Arc::clone(&schema), opts, None).unwrap();
        let pool = noise(79, 80 * 4 * 1024).into_bytes();
        for rg in 0..4usize {
            let ids: Vec<i64> = (0..20).map(|i| (rg * 20 + i) as i64).collect();
            let pads: Vec<&[u8]> = (0..20)
                .map(|i| {
                    let off = (rg * 20 + i) * 4 * 1024;
                    &pool[off..off + 4 * 1024]
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                crate::column::BinaryBuffer::try_from_slices(pads).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                20,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let fx = Fixture { bytes, pack: None };
    let req = || ScanRequest {
        projection: Some(vec![0, 1]),
        ..ScanRequest::default()
    };

    // On local (`remote = false`), 4 RGs must still issue 1 `.cetra` wave per RG (`need_ranges == 4`).
    let steps = b_machine_steps(&fx, false, req());
    assert_eq!(steps.need_ranges, 4);
    assert_eq!(steps.rows, 80);

    // Mid-scan cancel after RG 1 (2 batches) stops immediately with 0 reads of RGs 2..3.
    let src = Sources::new(&fx, false, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta { meta, .. } = open_meta(cetra.as_ref());
    let rg2_min_off = (0..schema.len())
        .flat_map(|c| meta.rg_blocks(c, 2).iter().map(|b| b.offset))
        .min()
        .unwrap();
    src.reset();
    let cancel_flag = Arc::new(AtomicCancelFlag::new());
    let cancel: Arc<dyn CancelFlag> = Arc::clone(&cancel_flag) as Arc<dyn CancelFlag>;
    let mut machine = ScanMachine::new(Arc::new(meta), false, None, req(), false).unwrap();
    let mut yielded = 0usize;
    while yielded < 2 {
        match machine.poll(Some(&cancel), None).unwrap() {
            ScanStep::Batch { .. } => yielded += 1,
            ScanStep::NeedRanges { requests, .. } => {
                for r in &requests {
                    for range in &r.ranges {
                        assert!(
                            range.end <= rg2_min_off,
                            "local streaming before RG 2 must not read RGs 2..3 (range {range:?}, rg2_min_off={rg2_min_off})"
                        );
                    }
                }
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                machine.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } => unreachable!(),
            ScanStep::Done => panic!("expected batches for RG 0 and RG 1"),
        }
    }
    let gets_after_rg1 = src.gets().0;
    cancel_flag.cancel();
    let err = machine.poll(Some(&cancel), None).unwrap_err();
    assert!(matches!(err, FormatError::Cancelled));
    assert_eq!(src.gets().0, gets_after_rg1);
}

#[test]
fn scan_machine_peek_next_wave_ranges_matches_actual_next_wave_bit_exact() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("blob", PhysicalType::Binary, false),
    ])
    .unwrap();

    // 6 RGs × 1,500 rows × 16 KiB repetitive Binary = ~144 MiB raw (> 128 MiB P1_WAVE_MAX_RAW_BYTES),
    // compressed with LZ4 to < 2 MiB stored (<< 32 MiB LOOKAHEAD_WAVE_MAX_BYTES).
    let n_rgs = 6usize;
    let rows_per_rg = 1_500usize;
    let filler = vec![b'A'; 16 * 1024];
    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = rows_per_rg;
    let mut raw_file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        Cursor::new(&mut raw_file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    for rg in 0..n_rgs {
        let start = (rg * rows_per_rg) as i64;
        let ids: Vec<i64> = (start..start + rows_per_rg as i64).collect();
        let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(rows_per_rg);
        for local in 0..rows_per_rg {
            let mut b = filler.clone();
            // Keep the 16-byte zone-map prefix identical across all RGs so all 6 RGs survive pruning.
            b[32..40].copy_from_slice(&(start + local as i64).to_le_bytes());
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
                        DecodedFlat::Binary(
                            crate::column::BinaryBuffer::try_from_slices(
                                blobs.iter().map(Vec::as_slice),
                            )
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

    let fx = Fixture {
        bytes: raw_file_bytes,
        pack: None,
    };
    let open_with_small_tail = |src: &dyn RangeReader| -> OpenedCetraMeta {
        let mut machine = OpenMachine::new(src.file_len(), Some(64)).unwrap();
        loop {
            match machine.poll().unwrap() {
                OpenStep::NeedRange(range) => {
                    let buf = src.read_range(range).unwrap();
                    machine.feed(buf).unwrap();
                }
                OpenStep::Done(opened) => return *opened,
            }
        }
    };
    let req = || ScanRequest {
        projection: Some(vec![0]),
        predicates: vec![Predicate::new(
            "blob",
            ZonePred::Ge(ZoneValue::Bytes(vec![b'A'; 16])),
        )],
        ..ScanRequest::default()
    };

    // Remote unbounded filtered scan: Wave 0 enters `Active` (5 RGs), RG 5 stays in `rg_order`
    // for Wave 1. `peek_next_wave_ranges()` must match Wave 1's `NeedRanges` bit-for-bit.
    let src = Sources::new(&fx, true, false);
    let cetra = src.cetra.reader();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = open_with_small_tail(cetra.as_ref());
    let meta = Arc::new(meta);
    let mut machine = ScanMachine::new(
        Arc::clone(&meta),
        true,
        Some((tail_start, tail.clone())),
        req(),
        false,
    )
    .unwrap();
    // Before Wave 0 enters `Active`, `peek_next_wave_ranges()` returns `None`.
    assert!(machine.peek_next_wave_ranges().is_none());

    let mut peeked: Option<Vec<Range<u64>>> = None;
    let mut wave_0_rows = 0usize;
    let wave_1_requests: Option<Vec<TargetRangeRequest>>;
    loop {
        match machine.poll(None, None).unwrap() {
            ScanStep::Batch { batch, .. } => {
                if peeked.is_none() {
                    assert!(machine.is_active());
                    let p = machine
                        .peek_next_wave_ranges()
                        .expect("expected Wave 1 lookahead ranges while Wave 0 is Active");
                    let wave1_bytes: u64 = p.iter().map(|r| r.end - r.start).sum();
                    assert!(wave1_bytes > 0);
                    assert!(wave1_bytes <= super::scan::LOOKAHEAD_WAVE_MAX_BYTES);
                    // Verify byte cap enforcement without allocating >32 MiB of noise.
                    assert!(
                        machine
                            .peek_next_wave_ranges_with_cap(wave1_bytes - 1)
                            .is_none()
                    );
                    assert_eq!(
                        machine.peek_next_wave_ranges_with_cap(wave1_bytes),
                        Some(p.clone())
                    );
                    peeked = Some(p);
                }
                wave_0_rows += batch.num_rows();
            }
            ScanStep::NeedRanges { requests, .. } => {
                if peeked.is_some() {
                    wave_1_requests = Some(requests.clone());
                    let resps = requests
                        .into_iter()
                        .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                        .collect();
                    machine.feed_ranges(resps).unwrap();
                    break;
                }
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                machine.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } | ScanStep::Done => unreachable!(),
        }
    }
    let peeked = peeked.expect("Wave 0 should have yielded batches");
    assert_eq!(wave_0_rows, 5 * rows_per_rg);
    assert_eq!(
        wave_1_requests.unwrap(),
        vec![TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: peeked,
        }]
    );

    // Local mode (`is_remote == false`): `peek_next_wave_ranges()` must return `None`.
    let mut local_machine = ScanMachine::new(Arc::clone(&meta), false, None, req(), false).unwrap();
    loop {
        match local_machine.poll(None, None).unwrap() {
            ScanStep::Batch { .. } => {
                assert!(local_machine.is_active());
                assert!(local_machine.peek_next_wave_ranges().is_none());
                break;
            }
            ScanStep::NeedRanges { requests, .. } => {
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                local_machine.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } | ScanStep::Done => unreachable!(),
        }
    }

    // Bounded remote scan (`limit.is_some()`): `peek_next_wave_ranges()` must return `None`.
    let mut limited_req = req();
    limited_req.limit = Some(2 * rows_per_rg);
    let mut limited_machine = ScanMachine::new(
        Arc::clone(&meta),
        true,
        Some((tail_start, tail)),
        limited_req,
        false,
    )
    .unwrap();
    loop {
        match limited_machine.poll(None, None).unwrap() {
            ScanStep::Batch { .. } => {
                assert!(limited_machine.is_active());
                assert!(limited_machine.peek_next_wave_ranges().is_none());
                break;
            }
            ScanStep::NeedRanges { requests, .. } => {
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                limited_machine.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } | ScanStep::Done => unreachable!(),
        }
    }
}

#[test]
fn scan_machine_peek_next_wave_ranges_unfiltered_matches_actual_next_wave_bit_exact() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("blob", PhysicalType::Binary, false),
    ])
    .unwrap();

    // 3 RGs × 96 rows × 256 KiB incompressible bytes (~24 MiB/RG, ~72 MiB total > 64 MiB
    // `IO_WAVE_MAX_BYTES`): Wave 0 reads RGs 0..1 (~48 MiB), Wave 1 reads RG 2 (~24 MiB <=
    // 32 MiB `LOOKAHEAD_WAVE_MAX_BYTES`).
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut rand_chunk = vec![0u8; 256 * 1024];
    for w in rand_chunk.as_chunks_mut::<8>().0 {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *w = rng.to_le_bytes();
    }

    let n_rgs = 3usize;
    let rows_per_rg = 96usize;
    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = rows_per_rg;
    let mut raw_file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        Cursor::new(&mut raw_file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    for rg in 0..n_rgs {
        let start = (rg * rows_per_rg) as i64;
        let ids: Vec<i64> = (start..start + rows_per_rg as i64).collect();
        let mut blobs = Vec::with_capacity(rows_per_rg);
        for local in 0..rows_per_rg {
            let mut b = rand_chunk.clone();
            let salt = ((start + local as i64) as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
            for (k, chunk) in b.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                let v = u64::from_le_bytes(*chunk) ^ salt.wrapping_add(k as u64);
                *chunk = v.to_le_bytes();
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
                        DecodedFlat::Binary(
                            crate::column::BinaryBuffer::try_from_slices(
                                blobs.iter().map(Vec::as_slice),
                            )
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

    let fx = Fixture {
        bytes: raw_file_bytes,
        pack: None,
    };
    let src = Sources::new(&fx, true, false);
    let cetra = src.cetra.reader();
    let mut open_machine = OpenMachine::new(cetra.file_len(), Some(64)).unwrap();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = loop {
        match open_machine.poll().unwrap() {
            OpenStep::NeedRange(range) => {
                let buf = cetra.read_range(range).unwrap();
                open_machine.feed(buf).unwrap();
            }
            OpenStep::Done(opened) => break *opened,
        }
    };
    let req = ScanRequest {
        projection: Some(vec![0, 1]),
        ..ScanRequest::default()
    };
    let mut machine =
        ScanMachine::new(Arc::new(meta), true, Some((tail_start, tail)), req, false).unwrap();
    assert!(machine.peek_next_wave_ranges().is_none());

    let mut peeked: Option<Vec<Range<u64>>> = None;
    let mut wave_1_requests: Option<Vec<TargetRangeRequest>> = None;
    let mut total_rows = 0usize;
    loop {
        match machine.poll(None, None).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { batch, .. } => {
                if peeked.is_none() {
                    assert!(machine.is_active());
                    let p = machine
                        .peek_next_wave_ranges()
                        .expect("expected Wave 1 lookahead ranges for unfiltered scan");
                    let wave1_bytes: u64 = p.iter().map(|r| r.end - r.start).sum();
                    assert!(wave1_bytes > 0);
                    assert!(wave1_bytes <= super::scan::LOOKAHEAD_WAVE_MAX_BYTES);
                    assert!(
                        machine
                            .peek_next_wave_ranges_with_cap(wave1_bytes - 1)
                            .is_none()
                    );
                    assert_eq!(
                        machine.peek_next_wave_ranges_with_cap(wave1_bytes),
                        Some(p.clone())
                    );
                    peeked = Some(p);
                }
                total_rows += batch.num_rows();
            }
            ScanStep::NeedRanges { requests, .. } => {
                if peeked.is_some() && wave_1_requests.is_none() {
                    wave_1_requests = Some(requests.clone());
                }
                let resps = requests
                    .into_iter()
                    .map(|r| (r.target, cetra.read_ranges(&r.ranges).unwrap()))
                    .collect();
                machine.feed_ranges(resps).unwrap();
            }
            ScanStep::NeedPackOpen { .. } => unreachable!(),
        }
    }
    let peeked = peeked.expect("Wave 0 should have yielded batches");
    assert_eq!(total_rows, n_rgs * rows_per_rg);
    assert_eq!(
        wave_1_requests.unwrap(),
        vec![TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: peeked,
        }]
    );
}

#[test]
fn scan_machine_remote_multi_rg_point_wave_external_payload_parity_and_batched_gets() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("wide", PhysicalType::Binary, false),
        FormatField::new("input", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 4 RGs × 64 rows (2 MBs of 32 per RG = 256 rows): `wide` keeps `.cetra` > default tail so
    // PointWave issues 1 coalesced `.cetra` wave across all 4 RGs, and `input` goes to an
    // external pack (> 1 MiB) so `step_point_wave_batch` exercises `has_payload_proj == true`.
    let n_rgs = 4usize;
    let rows_per_rg = 64usize;
    let target_tid = [0xAAu8; 16];
    let other_tid = [0xBBu8; 16];
    let pack_id = [0x92u8; 16];

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = 32;
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 128 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer = CetraWriter::new_with_owned_pack(
        Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts,
        Some(pb),
    )
    .unwrap();
    for rg in 0..n_rgs {
        let base = rg * rows_per_rg;
        let tids: Vec<[u8; 16]> = (0..rows_per_rg)
            .map(|i| if i % 2 == 0 { target_tid } else { other_tid })
            .collect();
        let wides: Vec<String> = (0..rows_per_rg)
            .map(|i| noise(base + i + 10_000, 1_024))
            .collect();
        let inputs: Vec<String> = (0..rows_per_rg)
            .map(|i| noise(base + i + 1, 8_000))
            .collect();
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
                        DecodedFlat::Binary(
                            crate::column::BinaryBuffer::try_from_slices(
                                wides.iter().map(String::as_bytes),
                            )
                            .unwrap(),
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
            rows_per_rg,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
    }
    let (statam_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();
    let pack_bytes = pack_cursor.into_inner();
    assert!(pack_bytes.len() > 1024 * 1024);

    let fx = Fixture {
        bytes: statam_cursor.into_inner(),
        pack: Some((pack_id, pack_bytes.clone())),
    };
    let req = || ScanRequest {
        id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
        coalesce_mode: CoalesceMode::Point,
        projection: None,
        limit: None,
        ..ScanRequest::default()
    };

    let gets = assert_parity(&fx, true, "remote multi-rg point wave payload", &req, true);
    assert!(gets.reference > 0);
    assert!(gets.machine <= gets.reference);

    let cetra_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            fx.bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let mut open_machine = OpenMachine::new(cetra_s3.file_len(), Some(64)).unwrap();
    let OpenedCetraMeta {
        meta,
        tail_start,
        tail,
    } = loop {
        match open_machine.poll().unwrap() {
            OpenStep::NeedRange(range) => {
                let buf = cetra_s3.read_range(range).unwrap();
                open_machine.feed(buf).unwrap();
            }
            OpenStep::Done(opened) => break *opened,
        }
    };
    let meta = Arc::new(meta);

    let pack_s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            SimulatedS3Config {
                mode: SimulatedS3Mode::Direct {
                    coalesce_gap_bytes: 0,
                },
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::clone(&pack_s3) as Arc<dyn RangeReader>).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);

    cetra_s3.reset_counters();
    pack_s3.reset_counters();
    let mut machine = ScanMachine::new(meta, true, Some((tail_start, tail)), req(), true).unwrap();
    let mut cetra_range_waves = 0usize;
    let mut pack_range_waves = 0usize;
    let mut batches: Batches = Vec::new();
    loop {
        match machine.poll(None, None).unwrap() {
            ScanStep::Done => break,
            ScanStep::Batch { batch, row_ids } => batches.push((batch, row_ids)),
            ScanStep::NeedPackOpen { packs: to_open } => {
                let opened = to_open
                    .into_iter()
                    .map(|r| {
                        let toc = resolver
                            .resolve(r.pack_id)
                            .ok()
                            .map(|p| p.opened_pack_toc());
                        (r.pack_id, toc)
                    })
                    .collect();
                machine.feed_pack_opens(opened).unwrap();
            }
            ScanStep::NeedRanges { requests, .. } => {
                if requests.iter().any(|r| r.target == IoTarget::Cetra) {
                    cetra_range_waves += 1;
                }
                if requests
                    .iter()
                    .any(|r| matches!(r.target, IoTarget::Pack(_)))
                {
                    pack_range_waves += 1;
                }
                let mut responses = Vec::with_capacity(requests.len());
                for r in requests {
                    let bufs = match r.target {
                        IoTarget::Cetra => cetra_s3.read_ranges(&r.ranges).unwrap(),
                        IoTarget::Pack(pid) => resolver
                            .resolve(pid)
                            .unwrap()
                            .read_pack_ranges_raw(&r.ranges)
                            .unwrap(),
                    };
                    responses.push((r.target, bufs));
                }
                machine.feed_ranges(responses).unwrap();
            }
        }
    }
    assert_eq!(cetra_range_waves, 1);
    assert!(
        pack_range_waves >= 1 && pack_range_waves <= n_rgs,
        "expected at most 1 RG-wide pack wave per RG (got {pack_range_waves}, n_rgs={n_rgs})"
    );
    assert_eq!(batches.len(), n_rgs * 2);
    assert_eq!(flatten_rows(&batches), scan_rows(&fx, true, &req()));
    let pack_counters = pack_s3.counters();
    assert!(
        pack_counters.gets >= 1 && pack_counters.gets < (n_rgs * 2) as u64,
        "expected RG-batched pack GETs across {n_rgs} RGs (got {} GETs)",
        pack_counters.gets
    );
    assert!(pack_counters.bytes_from_s3 <= pack_bytes.len() as u64);
}

#[test]
fn ts03_zero_hint_skips_pre_probe_and_cr01_deferral_and_overlaps_wave1() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 1_024usize;
    let pack_id = [0x93u8; 16];
    let ids: Vec<i64> = (0..n).map(|i| i as i64).collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            if i == 500 {
                format!("NEEDLE_HIT_ALPHA_500_{}", noise(i, 300))
            } else {
                format!("row_{i:04}_{}", noise(i, 300))
            }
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

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned()];
    opts.row_group_size = n;
    opts.mini_block_size = 512;
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            enable_trigram_skip: false,
            target_frame_raw_bytes: 16 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer = CetraWriter::new_with_owned_pack(
        Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts,
        Some(pb),
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    let (cetra_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();
    let fx = Fixture {
        bytes: cetra_cursor.into_inner(),
        pack: Some((pack_id, pack_cursor.into_inner())),
    };

    let src = Sources::new(&fx, true, false);
    let OpenedCetraMeta { meta, .. } = open_meta(src.cetra.reader().as_ref());
    assert_eq!(meta.schema_meta.pack_hints.len(), 1);
    assert_eq!(meta.schema_meta.pack_hints[0].ts03_len, 0);
    let input_pidx = meta.schema_meta.schema.index_of("input").unwrap();
    assert!(meta.has_chunk_row_index(input_pidx));
    let payload_ref_ranges: Vec<Range<u64>> = meta
        .rg_blocks(input_pidx, 0)
        .iter()
        .filter(|b| b.stored_len > 0)
        .map(|b| b.offset..b.offset + u64::from(b.stored_len))
        .collect();
    assert!(payload_ref_ranges.len() >= 2);
    let meta = Arc::new(meta);

    for (needle, expected_rows) in [
        ("NEEDLE_HIT_ALPHA_500", vec![vec![ScalarValue::Int64(500)]]),
        ("ABSENT_NEEDLE_XYZ999", Vec::new()),
    ] {
        let req = || substring_req("input", needle, None, vec![0]);
        let expected = scan_rows(&fx, true, &req());
        assert_eq!(expected, expected_rows);

        src.reset();
        let mut machine = ScanMachine::new(Arc::clone(&meta), true, None, req(), false).unwrap();
        let mut saw_wave1 = false;
        let mut pack_open_before_wave1 = false;
        let mut batches: Batches = Vec::new();
        loop {
            match machine.poll(None, None).unwrap() {
                ScanStep::Done => break,
                ScanStep::Batch { batch, row_ids } => batches.push((batch, row_ids)),
                ScanStep::NeedPackOpen { packs } => {
                    if !saw_wave1 {
                        pack_open_before_wave1 = true;
                    }
                    let opened = packs
                        .into_iter()
                        .map(|r| {
                            let toc = src
                                .resolver
                                .resolve(r.pack_id)
                                .ok()
                                .map(|p| p.opened_pack_toc());
                            (r.pack_id, toc)
                        })
                        .collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
                ScanStep::NeedRanges {
                    requests,
                    prefetch_packs,
                } => {
                    if !saw_wave1 {
                        saw_wave1 = true;
                        let prefetch_ids: Vec<[u8; 16]> =
                            prefetch_packs.iter().map(|p| p.pack_id).collect();
                        assert_eq!(
                            prefetch_ids,
                            vec![pack_id],
                            "Wave 1 must prefetch the external pack in the same step for {needle}"
                        );
                        let cetra_req = requests
                            .iter()
                            .find(|r| r.target == IoTarget::Cetra)
                            .expect("Wave 1 must fetch .cetra blocks");
                        for pr in &payload_ref_ranges {
                            assert!(
                                cetra_req
                                    .ranges
                                    .iter()
                                    .any(|r| r.start <= pr.start && r.end >= pr.end),
                                "Wave 1 must fetch PayloadRefs {pr:?} eagerly without CR01 deferral"
                            );
                        }
                    }
                    let mut responses = Vec::with_capacity(requests.len());
                    for r in requests {
                        let bufs = match r.target {
                            IoTarget::Cetra => src.cetra.reader().read_ranges(&r.ranges).unwrap(),
                            IoTarget::Pack(pid) => src
                                .resolver
                                .resolve(pid)
                                .unwrap()
                                .read_pack_ranges_raw(&r.ranges)
                                .unwrap(),
                        };
                        responses.push((r.target, bufs));
                    }
                    machine.feed_ranges(responses).unwrap();
                }
            }
        }
        assert!(saw_wave1, "expected Wave 1 NeedRanges for {needle}");
        assert!(
            !pack_open_before_wave1,
            "ScanMachine must not emit NeedPackOpen before Wave 1 when ts03_len == 0"
        );
        assert_eq!(flatten_rows(&batches), expected);
    }
}

#[test]
fn ts03_zero_hint_preserves_later_all_null_clause_pruning() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("col_a", PhysicalType::Utf8, true),
        FormatField::new("col_b", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 1_024usize;
    let pack_id = [0x94u8; 16];
    let ids: Vec<i64> = (0..n).map(|i| i as i64).collect();
    let col_a: Vec<String> = (0..n)
        .map(|i| format!("a_{i:04}_{}", noise(i, 300)))
        .collect();
    let col_b: Vec<&str> = vec![""; n];
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(col_a.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(col_b).unwrap()),
                    Some(Bitmap::new_zeroed(n)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["col_a".to_owned(), "col_b".to_owned()];
    opts.row_group_size = n;
    opts.mini_block_size = 512;
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new_streaming(
        pack_id,
        PackWriteOptions {
            enable_trigram_skip: false,
            target_frame_raw_bytes: 16 * 1024,
            ..PackWriteOptions::default()
        },
        Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer = CetraWriter::new_with_owned_pack(
        Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts,
        Some(pb),
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    let (cetra_cursor, _, owned_pack) = writer.finish_into_inner().unwrap();
    let (pack_cursor, _) = owned_pack.unwrap();
    let fx = Fixture {
        bytes: cetra_cursor.into_inner(),
        pack: Some((pack_id, pack_cursor.into_inner())),
    };

    let req = || ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![
            vec![SubstringQuery::like("col_a", "foo")],
            vec![SubstringQuery::like("col_b", "bar")],
        ],
        ..ScanRequest::default()
    };

    // 1. Remote ScanMachine: pruned in PreProbe with 0 pack opens and 0 Wave-1 .cetra reads.
    let src = Sources::new(&fx, true, false);
    let OpenedCetraMeta { meta, .. } = open_meta(src.cetra.reader().as_ref());
    assert_eq!(meta.schema_meta.pack_hints.len(), 1);
    assert_eq!(meta.schema_meta.pack_hints[0].ts03_len, 0);
    src.reset();
    let mut machine = ScanMachine::new(Arc::new(meta), true, None, req(), false).unwrap();
    match machine.poll(None, None).unwrap() {
        ScanStep::Done => {}
        other => panic!("expected immediate ScanStep::Done, got {other:?}"),
    }
    assert_eq!(src.gets(), (0, 0));

    // 2. Sync CetraReader::scan: pruned with 0 .ctpk opens and 0 Wave-1 .cetra reads.
    let sync_src = Sources::new(&fx, true, false);
    let counting_packs = Arc::new(CountingResolver {
        inner: Arc::clone(&sync_src.resolver),
        resolves: AtomicU64::new(0),
    });
    let reader = CetraReader::open(
        sync_src.cetra.reader(),
        Some(Arc::clone(&counting_packs) as Arc<dyn PackResolver>),
    )
    .unwrap();
    sync_src.reset();
    let batches = reader.scan(&req()).unwrap();
    assert!(batches.is_empty());
    assert_eq!(counting_packs.resolves.load(Ordering::Relaxed), 0);
    assert_eq!(sync_src.gets(), (0, 0));
}
