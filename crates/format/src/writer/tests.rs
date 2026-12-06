use std::io::{Seek, SeekFrom};

use crate::column::{
    DecodedDictColumn, DecodedList, DecodedRleColumn, DecodedStruct, FixedBinaryBuffer,
    MapUtf8Buffer, RawUtf8Buffer, Utf8Buffer,
};
use crate::types::{FormatField, ScalarValue};

use super::rg_encode::MIN_PARALLEL_RG_ROWS;
use super::*;
use crate::format::{
    COL_FLAG_BLOOM_IN_HOT_TAIL, COL_FLAG_DICT_IN_HOT_TAIL, COL_FLAG_HAS_TRIGRAM_INDEX, Encoding,
    MAX_HOT_TAIL_BYTES,
};
use crate::io::SliceReader;
use crate::payload::pack::{ChunkPackReader, PackWriteOptions};
use crate::reader::{CetraReader, InMemoryPackResolver, PackResolver, ScanRequest, SubstringQuery};

#[test]
fn l0fast_skips_widerow_dict_probing_and_narrow_trigram_skips_dict() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("input_preview", PhysicalType::Utf8, false),
        FormatField::new("output_preview", PhysicalType::Utf8, false),
        FormatField::new("request_params", PhysicalType::Utf8, false),
        FormatField::new("status_message", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // Low cardinality on all columns (only 3 distinct values across 64 rows).
    let n = 64usize;
    let vals: Vec<String> = (0..n).map(|i| format!("val_{}", i % 3)).collect();
    let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let make_col = || {
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs.iter().copied()).unwrap()),
                None,
            )
            .unwrap(),
        )
    };
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![make_col(), make_col(), make_col(), make_col(), make_col()],
        n,
    )
    .unwrap();

    // L0Fast: `name` (Core) gets FileDict, WideRow preview/params/status_message MUST NOT.
    let mut opts_l0 = test_spans_write_options(WriteProfile::L0Fast);
    opts_l0.bloom_cols.clear();
    opts_l0.hot_bloom_col = None;
    let mut l0_bytes = Vec::new();
    let mut w0 = CetraWriter::new(
        std::io::Cursor::new(&mut l0_bytes),
        Arc::clone(&schema),
        opts_l0,
        None,
    )
    .unwrap();
    w0.write_batch(&batch).unwrap();
    w0.finish().unwrap();
    let r0 = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    assert_ne!(
        r0.meta().col_dir[0].col_flags & COL_FLAG_HAS_FILE_DICT,
        0,
        "Core narrow Utf8 col `name` should get FileDict"
    );
    for wide_idx in 1..=4 {
        assert_eq!(
            r0.meta().col_dir[wide_idx].col_flags & COL_FLAG_HAS_FILE_DICT,
            0,
            "L0Fast must NOT probe FileDict on WideRow col {wide_idx}"
        );
    }

    // L1Compact: `name` is Dict-encoded -> must skip narrow trigram index!
    let mut opts_l1 = test_spans_write_options(WriteProfile::L1Compact);
    opts_l1.bloom_cols.clear();
    opts_l1.hot_bloom_col = None;
    let mut l1_bytes = Vec::new();
    let mut w1 = CetraWriter::new(
        std::io::Cursor::new(&mut l1_bytes),
        Arc::clone(&schema),
        opts_l1,
        None,
    )
    .unwrap();
    w1.write_batch(&batch).unwrap();
    w1.finish().unwrap();
    let r1 = CetraReader::open(Arc::new(SliceReader::new(l1_bytes)), None).unwrap();
    assert_eq!(
        r1.meta().col_dir[0].col_flags & COL_FLAG_HAS_TRIGRAM_INDEX,
        0,
        "Dict-encoded `name` must not build NarrowTrigram index"
    );
}

#[test]
fn w4_bypass_writes_uncompressed_raw_pack_frames_without_trigrams() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let pack_id = [0x55u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned()];
    opts.pack_id = Some(pack_id);

    // 128 rows of high-entropy incompressible 2 KiB ASCII strings -> triggers W4 bypass after 64 chunks.
    let n = 128usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut payloads = Vec::with_capacity(n);
    for i in 0..n {
        let mut s = format!("W4_ROW_{i:04}_");
        for _ in 0..2048 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'!' + ((rng >> 56) as u8 % 90)) as char);
        }
        payloads.push(s);
    }
    let p_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(p_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_opts = PackWriteOptions {
        #[cfg(miri)]
        codec: Codec::Lz4,
        #[cfg(not(miri))]
        codec: Codec::Zstd,
        zstd_level: 3,
        target_frame_raw_bytes: 16 * 1024,
        enable_trigram_skip: true,
        posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
        max_frame_raw_bytes_cap: None,
        compress_toc_lz4: true,
        write_threads: 1,
        emit_hash_table: true,
    };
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

    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap());
    let ps = pack_reader.postscript();
    assert_eq!(ps.trigram_off, 0);
    assert_eq!(ps.trigram_len, 0);
    assert_eq!(ps.posting_len, 0);
    assert_eq!(ps.flags & crate::format::PACK_FLAG_HAS_TRIGRAM, 0);
    assert_eq!(ps.flags & crate::format::PACK_FLAG_HAS_POSTING, 0);
    assert!(
        pack_reader.read_pack_trigram_bloom().unwrap().is_none(),
        "bypass-dominated W4 pack must omit TS03 pack_bloom"
    );
    assert!(
        pack_reader.unindexed_frame_ids().unwrap().is_empty(),
        "bypass-dominated W4 pack omits TS03 so unindexed_frame_ids must be empty"
    );

    // Also verify append_raw_bypass falls back to Codec::None on truly incompressible bytes.
    let mut raw_pb = ChunkPackBuilder::new([0x66u8; 16], pack_opts);
    let mut incomp = vec![0u8; 20 * 1024];
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for b in &mut incomp {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = (s >> 24) as u8;
    }
    raw_pb.append_raw_bypass(&incomp).unwrap();
    let mut raw_pack_bytes = Vec::new();
    raw_pb.finish(&mut raw_pack_bytes).unwrap();
    let raw_pack_reader =
        ChunkPackReader::open(Arc::new(SliceReader::new(raw_pack_bytes))).unwrap();
    assert_eq!(raw_pack_reader.toc().frames[0].codec, Codec::None);
    assert_eq!(raw_pack_reader.toc().frames[0].filter_len, 0);
    assert_eq!(raw_pack_reader.postscript().posting_len, 0);
    assert_eq!(raw_pack_reader.postscript().trigram_len, 0);
    assert!(raw_pack_reader.read_pack_trigram_bloom().unwrap().is_none());
    assert!(raw_pack_reader.read_posting_meta().unwrap().is_none());

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let resolver: Arc<dyn PackResolver> = Arc::new(resolver);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::clone(&resolver)),
    )
    .unwrap();
    reader.verify_full().unwrap();
    let out = reader.scan(&ScanRequest::default()).unwrap();
    assert_eq!(out[0].num_rows(), n);
    assert_eq!(
        out[0].column(1).unwrap().get_scalar(120).unwrap(),
        ScalarValue::Utf8(payloads[120].clone())
    );

    // Substring search still finds exact hits in both early indexed rows and bypass rows.
    for (row_idx, needle) in [
        (10usize, b"W4_ROW_0010_" as &[u8]),
        (120usize, b"W4_ROW_0120_"),
    ] {
        let hits = reader
            .scan(&ScanRequest {
                substrings: vec![vec![SubstringQuery {
                    column: "input".to_owned(),
                    needle: needle.to_vec(),
                    case_insensitive: false,
                }]],
                ..ScanRequest::default()
            })
            .unwrap();
        let hit_rows: Vec<i64> = hits
            .iter()
            .flat_map(|b| {
                (0..b.num_rows()).map(|r| match b.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Int64(v) => v,
                    other => panic!("unexpected id scalar: {other:?}"),
                })
            })
            .collect();
        assert_eq!(hit_rows, vec![row_idx as i64]);
    }
}

#[test]
fn hot_tail_stays_within_1mib_and_keeps_small_dicts_when_compressed_fits() {
    // Test with small RG/MB sizes producing thousands of blocks + primary/secondary blooms + small dict.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("status_code", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 64;
    opts.mini_block_size = 32;

    // 8,192 rows -> 128 RGs * 2 MBs * 3 cols = 768 blocks (~49 KiB raw block_dir)
    // + unique trace_id/span_id blooms + small status_code FileDict.
    let n = 8_192usize;
    let tids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let sids: Vec<[u8; 8]> = (0..n).map(|i| (i as u64).to_be_bytes()).collect();
    let statuses: Vec<&str> = (0..n)
        .map(|i| if i % 2 == 0 { "OK" } else { "ERR" })
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, (tids).into_flattened()).unwrap(),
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
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(statuses).unwrap()),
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
    let stats = w.finish().unwrap();
    assert!(
        stats.hot_tail_bytes <= DEFAULT_TAIL_HINT,
        "hot_tail_bytes {} exceeded 192 KiB DEFAULT_TAIL_HINT",
        stats.hot_tail_bytes
    );

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    reader.verify_full().unwrap();
    assert_ne!(
        reader.meta().col_dir[0].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL,
        0
    );
    assert_ne!(
        reader.meta().col_dir[2].col_flags & COL_FLAG_DICT_IN_HOT_TAIL,
        0,
        "small FileDict must remain in Hot Tail when compressed Hot Tail <= 56 KiB"
    );
}

#[test]
fn write_batch_with_empty_prechunked_after_partial_rg_preserves_external_payloads() {
    use crate::payload::pack::PackWriteOptions;
    use crate::reader::{InMemoryPackResolver, PackResolver};

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let make_batch = |ids: &[i64], payloads: &[&str]| {
        DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids.to_vec()), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().copied()).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            ids.len(),
        )
        .unwrap()
    };

    let p0 = format!("partial_l0_0_{}", "a".repeat(600));
    let p1 = "inline_1".to_owned();
    let p2 = format!("prechunked_empty_2_{}", "b".repeat(700));
    let p3 = format!("prechunked_empty_3_{}", "c".repeat(800));
    let b1 = make_batch(&[0, 1], &[&p0, &p1]);
    let b2 = make_batch(&[2, 3], &[&p2, &p3]);
    let expected = [p0, p1, p2, p3];

    // 1. L0Fast: partial RG via write_batch + write_batch_with_prechunked_refs with empty map.
    let mut l0_opts = test_spans_write_options(WriteProfile::L0Fast);
    l0_opts.payload_cols = vec!["input".to_owned()];
    l0_opts.row_group_size = 8;
    l0_opts.mini_block_size = 4;

    let mut l0_bytes = Vec::new();
    let mut w0 = CetraWriter::new(
        std::io::Cursor::new(&mut l0_bytes),
        Arc::clone(&schema),
        l0_opts,
        None,
    )
    .unwrap();
    w0.write_batch(&b1).unwrap();
    w0.write_batch_with_prechunked_refs(&b2, &HashMap::new(), None)
        .unwrap();
    w0.finish().unwrap();

    let r0 = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    r0.verify_full().unwrap();
    let out0 = r0.scan(&ScanRequest::default()).unwrap();
    assert_eq!(out0.len(), 1);
    assert_eq!(out0[0].num_rows(), 4);
    for (idx, exp) in expected.iter().enumerate() {
        assert_eq!(
            out0[0].column(1).unwrap().get_scalar(idx).unwrap(),
            ScalarValue::Utf8(exp.clone())
        );
    }

    // 2. L1Compact with ChunkPackBuilder: partial RG via write_batch + empty prechunked.
    let pack_id = [0x5Au8; 16];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: default_l1_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: true,
        },
    );
    let mut l1_opts = test_spans_write_options(WriteProfile::L1Compact);
    l1_opts.payload_cols = vec!["input".to_owned()];
    l1_opts.row_group_size = 8;
    l1_opts.mini_block_size = 4;
    l1_opts.pack_id = Some(pack_id);

    let mut l1_bytes = Vec::new();
    {
        let mut w1 = CetraWriter::new(
            std::io::Cursor::new(&mut l1_bytes),
            Arc::clone(&schema),
            l1_opts,
            Some(&mut pb),
        )
        .unwrap();
        w1.write_batch(&b1).unwrap();
        w1.write_batch_with_prechunked_refs(&b2, &HashMap::new(), None)
            .unwrap();
        w1.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let resolver: Arc<dyn PackResolver> = Arc::new(resolver);

    let r1 = CetraReader::open(Arc::new(SliceReader::new(l1_bytes)), Some(resolver)).unwrap();
    r1.verify_full().unwrap();
    let out1 = r1.scan(&ScanRequest::default()).unwrap();
    assert_eq!(out1.len(), 1);
    assert_eq!(out1[0].num_rows(), 4);
    for (idx, exp) in expected.iter().enumerate() {
        assert_eq!(
            out1[0].column(1).unwrap().get_scalar(idx).unwrap(),
            ScalarValue::Utf8(exp.clone())
        );
    }
}

#[test]
fn wide_row_file_dict_caps_entries_and_memory_bytes() {
    use crate::format::COL_FLAG_HAS_FILE_DICT;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input_preview", PhysicalType::Utf8, true),
        FormatField::new("output_preview", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 2_048usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    // 512 unique ~600 B previews (~307 KiB > 256 KiB DICT_PASSTHROUGH_MAX_BYTES): must NOT build a FileDict.
    let large_previews: Vec<String> = (0..n)
        .map(|i| format!("preview_{:04}_{}", i % 512, "x".repeat(590)))
        .collect();
    // 64 unique ~16 B previews (~1 KiB <= 256 KiB cap): MAY build a FileDict.
    let small_previews: Vec<String> = (0..n).map(|i| format!("short_{:02}_ok", i % 64)).collect();

    let large_refs: Vec<&str> = large_previews.iter().map(String::as_str).collect();
    let small_refs: Vec<&str> = small_previews.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(large_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(small_refs).unwrap()),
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
    opts.mini_block_size = 512;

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
    assert_eq!(
        reader.meta().col_dir[1].col_flags & COL_FLAG_HAS_FILE_DICT,
        0,
        "WideRow column > 256 KiB (DICT_PASSTHROUGH_MAX_BYTES) dict memory must not build a FileDict"
    );
    assert_ne!(
        reader.meta().col_dir[2].col_flags & COL_FLAG_HAS_FILE_DICT,
        0,
        "compact WideRow column <= 1024 entries and <= 256 KiB may keep a FileDict"
    );
}

fn make_mt_spans_batch(n: usize) -> (Arc<FormatSchema>, DecodedBatch) {
    use crate::column::MapUtf8Buffer;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("status", PhysicalType::Utf8, false),
        FormatField::new("model", PhysicalType::Utf8, true),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("metadata", PhysicalType::map_utf8(), true),
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("cost_total", PhysicalType::Float64, false),
        FormatField::new("total_tokens", PhysicalType::Int64, false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("user_id", PhysicalType::Utf8, true),
        FormatField::new("session_id", PhysicalType::Utf8, true),
        FormatField::new("duration_ns", PhysicalType::Int64, false),
        FormatField::new("provider", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
        FormatField::new("prompt_tokens", PhysicalType::Int64, false),
        FormatField::new("input_preview", PhysicalType::Utf8, true),
        FormatField::new("all_null_col", PhysicalType::Utf8, true),
        FormatField::new("const_str_col", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("output", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let statuses: Vec<&str> = (0..n)
        .map(|i| if i % 5 == 0 { "ERR" } else { "OK" })
        .collect();
    let models: Vec<&str> = (0..n).map(|i| ["m-a", "m-b", "m-c"][i % 3]).collect();
    // High-cardinality unique `name` so FileDict is skipped and narrow_trigram_cols activates.
    let names: Vec<String> = (0..n)
        .map(|i| format!("span-op-{i:05}-{}", "x".repeat(24)))
        .collect();
    let start_times: Vec<i64> = (0..n)
        .map(|i| 1_700_000_000_000_000_000 + (i as i64) * 1_000)
        .collect();

    let build_map = |prefix: &str| -> DecodedColumn {
        let mut offsets = Vec::with_capacity(n + 1);
        offsets.push(0u32);
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        for i in 0..n {
            keys.push(format!("{prefix}.env"));
            vals.push(if i % 2 == 0 {
                "prod".to_owned()
            } else {
                "dev".to_owned()
            });
            keys.push(format!("{prefix}.region"));
            vals.push(format!("r{}", i % 4));
            if i % 10 == 0 {
                keys.push(format!("{prefix}.rare_{i}"));
                vals.push(format!("v_{i}"));
            }
            offsets.push(keys.len() as u32);
        }
        let kd = RawUtf8Buffer::try_from_slices(keys.iter().map(String::as_str)).unwrap();
        let vd = RawUtf8Buffer::try_from_slices(vals.iter().map(String::as_str)).unwrap();
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(
                    MapUtf8Buffer::try_new(offsets, kd, vd, None).unwrap(),
                )),
                None,
            )
            .unwrap(),
        )
    };

    let trace_ids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&((i / 4) as u64).to_le_bytes());
            b
        })
        .collect();
    let costs: Vec<f64> = (0..n).map(|i| (i as f64) * 0.001).collect();
    let tokens: Vec<i64> = (0..n).map(|i| 100 + (i as i64 % 500)).collect();
    let span_ids: Vec<[u8; 8]> = (0..n).map(|i| (i as u64).to_be_bytes()).collect();
    let users: Vec<String> = (0..n).map(|i| format!("u_{:02}", i % 16)).collect();
    let sessions: Vec<String> = (0..n).map(|i| format!("s_{:02}", i % 32)).collect();
    let durations: Vec<i64> = (0..n).map(|i| 10_000 + (i as i64 * 7)).collect();
    let providers: Vec<&str> = (0..n).map(|i| ["openai", "anthropic"][i % 2]).collect();
    let prompt_tokens: Vec<i64> = (0..n).map(|i| 50 + (i as i64 % 200)).collect();
    let previews: Vec<String> = (0..n)
        .map(|i| format!("preview-{i:04}-{}", "abc ".repeat(16)))
        .collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "[{{\"role\":\"user\",\"content\":\"msg-{i:04}-{}\"}}]",
                "Z".repeat(600)
            )
        })
        .collect();
    let outputs: Vec<String> = (0..n)
        .map(|i| format!("reply-{i:04}-{}", "W".repeat(400)))
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(statuses).unwrap()),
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
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(names.iter().map(String::as_str)).unwrap(),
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
            build_map("m"),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, (trace_ids).into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Float64(costs), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(tokens), None).unwrap(),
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
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(users.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(sessions.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(durations), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(providers).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            build_map("a"),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(prompt_tokens), None).unwrap(),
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
            DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::Utf8), n).unwrap(),
            DecodedColumn::try_new_const(ScalarValue::Utf8("constant_tag".to_owned()), n).unwrap(),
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
                        Utf8Buffer::try_from_slices(outputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();
    (schema, batch)
}

#[test]
fn writer_l1_multithreaded_is_bit_exact_with_single_threaded() {
    let total_n = 1_250usize;
    let (schema, batch) = make_mt_spans_batch(total_n);
    let pack_id = [0xC1u8; 16];

    let run = |threads: usize,
               src: &DecodedBatch,
               split_at: Option<usize>|
     -> (Vec<u8>, Vec<u8>, WriteStats) {
        let pack_opts = PackWriteOptions {
            write_threads: threads,
            target_frame_raw_bytes: 32 * 1024,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.row_group_size = 1_024;
        opts.mini_block_size = 128;
        opts.pack_id = Some(pack_id);
        opts.write_threads = threads;

        let mut statam_bytes = Vec::new();
        let stats = {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut statam_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            if let Some(mid) = split_at {
                w.write_batch(&src.slice(0, mid).unwrap()).unwrap();
                w.write_batch(&src.slice(mid, src.num_rows() - mid).unwrap())
                    .unwrap();
            } else {
                w.write_batch(src).unwrap();
            }
            w.finish().unwrap()
        };
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        (statam_bytes, pack_bytes, stats)
    };

    let (s_0t, p_0t, st_0t) = run(0, &batch, Some(300));
    let (s_1t, p_1t, st_1t) = run(1, &batch, Some(300));
    let (s_4t, p_4t, st_4t) = run(4, &batch, Some(300));
    assert_eq!(st_1t, st_0t);
    assert_eq!(s_1t, s_0t, ".cetra L1 output must be bit-exact 1T vs 0T");
    assert_eq!(p_1t, p_0t, ".ctpk output must be bit-exact 1T vs 0T");
    assert_eq!(st_1t, st_4t);
    assert_eq!(s_1t, s_4t, ".cetra L1 output must be bit-exact 1T vs 4T");
    assert_eq!(p_1t, p_4t, ".ctpk output must be bit-exact 1T vs 4T");

    // 1-row tiny-flush parity check with write_threads = 8 (gated to 1T RG path).
    let one_row = batch.slice(0, 1).unwrap();
    let (one_s1, one_p1, one_st1) = run(1, &one_row, None);
    let (one_s8, one_p8, one_st8) = run(8, &one_row, None);
    assert_eq!(one_st1, one_st8);
    assert_eq!(one_s1, one_s8, "1-row L1 output must be bit-exact 1T vs 8T");
    assert_eq!(one_p1, one_p8, "1-row L1 .ctpk must be bit-exact 1T vs 8T");

    let pack_reader = Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(p_4t))).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let reader =
        CetraReader::open(Arc::new(SliceReader::new(s_4t)), Some(Arc::new(resolver))).unwrap();
    reader.verify_full().unwrap();
    assert!(reader.meta().rg_dir.len() >= 2);
    assert!(reader.meta().rg_dir[0].row_count >= MIN_PARALLEL_RG_ROWS as u32);
    assert!(!reader.meta().schema_meta.shredded_maps.is_empty());
    let scanned = reader.scan(&ScanRequest::default()).unwrap();
    let total_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, total_n);
}

#[test]
fn writer_l0_multithreaded_is_bit_exact_with_single_threaded() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("status", PhysicalType::Utf8, false),
        FormatField::new("duration_ns", PhysicalType::Int64, false),
        FormatField::new("input_preview", PhysicalType::Utf8, true),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // Build >= 1_024 rows and > 3 MiB of L0 local payloads so RG0 exercises
    // parallel RG encoding and LocalL0PayloadBuilder queues >= 6 frames.
    let n = 1_250usize;
    let tids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let statuses: Vec<&str> = (0..n)
        .map(|i| if i % 3 == 0 { "ERR" } else { "OK" })
        .collect();
    let durs: Vec<i64> = (0..n).map(|i| 1000 + i as i64 * 17).collect();
    let previews: Vec<String> = (0..n).map(|i| format!("prev-{i:04}")).collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "{{\"idx\":{i:04},\"data\":\"{}\"}}",
                "payload_chunk_".repeat(200)
            )
        })
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, (tids).into_flattened()).unwrap(),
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
                DecodedFlatColumn::try_new(DecodedFlat::Int64(durs), None).unwrap(),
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

    let run =
        |threads: usize, src: &DecodedBatch, split_at: Option<usize>| -> (Vec<u8>, WriteStats) {
            let mut opts = test_spans_write_options(WriteProfile::L0Fast);
            opts.row_group_size = 1_024;
            opts.mini_block_size = 128;
            opts.write_threads = threads;
            let mut out = Vec::new();
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut out),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            if let Some(mid) = split_at {
                w.write_batch(&src.slice(0, mid).unwrap()).unwrap();
                w.write_batch(&src.slice(mid, src.num_rows() - mid).unwrap())
                    .unwrap();
            } else {
                w.write_batch(src).unwrap();
            }
            let stats = w.finish().unwrap();
            (out, stats)
        };

    let (bytes_0t, stats_0t) = run(0, &batch, Some(300));
    let (bytes_1t, stats_1t) = run(1, &batch, Some(300));
    let (bytes_4t, stats_4t) = run(4, &batch, Some(300));
    assert_eq!(stats_1t, stats_0t);
    assert_eq!(
        bytes_1t, bytes_0t,
        ".cetra L0 output must be bit-exact 1T vs 0T"
    );
    assert_eq!(stats_1t, stats_4t);
    assert!(stats_4t.l0_payload_bytes > 0);
    assert_eq!(
        bytes_1t, bytes_4t,
        ".cetra L0 output with multi-frame L0 local payloads must be bit-exact 1T vs 4T"
    );

    // 1-row tiny-flush parity check with write_threads = 8 (gated to 1T RG path).
    let one_row = batch.slice(0, 1).unwrap();
    let (one_1t, one_s1) = run(1, &one_row, None);
    let (one_8t, one_s8) = run(8, &one_row, None);
    assert_eq!(one_s1, one_s8);
    assert_eq!(one_1t, one_8t, "1-row L0 output must be bit-exact 1T vs 8T");

    let reader = CetraReader::open(Arc::new(SliceReader::new(bytes_4t)), None).unwrap();
    reader.verify_full().unwrap();
    assert!(reader.meta().rg_dir.len() >= 2);
    assert!(reader.meta().rg_dir[0].row_count >= MIN_PARALLEL_RG_ROWS as u32);
    let scanned = reader.scan(&ScanRequest::default()).unwrap();
    let total_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, n);
    assert_eq!(
        scanned[0].column(4).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Utf8(inputs[0].clone())
    );
}

#[test]
fn writer_single_chunk_only_omits_edge_table_and_preserves_substring_parity() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 64usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let payloads: Vec<String> = (0..n)
        .map(|i| {
            let marker = if i % 16 == 5 {
                "NeedleSingleAlpha"
            } else {
                "OtherSingleText"
            };
            format!(
                "{{\"row\":{i:04},\"tag\":\"{marker}\",\"pad\":\"{}\"}}",
                "x".repeat(420)
            )
        })
        .collect();
    let p_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(p_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x71u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    assert_eq!(opts.mini_block_size, 8_192);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned()];

    let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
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
    let pack_stats = pb.finish(&mut pack_bytes).unwrap();
    assert_eq!(pack_stats.edge_table_bytes, 0);

    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap());
    assert_eq!(pack_reader.postscript().edge_table_len, 0);

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(statam_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    reader.verify_full().unwrap();

    let like_hits = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"NeedleSingleAlpha".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    let like_rows: usize = like_hits.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(like_rows, 4);

    let ilike_hits = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"needlesinglealpha".to_vec(),
                case_insensitive: true,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    let ilike_rows: usize = ilike_hits.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(ilike_rows, 4);

    let miss_hits = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"NotPresentAnywhere".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        miss_hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        0
    );
}

#[test]
fn writer_mixed_single_and_multi_chunk_zeros_non_boundary_edges_and_matches_seams() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 100usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut payloads = Vec::with_capacity(n);
    for i in 0..96usize {
        payloads.push(format!(
            "{{\"single_id\":{i:04},\"marker\":\"ONLY_SINGLE_{i:04}\",\"pad\":\"{}\"}}",
            "a".repeat(500)
        ));
    }
    // Multi-chunk JSON array rows (including continuation) with a seam-spanning needle:
    // element 0 ends with `SEAM_LEFT`, element 1 starts with `SEAM_RIGHT`, so the seam
    // contains `SEAM_LEFT"},{"role":"assistant","txt":"SEAM_RIGHT`.
    let json_prefix = format!(
        "[{{\"role\":\"user\",\"txt\":\"{}SEAM_LEFT\"}}",
        "u".repeat(300)
    );
    payloads.push(format!(
        "{json_prefix},{{\"role\":\"assistant\",\"txt\":\"SEAM_RIGHT{}\"}}]",
        "v".repeat(300)
    ));
    payloads.push(format!(
        "{json_prefix},{{\"role\":\"assistant\",\"txt\":\"SEAM_RIGHT_CONT{}\"}}]",
        "w".repeat(300)
    ));
    // Also add > MAX_CHUNK (~80 KiB) plain-text multi-chunk rows spanning CDC seams.
    let big_a = format!("{}BIG_CDC_PART_A", "c".repeat(45_000));
    let big_b = format!("BIG_CDC_PART_B{}", "d".repeat(45_000));
    payloads.push(format!("{big_a}{big_b}"));
    payloads.push(format!(
        "{{\"single_tail\":true,\"pad\":\"{}\"}}",
        "z".repeat(450)
    ));

    let p_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(p_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x72u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.payload_cols = vec!["input".to_owned()];

    let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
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
    let pack_stats = pb.finish(&mut pack_bytes).unwrap();
    assert!(pack_stats.edge_table_bytes > 0);

    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap());
    let flat_edges = pack_reader.read_edge_table_flat().unwrap();
    assert_eq!(flat_edges.len(), pack_stats.chunk_count as usize);

    // First 96 chunks belong exclusively to single-chunk rows -> edges must be zeroed.
    let mut zeroed_count = 0usize;
    let mut non_zero_count = 0usize;
    for cid in 0..pack_stats.chunk_count {
        if flat_edges.head(cid).is_empty() && flat_edges.tail(cid).is_empty() {
            zeroed_count += 1;
        } else {
            non_zero_count += 1;
        }
    }
    assert!(
        zeroed_count >= 96,
        "expected >= 96 zeroed non-boundary chunks, got {zeroed_count}"
    );
    assert!(
        non_zero_count >= 4,
        "expected boundary chunks to keep non-empty edges"
    );

    // Compare edge_table_bytes against a pack with full untracked edges for the same chunks.
    let mut baseline_pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    for cid in 0..pack_stats.chunk_count {
        let chunk = pack_reader.read_chunks(&[cid]).unwrap();
        baseline_pb.intern_chunk(&chunk[&cid]).unwrap();
    }
    let mut baseline_bytes = Vec::new();
    let baseline_stats = baseline_pb.finish(&mut baseline_bytes).unwrap();
    assert!(
        pack_stats.edge_table_bytes < baseline_stats.edge_table_bytes,
        "tracked mixed edge_table_bytes ({}) should be smaller than untracked ({})",
        pack_stats.edge_table_bytes,
        baseline_stats.edge_table_bytes
    );

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(statam_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    reader.verify_full().unwrap();

    // Seam-spanning LIKE & ILIKE across JSON array element boundaries must match rows 96 & 97.
    let seam_needle = b"SEAM_LEFT\"},{\"role\":\"assistant\",\"txt\":\"SEAM_RIGHT";
    let seam_like = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: seam_needle.to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        seam_like.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        2
    );

    let seam_ilike_needle = b"seam_left\"},{\"ROLE\":\"ASSISTANT\",\"txt\":\"seam_right";
    let seam_ilike = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: seam_ilike_needle.to_vec(),
                case_insensitive: true,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        seam_ilike.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        2
    );

    // Large multi-chunk row (row 98) must match at both interior and across any CDC boundary.
    let big_like = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"BIG_CDC_PART_ABIG_CDC_PART_B".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        big_like.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        1
    );
}

#[test]
fn b5_streaming_writer_nonzero_cursor_offset_patches_header_and_leaves_eof() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("msg", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20, 30, 40]), None).unwrap(),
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

    let prefix = b"PREFIX_HEADER_BYTES_12345";
    let mut backing = prefix.to_vec();
    let mut cursor = std::io::Cursor::new(&mut backing);
    cursor.seek(SeekFrom::End(0)).unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.row_group_size = 2;
    opts.mini_block_size = 2;
    let mut writer = CetraWriter::new(&mut cursor, Arc::clone(&schema), opts, None).unwrap();
    writer.write_batch(&batch).unwrap();
    let stats = writer.finish().unwrap();

    assert_eq!(stats.num_row_groups, 2);
    assert_eq!(
        cursor.position(),
        prefix.len() as u64 + stats.total_bytes,
        "finish() must leave output cursor positioned at EOF"
    );
    assert_eq!(&backing[..prefix.len()], prefix);
    assert_eq!(
        backing.len() as u64,
        prefix.len() as u64 + stats.total_bytes
    );

    let statam_slice = backing[prefix.len()..].to_vec();
    let reader = CetraReader::open(Arc::new(SliceReader::new(statam_slice)), None).unwrap();
    reader.verify_full().unwrap();
    let batches = reader.scan(&ScanRequest::default()).unwrap();
    let total_rows: usize = batches.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, 4);
}

#[test]
fn b6_encoded_rg_byte_cap_splits_incompressible_keeps_compressible_and_validates_bounds() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 1. Invalid max_row_group_bytes (0 or > MAX_BATCH_DECODED_BYTES / 2) returns BoundsExceeded
    //    before writing anything to `out`.
    for bad_cap in [0usize, MAX_BATCH_DECODED_BYTES / 2 + 1] {
        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.max_row_group_bytes = bad_cap;
        let mut buf = Vec::new();
        let err = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
        assert!(buf.is_empty());
    }

    // Deterministic pseudo-random printable ASCII generator (incompressible).
    let make_random_ascii = |seed: u64, len: usize| -> String {
        let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            out.push((b'!' + (s % 94) as u8) as char);
        }
        out
    };

    // 2a. Uniform incompressible L0 batch > max_row_group_bytes (256 KiB) auto-splits into multiple valid RGs.
    let n_uniform = 32usize;
    let uniform_payloads: Vec<String> = (0..n_uniform)
        .map(|i| make_random_ascii(100 + i as u64, 32 * 1024)) // 32 * 32 KiB = 1 MiB incompressible
        .collect();
    let uniform_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..n_uniform as i64).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            uniform_payloads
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
        n_uniform,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = WriteOptions::new(profile);
        opts.payload_cols = vec!["input".to_owned()];
        opts.row_group_size = 131_072;
        opts.max_row_group_bytes = 256 * 1024;
        let mut out = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut out),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&uniform_batch).unwrap();
        let stats = w.finish().unwrap();
        assert!(
            stats.num_row_groups >= 3,
            "expected >= 3 RGs for 1 MiB incompressible batch with 256 KiB cap ({profile:?}), got {}",
            stats.num_row_groups
        );
        let reader = CetraReader::open(Arc::new(SliceReader::new(out)), None).unwrap();
        reader.verify_full().unwrap();
        let batches = reader.scan(&ScanRequest::default()).unwrap();
        let mut read_back = Vec::new();
        for b in &batches {
            let c = b.compact().unwrap();
            let fc = c.column(1).unwrap().materialize().unwrap();
            match fc.data() {
                DecodedFlat::Utf8(u) => {
                    for r in 0..u.len() {
                        read_back.push(u.get(r).unwrap().to_owned());
                    }
                }
                DecodedFlat::Utf8Raw(raw) => {
                    let u = raw.clone().validate_utf8().unwrap();
                    for r in 0..u.len() {
                        read_back.push(u.get(r).unwrap().to_owned());
                    }
                }
                _ => panic!("expected Utf8"),
            }
        }
        assert_eq!(read_back, uniform_payloads);
    }

    // 2b. Skewed incompressible batch (tiny rows + 200 KiB giant rows) splits cleanly and reads bit-exact.
    let mut skewed_payloads = Vec::new();
    for i in 0..40usize {
        if i == 10 || i == 25 || i == 35 {
            skewed_payloads.push(make_random_ascii(500 + i as u64, 200 * 1024));
        } else {
            skewed_payloads.push(make_random_ascii(500 + i as u64, 512));
        }
    }
    let skewed_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..skewed_payloads.len() as i64).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            skewed_payloads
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
        skewed_payloads.len(),
    )
    .unwrap();
    let mut skew_opts = WriteOptions::new(WriteProfile::L0Fast);
    skew_opts.payload_cols = vec!["input".to_owned()];
    skew_opts.max_row_group_bytes = 256 * 1024;
    let mut skew_out = Vec::new();
    let mut ws = CetraWriter::new(
        std::io::Cursor::new(&mut skew_out),
        Arc::clone(&schema),
        skew_opts,
        None,
    )
    .unwrap();
    ws.write_batch(&skewed_batch).unwrap();
    let skew_stats = ws.finish().unwrap();
    assert!(skew_stats.num_row_groups >= 2);
    let skew_reader = CetraReader::open(Arc::new(SliceReader::new(skew_out)), None).unwrap();
    skew_reader.verify_full().unwrap();
    let mut skew_read_back = Vec::new();
    for b in &skew_reader.scan(&ScanRequest::default()).unwrap() {
        let c = b.compact().unwrap();
        let fc = c.column(1).unwrap().materialize().unwrap();
        match fc.data() {
            DecodedFlat::Utf8(u) => {
                for r in 0..u.len() {
                    skew_read_back.push(u.get(r).unwrap().to_owned());
                }
            }
            DecodedFlat::Utf8Raw(raw) => {
                let u = raw.clone().validate_utf8().unwrap();
                for r in 0..u.len() {
                    skew_read_back.push(u.get(r).unwrap().to_owned());
                }
            }
            _ => panic!("expected Utf8"),
        }
    }
    assert_eq!(skew_read_back, skewed_payloads);

    // 3. Highly compressible payload (raw 1.6 MiB >> 256 KiB cap, compressed << 256 KiB) stays 1 RG!
    let n_comp = 200usize;
    let comp_payloads: Vec<String> = (0..n_comp)
        .map(|i| {
            format!(
                "row-{i:04}-{}",
                "COMPRESSIBLE_AGENT_TRAJECTORY_".repeat(260)
            )
        })
        .collect();
    let comp_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n_comp as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            comp_payloads.iter().map(String::as_str).collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_comp,
    )
    .unwrap();
    let mut comp_opts = WriteOptions::new(WriteProfile::L0Fast);
    comp_opts.payload_cols = vec!["input".to_owned()];
    comp_opts.max_row_group_bytes = 256 * 1024;
    let mut comp_out = Vec::new();
    let mut wc = CetraWriter::new(
        std::io::Cursor::new(&mut comp_out),
        Arc::clone(&schema),
        comp_opts,
        None,
    )
    .unwrap();
    wc.write_batch(&comp_batch).unwrap();
    let comp_stats = wc.finish().unwrap();
    assert_eq!(
        comp_stats.num_row_groups, 1,
        "highly compressible 1.6 MiB raw payload should stay 1 RG under 256 KiB encoded cap"
    );
}

#[test]
fn m18_m23_rejects_empty_schema_duplicate_sort_cols_and_unifies_l1_payload_codec() {
    // 1. Empty schema rejected eagerly in CetraWriter::new.
    let empty_schema = FormatSchema::try_new_arc(vec![]).unwrap();
    let mut buf = Vec::new();
    assert!(matches!(
        CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            empty_schema,
            WriteOptions::default(),
            None,
        ),
        Err(FormatError::SchemaMismatch { .. })
    ));
    assert!(buf.is_empty());

    // 2. Duplicate sort_cols rejected eagerly in CetraWriter::new.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let dup_opts = WriteOptions {
        sort_cols: vec![0, 0],
        ..WriteOptions::default()
    };
    assert!(matches!(
        CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            dup_opts,
            None,
        ),
        Err(FormatError::SchemaMismatch { .. })
    ));
    assert!(buf.is_empty());

    // 3. m23: L1Compact PayloadRefs codec selection matches between direct (single full RG)
    //    and buffered (multi-batch) paths.
    let n = 16usize;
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
                        Utf8Buffer::try_from_slices(
                            (0..n)
                                .map(|i| format!("short-inline-payload-value-{i:04}-repeat-repeat"))
                                .collect::<Vec<_>>()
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
        n,
    )
    .unwrap();

    let pack_id = [0xAAu8; 16];
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned()];
    opts.pack_id = Some(pack_id);
    opts.row_group_size = n;
    opts.mini_block_size = n;

    let mut direct_bytes = Vec::new();
    let mut pb_direct = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    {
        let mut wd = CetraWriter::new(
            std::io::Cursor::new(&mut direct_bytes),
            Arc::clone(&schema),
            opts.clone(),
            Some(&mut pb_direct),
        )
        .unwrap();
        wd.write_batch(&batch).unwrap();
        wd.finish().unwrap();
    }

    let mut buffered_bytes = Vec::new();
    let mut pb_buf = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
    {
        let mut wb = CetraWriter::new(
            std::io::Cursor::new(&mut buffered_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb_buf),
        )
        .unwrap();
        let b0 = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            batch
                .columns()
                .iter()
                .map(|c| c.slice(0, 8).unwrap())
                .collect(),
            8,
        )
        .unwrap();
        let b1 = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            batch
                .columns()
                .iter()
                .map(|c| c.slice(8, 8).unwrap())
                .collect(),
            8,
        )
        .unwrap();
        wb.write_batch(&b0).unwrap();
        wb.write_batch(&b1).unwrap();
        wb.finish().unwrap();
    }

    let meta_d =
        crate::reader::CetraFileMeta::read_from(&SliceReader::new(direct_bytes), None).unwrap();
    let meta_b =
        crate::reader::CetraFileMeta::read_from(&SliceReader::new(buffered_bytes), None).unwrap();
    let blk_d = meta_d.rg_blocks(1, 0)[0];
    let blk_b = meta_b.rg_blocks(1, 0)[0];
    assert_eq!(blk_d.encoding, Encoding::PayloadRefs);
    assert_eq!(blk_b.encoding, Encoding::PayloadRefs);
    assert_eq!(blk_d.codec, blk_b.codec);

    // 4. M18: Oversized uncompressed Hot Tail (even when LZ4 compressed size is small)
    //    spills primary_bloom, dicts, and secondary blooms cleanly so est_raw_len + POSTSCRIPT_LEN
    //    never exceeds MAX_HOT_TAIL_BYTES.
    let mut primary = Some((0usize, vec![0u8; 64 * 1024], true));
    let mut dicts = vec![(1usize, vec![0u8; 4 * 1024], false)];
    let mut sec_blooms = vec![(2usize, vec![0u8; 4 * 1024], false)];
    decide_hot_tail_placement(
        32 * 1024,                      // tiny LZ4-compressed baseline
        MAX_HOT_TAIL_BYTES - 10 * 1024, // nearly full uncompressed baseline
        0,
        0,
        &mut primary,
        &mut dicts,
        &mut sec_blooms,
    );
    assert!(
        !primary.as_ref().unwrap().2,
        "primary bloom must spill when raw Hot Tail would exceed MAX_HOT_TAIL_BYTES"
    );
    assert!(
        dicts[0].2,
        "4 KiB dict still fits within remaining raw budget"
    );
    assert!(
        sec_blooms[0].2,
        "4 KiB secondary bloom still fits within remaining raw budget"
    );

    let mut no_primary = None;
    let mut dicts_tight = vec![(1usize, vec![0u8; 4 * 1024], false)];
    let mut sec_tight = vec![(2usize, vec![0u8; 4 * 1024], false)];
    decide_hot_tail_placement(
        32 * 1024,
        MAX_HOT_TAIL_BYTES - POSTSCRIPT_LEN - 5 * 1024,
        0,
        0,
        &mut no_primary,
        &mut dicts_tight,
        &mut sec_tight,
    );
    assert!(dicts_tight[0].2);
    assert!(
        !sec_tight[0].2,
        "secondary bloom must spill when raw Hot Tail + POSTSCRIPT_LEN would exceed MAX_HOT_TAIL_BYTES"
    );
}

#[test]
fn pass21_non_payload_compressed_rg_sizing() {
    use crate::bitmap::Bitmap;
    use crate::column::{FixedBinaryBuffer, MapUtf8Buffer, RawUtf8Buffer};

    let make_random_ascii = |seed: u64, len: usize| -> String {
        let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            out.push((b'!' + (s % 94) as u8) as char);
        }
        out
    };

    let write_and_verify = |schema: &Arc<FormatSchema>,
                            batches: &[DecodedBatch],
                            opts: WriteOptions|
     -> (WriteStats, Vec<DecodedBatch>) {
        let mut out = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut out),
            Arc::clone(schema),
            opts,
            None,
        )
        .unwrap();
        for b in batches {
            w.write_batch(b).unwrap();
        }
        let stats = w.finish().unwrap();
        let reader = CetraReader::open(Arc::new(SliceReader::new(out)), None).unwrap();
        reader.verify_full().unwrap();
        let scanned = reader.scan(&ScanRequest::default()).unwrap();
        (stats, scanned)
    };

    let collect_all_scalars = |batches: &[DecodedBatch], col_idx: usize| -> Vec<ScalarValue> {
        let mut out = Vec::new();
        for b in batches {
            let c = b.compact().unwrap();
            let col = c.column(col_idx).unwrap();
            for r in 0..c.num_rows() {
                out.push(col.get_scalar(r).unwrap());
            }
        }
        out
    };

    // 1. Compressible non-payload single batch (1.6 MiB raw repetitive Utf8 + 95%-NULL I64)
    //    under max_row_group_bytes = 256 KiB stays 1 RG (L0Fast & L1Compact) and round-trips bit-exact.
    let comp_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("text", PhysicalType::Utf8, false),
        FormatField::new("sparse_num", PhysicalType::Int64, true),
    ])
    .unwrap();
    let n_comp = 200usize;
    let comp_texts: Vec<String> = (0..n_comp)
        .map(|i| {
            format!(
                "row-{i:04}-{}",
                "COMPRESSIBLE_NON_PAYLOAD_PATTERN_".repeat(245)
            )
        })
        .collect();
    let mut sparse_vals = vec![0i64; n_comp];
    let mut sparse_bm = Bitmap::new_zeroed(n_comp);
    for i in (0..n_comp).step_by(20) {
        sparse_vals[i] = (i as i64) * 17 + 3;
        let _ = sparse_bm.set(i, true);
    }
    let comp_batch = DecodedBatch::try_new_all(
        Arc::clone(&comp_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(comp_texts.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(sparse_vals), Some(sparse_bm))
                    .unwrap(),
            ),
        ],
        n_comp,
    )
    .unwrap();
    assert!(
        estimate_column_bytes(comp_batch.column(0).unwrap()) > 1_500_000,
        "expected > 1.5 MiB raw repetitive Utf8"
    );

    let expected_comp_texts = collect_all_scalars(std::slice::from_ref(&comp_batch), 0);
    let expected_comp_nums = collect_all_scalars(std::slice::from_ref(&comp_batch), 1);

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = WriteOptions::new(profile);
        opts.max_row_group_bytes = 256 * 1024;
        let (stats, scanned) =
            write_and_verify(&comp_schema, std::slice::from_ref(&comp_batch), opts);
        assert_eq!(
            stats.num_row_groups, 1,
            "compressible 1.6 MiB non-payload single batch must stay 1 RG ({profile:?})"
        );
        assert_eq!(collect_all_scalars(&scanned, 0), expected_comp_texts);
        assert_eq!(collect_all_scalars(&scanned, 1), expected_comp_nums);
    }

    // 2. Compressible non-payload streamed small batches (20 x 80 KiB) stays 1 RG.
    let small_batches: Vec<DecodedBatch> = (0..20)
        .map(|chunk| comp_batch.slice(chunk * 10, 10).unwrap())
        .collect();
    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = WriteOptions::new(profile);
        opts.max_row_group_bytes = 256 * 1024;
        let (stats, scanned) = write_and_verify(&comp_schema, &small_batches, opts);
        assert_eq!(
            stats.num_row_groups, 1,
            "compressible 1.6 MiB streamed as 20 x 80 KiB must stay 1 RG ({profile:?})"
        );
        assert_eq!(collect_all_scalars(&scanned, 0), expected_comp_texts);
        assert_eq!(collect_all_scalars(&scanned, 1), expected_comp_nums);
    }

    // 3. Sparse 95%-NULL wide micro-batches (B3 + M2): 50 nullable I64 columns at 95% NULL
    //    streamed in 250 x 100-row micro-batches (< 1024 B/col/batch, ~10 MiB raw) stays 1 RG!
    let wide_cols = 50usize;
    let wide_schema = FormatSchema::try_new_arc(
        (0..wide_cols)
            .map(|c| FormatField::new(format!("c_{c:02}"), PhysicalType::Int64, true))
            .collect(),
    )
    .unwrap();
    let num_micro_batches = 250usize;
    let rows_per_micro = 100usize;
    let mut micro_batches = Vec::with_capacity(num_micro_batches);
    for b_idx in 0..num_micro_batches {
        let mut cols = Vec::with_capacity(wide_cols);
        for c_idx in 0..wide_cols {
            let mut vals = vec![0i64; rows_per_micro];
            let mut bm = Bitmap::new_zeroed(rows_per_micro);
            for (r, slot) in vals.iter_mut().enumerate() {
                let global_r = b_idx * rows_per_micro + r;
                if (global_r + c_idx).is_multiple_of(20) {
                    *slot = (global_r as i64) * 100 + (c_idx as i64);
                    let _ = bm.set(r, true);
                }
            }
            cols.push(DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vals), Some(bm)).unwrap(),
            ));
        }
        micro_batches.push(
            DecodedBatch::try_new_all(Arc::clone(&wide_schema), cols, rows_per_micro).unwrap(),
        );
    }
    assert!(
        estimate_column_bytes(micro_batches[0].column(0).unwrap()) < 1024,
        "each micro-batch column must be < 1024 B to exercise M2 bypass lowering"
    );
    let mut wide_opts = WriteOptions::new(WriteProfile::L0Fast);
    wide_opts.max_row_group_bytes = 2 * 1024 * 1024;
    let (wide_stats, wide_scanned) = write_and_verify(&wide_schema, &micro_batches, wide_opts);
    assert_eq!(
        wide_stats.num_row_groups, 1,
        "250 x 100-row 95%-NULL wide micro-batches (~10 MiB raw) must stay 1 RG"
    );
    assert_eq!(
        wide_scanned
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        num_micro_batches * rows_per_micro
    );
    assert_eq!(
        collect_all_scalars(&wide_scanned, 0),
        collect_all_scalars(&micro_batches, 0)
    );
    assert_eq!(
        collect_all_scalars(&wide_scanned, wide_cols - 1),
        collect_all_scalars(&micro_batches, wide_cols - 1)
    );

    // 4. Incompressible non-payload uniform (1 MiB pseudo-random Utf8 + I64 under 256 KiB cap)
    //    splits into >= 3 RGs and round-trips bit-exact.
    let incomp_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("blob", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let n_incomp = 32usize;
    let incomp_strings: Vec<String> = (0..n_incomp)
        .map(|i| make_random_ascii(1000 + i as u64, 32 * 1024))
        .collect();
    let incomp_ids: Vec<i64> = (0..n_incomp)
        .map(|i| ((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)) as i64)
        .collect();
    let incomp_batch = DecodedBatch::try_new_all(
        Arc::clone(&incomp_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(incomp_ids), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(incomp_strings.iter().map(String::as_str))
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_incomp,
    )
    .unwrap();
    let exp_incomp_blobs = collect_all_scalars(std::slice::from_ref(&incomp_batch), 1);
    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = WriteOptions::new(profile);
        opts.max_row_group_bytes = 256 * 1024;
        let (stats, scanned) =
            write_and_verify(&incomp_schema, std::slice::from_ref(&incomp_batch), opts);
        assert!(
            stats.num_row_groups >= 3,
            "1 MiB incompressible non-payload must split into >= 3 RGs ({profile:?}), got {}",
            stats.num_row_groups
        );
        assert_eq!(collect_all_scalars(&scanned, 1), exp_incomp_blobs);
    }

    // 5. Skewed incompressible non-payload: 400 tiny 16 B strings + 4 x 200 KiB giant random strings
    //    under 256 KiB cap splits into >= 3 RGs and round-trips bit-exact.
    let mut skewed_strs = Vec::with_capacity(404);
    for i in 0..404usize {
        if i == 80 || i == 180 || i == 280 || i == 380 {
            skewed_strs.push(make_random_ascii(5000 + i as u64, 200 * 1024));
        } else {
            skewed_strs.push(format!("tiny_{i:011}"));
        }
    }
    let skewed_batch = DecodedBatch::try_new_all(
        Arc::clone(&incomp_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..skewed_strs.len() as i64).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(skewed_strs.iter().map(String::as_str))
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        skewed_strs.len(),
    )
    .unwrap();
    let exp_skewed_blobs = collect_all_scalars(std::slice::from_ref(&skewed_batch), 1);
    let mut skew_opts = WriteOptions::new(WriteProfile::L0Fast);
    skew_opts.max_row_group_bytes = 256 * 1024;
    let (skew_stats, skew_scanned) = write_and_verify(
        &incomp_schema,
        std::slice::from_ref(&skewed_batch),
        skew_opts,
    );
    assert!(
        skew_stats.num_row_groups >= 3,
        "skewed 4 x 200 KiB incompressible non-payload must split into >= 3 RGs, got {}",
        skew_stats.num_row_groups
    );
    assert_eq!(collect_all_scalars(&skew_scanned, 1), exp_skewed_blobs);

    // 6. M1: Incompressible Links (random trace_ids/span_ids, empty attributes) & Events (random times)
    //    as canonical List<Struct<...>> split into >= 3 RGs under 256 KiB cap; compressible List<I64> + MapUtf8 stays 1 RG.
    let links_fields = vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ];
    let links_struct_dt = PhysicalType::Struct(links_fields.clone());
    let links_schema = FormatSchema::try_new_arc(vec![FormatField::new(
        "links",
        PhysicalType::List(Box::new(links_struct_dt.clone())),
        false,
    )])
    .unwrap();
    let link_rows = 4_200usize;
    let links_per_row = 10usize;
    let total_links = link_rows * links_per_row;
    let mut l_offs = Vec::with_capacity(link_rows + 1);
    l_offs.push(0u32);
    for r in 1..=link_rows {
        l_offs.push((r * links_per_row) as u32);
    }
    let mut rng = 0x1357_9bdf_2468_ace0u64;
    let mut l_tids = Vec::with_capacity(total_links);
    let mut l_sids = Vec::with_capacity(total_links);
    for _ in 0..total_links {
        let mut tid = [0u8; 16];
        for w in tid.as_chunks_mut::<8>().0 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            *w = rng.to_le_bytes();
        }
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        l_tids.push(tid);
        l_sids.push(rng.to_le_bytes());
    }
    let l_attrs = RawUtf8Buffer::try_from_slices(std::iter::repeat_n("", total_links)).unwrap();
    let links_struct = DecodedFlatColumn::try_new(
        DecodedFlat::Struct(Box::new(DecodedStruct {
            fields: links_fields,
            columns: vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(16, (l_tids).into_flattened()).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(8, l_sids.into_flattened()).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(l_attrs), None).unwrap(),
                ),
            ],
            row_count: total_links,
        })),
        None,
    )
    .unwrap();
    let links_batch = DecodedBatch::try_new_all(
        Arc::clone(&links_schema),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: links_struct_dt,
                    offsets: l_offs,
                    values: Box::new(DecodedColumn::Flat(links_struct)),
                })),
                None,
            )
            .unwrap(),
        )],
        link_rows,
    )
    .unwrap();
    let mut links_opts = WriteOptions::new(WriteProfile::L0Fast);
    links_opts.max_row_group_bytes = 256 * 1024;
    let (links_stats, links_scanned) = write_and_verify(
        &links_schema,
        std::slice::from_ref(&links_batch),
        links_opts,
    );
    assert!(
        links_stats.num_row_groups >= 3,
        "incompressible ~1 MiB Links (random trace/span IDs, empty attrs) must split into >= 3 RGs, got {}",
        links_stats.num_row_groups
    );
    assert_eq!(
        links_scanned
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        link_rows
    );
    assert_eq!(
        collect_all_scalars(&links_scanned, 0),
        collect_all_scalars(std::slice::from_ref(&links_batch), 0)
    );

    let events_fields = vec![
        FormatField::new("time", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ];
    let events_struct_dt = PhysicalType::Struct(events_fields.clone());
    let events_schema = FormatSchema::try_new_arc(vec![FormatField::new(
        "events",
        PhysicalType::List(Box::new(events_struct_dt.clone())),
        false,
    )])
    .unwrap();
    let ev_rows = 4_000usize;
    let ev_per_row = 32usize;
    let total_events = ev_rows * ev_per_row; // 128,000 * 8 B = 1 MiB random times
    let mut e_offs = Vec::with_capacity(ev_rows + 1);
    e_offs.push(0u32);
    for r in 1..=ev_rows {
        e_offs.push((r * ev_per_row) as u32);
    }
    let mut e_times = Vec::with_capacity(total_events);
    for _ in 0..total_events {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        e_times.push(rng as i64);
    }
    let e_names = RawUtf8Buffer::try_from_slices(std::iter::repeat_n("ev", total_events)).unwrap();
    let e_attrs = RawUtf8Buffer::try_from_slices(std::iter::repeat_n("", total_events)).unwrap();
    let events_struct = DecodedFlatColumn::try_new(
        DecodedFlat::Struct(Box::new(DecodedStruct {
            fields: events_fields,
            columns: vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: e_times,
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(e_names), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(e_attrs), None).unwrap(),
                ),
            ],
            row_count: total_events,
        })),
        None,
    )
    .unwrap();
    let events_batch = DecodedBatch::try_new_all(
        Arc::clone(&events_schema),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: events_struct_dt,
                    offsets: e_offs,
                    values: Box::new(DecodedColumn::Flat(events_struct)),
                })),
                None,
            )
            .unwrap(),
        )],
        ev_rows,
    )
    .unwrap();
    let mut events_opts = WriteOptions::new(WriteProfile::L0Fast);
    events_opts.max_row_group_bytes = 256 * 1024;
    let (events_stats, events_scanned) = write_and_verify(
        &events_schema,
        std::slice::from_ref(&events_batch),
        events_opts,
    );
    assert!(
        events_stats.num_row_groups >= 3,
        "incompressible ~1 MiB Events (random times, repetitive names/attrs) must split into >= 3 RGs, got {}",
        events_stats.num_row_groups
    );
    assert_eq!(
        events_scanned
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        ev_rows
    );

    let nested_comp_schema = FormatSchema::try_new_arc(vec![
        FormatField::new(
            "nums",
            PhysicalType::List(Box::new(PhysicalType::Int64)),
            false,
        ),
        FormatField::new("attrs", PhysicalType::map_utf8(), false),
    ])
    .unwrap();
    let nc_rows = 2_000usize;
    let list_per_row = 64usize;
    let mut list_offs = Vec::with_capacity(nc_rows + 1);
    list_offs.push(0u32);
    for r in 1..=nc_rows {
        list_offs.push((r * list_per_row) as u32);
    }
    let list_vals = vec![42i64; nc_rows * list_per_row]; // ~1 MiB repetitive I64
    let mut map_offs = Vec::with_capacity(nc_rows + 1);
    map_offs.push(0u32);
    let mut m_keys = Vec::with_capacity(nc_rows * 2);
    let mut m_vals = Vec::with_capacity(nc_rows * 2);
    let rep_val = "REPEATED_MAP_VALUE_".repeat(16);
    for r in 0..nc_rows {
        m_keys.push("env");
        m_vals.push(rep_val.as_str());
        m_keys.push("region");
        m_vals.push(if r % 2 == 0 { "us-east-1" } else { "eu-west-1" });
        map_offs.push(m_keys.len() as u32);
    }
    let nested_batch = DecodedBatch::try_new_all(
        Arc::clone(&nested_comp_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Int64,
                        offsets: list_offs,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Int64(list_vals), None)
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
                            map_offs,
                            RawUtf8Buffer::try_from_slices(m_keys).unwrap(),
                            RawUtf8Buffer::try_from_slices(m_vals).unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
        ],
        nc_rows,
    )
    .unwrap();
    let mut nested_opts = WriteOptions::new(WriteProfile::L0Fast);
    nested_opts.max_row_group_bytes = 256 * 1024;
    let (nested_stats, nested_scanned) = write_and_verify(
        &nested_comp_schema,
        std::slice::from_ref(&nested_batch),
        nested_opts,
    );
    assert_eq!(
        nested_stats.num_row_groups, 1,
        "compressible ~1.6 MiB List<I64> + MapUtf8 must stay 1 RG"
    );
    assert_eq!(
        collect_all_scalars(&nested_scanned, 0),
        collect_all_scalars(std::slice::from_ref(&nested_batch), 0)
    );
    assert_eq!(
        collect_all_scalars(&nested_scanned, 1),
        collect_all_scalars(std::slice::from_ref(&nested_batch), 1)
    );

    // 7. B1: Per-mini-block MAX_COL_MB_RAW_BYTES guard: single batch of 8,192 x 10 KiB
    //    repetitive Utf8 (80 MiB raw > 64 MiB MAX_BLOCK_RAW_BYTES, < 4 MiB stored) written
    //    with BOTH L0Fast and L1Compact (max_row_group_bytes = 64 MiB) must auto-split into
    //    >= 2 RGs and succeed through verify_full() + scan().
    let mb_guard_schema = FormatSchema::try_new_arc(vec![FormatField::new(
        "big_text",
        PhysicalType::Utf8,
        false,
    )])
    .unwrap();
    let mb_rows = 8_192usize;
    let pattern_10k = "B1_REPETITIVE_10KIB_BLOCK_GUARD_".repeat(320); // 10,240 B
    assert_eq!(pattern_10k.len(), 10 * 1024);
    let mb_batch = DecodedBatch::try_new_all(
        Arc::clone(&mb_guard_schema),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(std::iter::repeat_n(pattern_10k.as_str(), mb_rows))
                        .unwrap(),
                ),
                None,
            )
            .unwrap(),
        )],
        mb_rows,
    )
    .unwrap();
    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = WriteOptions::new(profile);
        opts.row_group_size = 131_072;
        opts.mini_block_size = 8_192;
        opts.max_row_group_bytes = 64 * 1024 * 1024;
        let (stats, scanned) =
            write_and_verify(&mb_guard_schema, std::slice::from_ref(&mb_batch), opts);
        assert!(
            stats.num_row_groups >= 2,
            "8,192 x 10 KiB (80 MiB raw) single MB must auto-split into >= 2 RGs ({profile:?}), got {}",
            stats.num_row_groups
        );
        assert_eq!(
            scanned.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            mb_rows
        );
        assert_eq!(
            scanned[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Utf8(pattern_10k.clone())
        );
        let last_b = scanned.last().unwrap();
        assert_eq!(
            last_b
                .column(0)
                .unwrap()
                .get_scalar(last_b.num_rows() - 1)
                .unwrap(),
            ScalarValue::Utf8(pattern_10k.clone())
        );
    }

    // 8. B4: MAX_RG_RAW_BUFFER_BYTES (252 MiB) & Dict/Const/Rle (and List<Dict>/<Const>/<Rle>)
    //    materialized cap prevents OOM / MAX_BATCH_DECODED_BYTES overflow.
    let dict_vals = DecodedFlatColumn::try_new(
        DecodedFlat::Utf8(Utf8Buffer::try_from_slices([pattern_10k.as_str()]).unwrap()),
        None,
    )
    .unwrap();
    let dict_col_8k = DecodedColumn::Dict(
        DecodedDictColumn::try_new(Arc::new(dict_vals.clone()), vec![0u32; mb_rows], None).unwrap(),
    );
    assert_eq!(
        estimate_column_slice_materialized_bytes(&dict_col_8k, 0, mb_rows),
        estimate_column_bytes(&dict_col_8k),
        "Dict full-slice materialized estimate must match estimate_column_bytes"
    );
    assert!(
        estimate_column_slice_materialized_bytes(&dict_col_8k, 0, mb_rows) > MAX_COL_MB_RAW_BYTES
    );

    let const_col_8k =
        DecodedColumn::try_new_const(ScalarValue::Utf8(pattern_10k.clone()), mb_rows).unwrap();
    assert_eq!(
        estimate_column_slice_materialized_bytes(&const_col_8k, 0, mb_rows),
        estimate_column_bytes(&const_col_8k)
    );

    let rle_col_4k = DecodedColumn::Rle(
        DecodedRleColumn::try_new(Arc::new(dict_vals.clone()), vec![4_096u32]).unwrap(),
    );
    assert_eq!(
        estimate_column_slice_materialized_bytes(&rle_col_4k, 0, 4_096),
        estimate_column_bytes(&rle_col_4k)
    );
    assert!(
        estimate_column_slice_materialized_bytes(&rle_col_4k, 1_000, 1_000) >= 1_000 * 10 * 1024
    );

    // Cold-review List<Dict> / List<Const> / List<Rle> materialized recursion check:
    let list_offsets: Vec<u32> = (0..=4_096u32).collect();
    let list_of_dict = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Utf8,
                offsets: list_offsets,
                values: Box::new(DecodedColumn::Dict(
                    DecodedDictColumn::try_new(Arc::new(dict_vals), vec![0u32; 4_096], None)
                        .unwrap(),
                )),
            })),
            None,
        )
        .unwrap(),
    );
    assert!(
        estimate_column_slice_materialized_bytes(&list_of_dict, 0, 4_096) >= 4_096 * 10 * 1024,
        "List<Dict> materialized slice estimate must recurse into Dict materialized size"
    );

    // 8a. Single Dict column exceeding MAX_COL_MB_RAW_BYTES (80 MiB materialized) splits cleanly!
    let dict_batch =
        DecodedBatch::try_new_all(Arc::clone(&mb_guard_schema), vec![dict_col_8k], mb_rows)
            .unwrap();
    let mut dict_opts = WriteOptions::new(WriteProfile::L0Fast);
    dict_opts.max_row_group_bytes = 64 * 1024 * 1024;
    let (dict_stats, dict_scanned) = write_and_verify(
        &mb_guard_schema,
        std::slice::from_ref(&dict_batch),
        dict_opts,
    );
    assert!(
        dict_stats.num_row_groups >= 2,
        "Dict column with 80 MiB materialized raw must split via MAX_COL_MB_RAW_BYTES, got {}",
        dict_stats.num_row_groups
    );
    assert_eq!(
        dict_scanned
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        mb_rows
    );

    // 8b. 7 Rle columns x 40 MiB each (<= 48 MiB per-MB cap, 280 MiB total > 252 MiB MAX_RG_RAW_BUFFER_BYTES)
    //     splits cleanly without hitting MAX_BATCH_DECODED_BYTES!
    let b4_cols = 7usize;
    let b4_rows = 4_096usize;
    let b4_schema = FormatSchema::try_new_arc(
        (0..b4_cols)
            .map(|c| FormatField::new(format!("rle_{c}"), PhysicalType::Utf8, false))
            .collect(),
    )
    .unwrap();
    let b4_batch =
        DecodedBatch::try_new_all(Arc::clone(&b4_schema), vec![rle_col_4k; b4_cols], b4_rows)
            .unwrap();
    let mut b4_opts = WriteOptions::new(WriteProfile::L0Fast);
    b4_opts.max_row_group_bytes = 64 * 1024 * 1024;
    let (b4_stats, b4_scanned) =
        write_and_verify(&b4_schema, std::slice::from_ref(&b4_batch), b4_opts);
    assert!(
        b4_stats.num_row_groups >= 2,
        "7 x 40 MiB Rle cols (280 MiB > 252 MiB MAX_RG_RAW_BUFFER_BYTES) must split into >= 2 RGs, got {}",
        b4_stats.num_row_groups
    );
    assert_eq!(
        b4_scanned.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        b4_rows
    );
    assert_eq!(
        b4_scanned[0].column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Utf8(pattern_10k)
    );
}

#[test]
fn streaming_pack_builder_is_bit_exact_with_in_memory_and_owned_writer() {
    use crate::payload::pack::{ChunkPackReader, PackWriteOptions};

    let pack_id = [0x7Au8; 16];
    let opts = PackWriteOptions {
        target_frame_raw_bytes: 16 * 1024,
        enable_trigram_skip: true,
        emit_hash_table: true,
        ..PackWriteOptions::default()
    };

    // 1. Bit-exact parity between ChunkPackBuilder::new + finish and new_streaming + finish_into_inner.
    let mut mem_pb = ChunkPackBuilder::new(pack_id, opts);
    let mut stream_pb =
        ChunkPackBuilder::new_streaming(pack_id, opts, std::io::Cursor::new(Vec::new())).unwrap();
    mem_pb.enable_boundary_tracking();
    stream_pb.enable_boundary_tracking();
    assert_eq!(mem_pb.chunk_count(), 0);
    assert_eq!(stream_pb.chunk_count(), 0);

    for i in 0..40usize {
        let payload = format!("streaming-parity-chunk-{i:04}-{}", "abcd1234".repeat(160));
        let c1 = mem_pb.intern_chunk(payload.as_bytes()).unwrap();
        let c2 = stream_pb.intern_chunk(payload.as_bytes()).unwrap();
        assert_eq!(c1, c2);
        // Repeat every 5th chunk to exercise dedup hits.
        if i % 5 == 0 {
            let d1 = mem_pb.intern_chunk(payload.as_bytes()).unwrap();
            let d2 = stream_pb.intern_chunk(payload.as_bytes()).unwrap();
            assert_eq!(d1, d2);
            assert_eq!(d1, c1);
        }
        assert_eq!(mem_pb.chunk_count(), (i + 1) as u32);
        assert_eq!(stream_pb.chunk_count(), (i + 1) as u32);
    }
    // Exercise boundary chunk marking + bypass + blob.
    mem_pb.mark_boundary_chunks(&[0, 1]);
    stream_pb.mark_boundary_chunks(&[0, 1]);
    let b1 = mem_pb.append_raw_bypass(&[0x5Au8; 4096]).unwrap();
    let b2 = stream_pb.append_raw_bypass(&[0x5Au8; 4096]).unwrap();
    assert_eq!(b1, b2);
    let bl1 = mem_pb.append_blob(&[0x3Cu8; 40_000]).unwrap();
    let bl2 = stream_pb.append_blob(&[0x3Cu8; 40_000]).unwrap();
    assert_eq!(bl1, bl2);
    assert_eq!(mem_pb.chunk_count(), stream_pb.chunk_count());

    let mut mem_bytes = Vec::new();
    let mem_stats = mem_pb.finish(&mut mem_bytes).unwrap();
    let (stream_cursor, stream_stats) = stream_pb.finish_into_inner().unwrap();
    let stream_bytes = stream_cursor.into_inner();
    assert_eq!(stream_stats, mem_stats);
    assert_eq!(stream_bytes, mem_bytes);

    // Non-zero start_offset streaming pack writes cleanly at offset 37.
    let mut prefixed = std::io::Cursor::new(vec![0xEEu8; 37]);
    prefixed.set_position(37);
    let mut off_pb = ChunkPackBuilder::new_streaming(pack_id, opts, prefixed).unwrap();
    off_pb
        .intern_chunk(b"hello-prefixed-streaming-pack")
        .unwrap();
    let (off_cursor, off_stats) = off_pb.finish_into_inner().unwrap();
    let off_buf = off_cursor.into_inner();
    assert_eq!(&off_buf[..37], &[0xEEu8; 37]);
    assert_eq!(off_buf.len() as u64, 37 + off_stats.total_bytes);
    let pr = ChunkPackReader::open(Arc::new(SliceReader::new(off_buf[37..].to_vec()))).unwrap();
    pr.verify_full(pack_id).unwrap();

    // 2. CetraWriter::new_with_owned_pack auto-derives pack_id when options.pack_id is None.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let payload_a = "OWNED_PACK_PAYLOAD_A_".repeat(250);
    let payload_b = "OWNED_PACK_PAYLOAD_B_".repeat(250);
    let big_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: vec![10, 20],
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
                        Utf8Buffer::try_from_slices([payload_a.as_str(), payload_b.as_str()])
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

    let owned_pack_id = [0x99u8; 16];
    let w_opts = test_spans_write_options(WriteProfile::L1Compact);
    assert!(w_opts.pack_id.is_none());
    let pb = ChunkPackBuilder::new_streaming(owned_pack_id, opts, std::io::Cursor::new(Vec::new()))
        .unwrap();
    let mut writer: CetraWriter<'static, std::io::Cursor<Vec<u8>>, std::io::Cursor<Vec<u8>>> =
        CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            w_opts.clone(),
            Some(pb),
        )
        .unwrap();
    writer.write_batch(&big_batch).unwrap();
    let (statam_c, w_stats, owned_pb) = writer.finish_into_inner().unwrap();
    assert_eq!(w_stats.pack_ids, vec![owned_pack_id]);
    let (pack_c, p_stats) = owned_pb.unwrap();
    assert!(p_stats.chunk_count > 0);
    assert_eq!(p_stats.pack_id, owned_pack_id);
    assert!(p_stats.toc_stored_bytes > 0);

    let pr =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pack_c.into_inner()))).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(owned_pack_id, Arc::clone(&pr));
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(statam_c.into_inner())),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    reader
        .verify_full_with_pack(Some((owned_pack_id, &pr)), 2, Some(&schema))
        .unwrap();

    // 3. 0-chunk pack case (all payloads inline) -> owned_pb.chunk_count() == 0, pack_ids empty.
    let inline_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: vec![10, 20],
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["short1", "short2"]).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        2,
    )
    .unwrap();
    let zero_pb =
        ChunkPackBuilder::new_streaming([0xAAu8; 16], opts, std::io::Cursor::new(Vec::new()))
            .unwrap();
    let mut zero_writer = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        w_opts,
        Some(zero_pb),
    )
    .unwrap();
    zero_writer.write_batch(&inline_batch).unwrap();
    let (zero_statam_c, zero_stats, zero_owned_pb) = zero_writer.finish_into_inner().unwrap();
    assert!(zero_stats.pack_ids.is_empty());
    assert!(zero_owned_pb.is_none());
    let zero_reader =
        CetraReader::open(Arc::new(SliceReader::new(zero_statam_c.into_inner())), None).unwrap();
    zero_reader
        .verify_full_with_pack(None, 2, Some(&schema))
        .unwrap();
}

#[test]
fn pass26_generic_schema_wide_row_promotion_schema_order_and_shredded_map_preserved() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("comment", PhysicalType::Utf8, false), // col 0: high-card > 128 B, >= 256 KiB -> promoted WideRow!
        FormatField::new("amount", PhysicalType::Int64, false), // col 1: Core (schema order)
        FormatField::new("attrs", PhysicalType::map_utf8(), false), // col 2: ShreddedMap (must be preserved!)
        FormatField::new("status", PhysicalType::Utf8, false), // col 3: low-card Dict -> Core (schema order)
        FormatField::new("ship_date", PhysicalType::Date32, false), // col 4: Core (schema order)
        FormatField::new("medium_url", PhysicalType::Utf8, false), // col 5: non-dict ~60 B (<= 128 B) -> stays Core!
    ])
    .unwrap();

    let rows_per_rg = 2_048usize;
    let n_rgs = 2usize;
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = rows_per_rg;

    let mut out = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut out),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();

    for rg in 0..n_rgs {
        let base = rg * rows_per_rg;
        let comments: Vec<String> = (0..rows_per_rg)
            .map(|i| {
                format!(
                    "generic_long_comment_row_{:06}_descriptive_text_padding_for_wide_row_promotion_threshold_over_128_bytes_per_row_and_256kib_per_row_group_payload_segment_xyz",
                    base + i
                )
            })
            .collect();
        let amounts: Vec<i64> = (0..rows_per_rg).map(|i| (base + i) as i64 * 10).collect();
        let statuses: Vec<&str> = (0..rows_per_rg)
            .map(|i| ["OPEN", "CLOSED", "PENDING"][i % 3])
            .collect();
        let dates: Vec<i32> = (0..rows_per_rg).map(|i| 19_000 + (i % 30) as i32).collect();
        let medium_urls: Vec<String> = (0..rows_per_rg)
            .map(|i| format!("https://example.org/items/cat_{:02}/id_{:06}_slug_segment", i % 19, base + i)) // ~58 B unique -> non-dict, <= 128 B -> stays Core!
            .collect();

        let mut map_offsets = Vec::with_capacity(rows_per_rg + 1);
        let mut map_keys = Vec::with_capacity(rows_per_rg * 2);
        let mut map_vals = Vec::with_capacity(rows_per_rg * 2);
        map_offsets.push(0u32);
        for i in 0..rows_per_rg {
            map_keys.push("region");
            map_vals.push(if i % 2 == 0 { "us-east" } else { "eu-west" });
            map_keys.push("tier");
            map_vals.push("gold");
            map_offsets.push(map_keys.len() as u32);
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
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(comments.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(amounts), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_data)), None)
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
                    DecodedFlatColumn::try_new(DecodedFlat::Date32(dates), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(medium_urls.iter().map(String::as_str))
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

    let reader = CetraReader::open(Arc::new(SliceReader::new(out)), None).unwrap();
    reader.verify_full().unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 2);

    // 1. `comment` (col 0, >128 B & >=256 KiB) promoted to WideRow; `medium_url` (col 5, ~58 B) stays Core.
    assert_eq!(
        reader.meta().col_dir[0].locality_group,
        LocalityGroup::WideRow
    );
    assert_eq!(reader.meta().col_dir[5].locality_group, LocalityGroup::Core);
    // 2. `attrs` (col 2) ShreddedMap preserved!
    assert!(
        !reader.meta().schema_meta.shredded_maps.is_empty(),
        "Generic schema core_column_plan must preserve ShreddedMap sub-columns"
    );
    // 3. Physical block offset order inside BOTH RG0 and RG1 preserves natural schema order
    //    for Core columns (`amount` < `status` < `ship_date` < `medium_url`), followed by
    //    shredded map sub-columns, followed by WideRow (`comment`).
    let sub_pidx = reader.meta().schema_meta.shredded_maps[0].keys[0].sub_col_idx as usize;
    for rg in 0..n_rgs {
        let off_amount = reader.meta().rg_blocks(1, rg)[0].offset;
        let off_status = reader.meta().rg_blocks(3, rg)[0].offset;
        let off_date = reader.meta().rg_blocks(4, rg)[0].offset;
        let off_medium = reader.meta().rg_blocks(5, rg)[0].offset;
        let off_sub = reader.meta().rg_blocks(sub_pidx, rg)[0].offset;
        let off_comment = reader.meta().rg_blocks(0, rg)[0].offset;
        assert!(
            off_amount < off_status
                && off_status < off_date
                && off_date < off_medium
                && off_medium < off_sub
                && off_sub < off_comment,
            "RG{rg} physical layout mismatch: amount={off_amount}, status={off_status}, date={off_date}, medium={off_medium}, sub={off_sub}, comment={off_comment}"
        );
    }

    // 4. Full scan + map projection verify exact round-trip across both RGs.
    let scanned = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1, 2, 3, 4, 5]),
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        scanned.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        rows_per_rg * n_rgs
    );
}

fn inspect_l0_payload_frame_codecs(file_bytes: &[u8], rg: &RowGroupEntry) -> Vec<Codec> {
    assert!(rg.l0_payload_len > 0, "expected non-empty L0P2 region");
    let start = rg.l0_payload_offset as usize;
    let end = start + rg.l0_payload_len as usize;
    let l0_buf = &file_bytes[start..end];
    assert_eq!(&l0_buf[0..4], b"L0P2");
    let num_frames = u32::from_le_bytes(l0_buf[4..8].try_into().unwrap()) as usize;
    assert!(num_frames > 0, "expected at least one L0P2 frame");
    let mut codecs = Vec::with_capacity(num_frames);
    for i in 0..num_frames {
        let base = 16 + i * 16;
        let rel_off = u64::from_le_bytes(l0_buf[base..base + 8].try_into().unwrap()) as usize;
        let stored_len =
            u32::from_le_bytes(l0_buf[base + 8..base + 12].try_into().unwrap()) as usize;
        let frame_slice =
            &l0_buf[rel_off..rel_off + crate::format::PACK_FRAME_HEADER_LEN + stored_len];
        let (codec, _flags, _raw_bytes) =
            crate::format::read_framed_pack_frame(frame_slice, MAX_FRAME_RAW_BYTES).unwrap();
        codecs.push(codec);
    }
    codecs
}

#[test]
fn l0_fast_local_payload_frames_use_lz4_and_roundtrip_1t_and_parallel() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("status", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // > 4 MiB of compressible payloads across >= 1_024 rows triggers >= 9 512 KiB L0P2 frames
    // (exceeding batch_cap = 8 at write_threads = 2) and parallel RG + frame encoding.
    let n = 2_000usize;
    let tids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let statuses: Vec<&str> = (0..n)
        .map(|i| if i % 4 == 0 { "ERR" } else { "OK" })
        .collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            let marker = if i % 100 == 42 {
                "NeedleLz4CaseCheck"
            } else {
                "regular_row"
            };
            format!(
                "{{\"idx\":{i:04},\"tag\":\"{marker}\",\"body\":\"{}\"}}",
                "compressible_l0_payload_".repeat(100)
            )
        })
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, (tids).into_flattened()).unwrap(),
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

    let run = |threads: usize| -> Vec<u8> {
        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.row_group_size = 2_048;
        opts.mini_block_size = 128;
        opts.write_threads = threads;
        let mut out = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut out),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        out
    };

    let bytes_1t = run(1);
    let bytes_2t = run(2);
    let bytes_4t = run(4);
    assert_eq!(
        bytes_1t, bytes_2t,
        "L0Fast 1T vs 2T output must be bit-exact"
    );
    assert_eq!(
        bytes_1t, bytes_4t,
        "L0Fast 1T vs 4T output must be bit-exact"
    );

    for (label, bytes) in [("1T", &bytes_1t), ("2T", &bytes_2t), ("4T", &bytes_4t)] {
        let reader = CetraReader::open(Arc::new(SliceReader::new(bytes.clone())), None).unwrap();
        reader.verify_full().unwrap();
        assert_eq!(reader.meta().rg_dir.len(), 1);
        let codecs = inspect_l0_payload_frame_codecs(bytes, &reader.meta().rg_dir[0]);
        assert!(
            codecs.len() >= 9,
            "{label}: expected >= 9 512 KiB L0P2 frames to exercise mid-stream batch_cap flushing, got {}",
            codecs.len()
        );
        for (fid, &codec) in codecs.iter().enumerate() {
            assert_eq!(
                codec,
                Codec::Lz4,
                "{label}: L0Fast frame {fid} must use Codec::Lz4, got {codec:?}"
            );
        }

        let scanned = reader.scan(&ScanRequest::default()).unwrap();
        let mut got_inputs = Vec::with_capacity(n);
        for b in &scanned {
            let col = b.column(2).unwrap();
            for r in 0..b.num_rows() {
                got_inputs.push(col.get_scalar(r).unwrap());
            }
        }
        assert_eq!(got_inputs.len(), n);
        for (row, exp) in inputs.iter().enumerate() {
            assert_eq!(got_inputs[row], ScalarValue::Utf8(exp.clone()));
        }

        let ilike_hits = reader
            .scan(&ScanRequest {
                substrings: vec![vec![SubstringQuery {
                    column: "input".to_owned(),
                    needle: b"needlelz4casecheck".to_vec(),
                    case_insensitive: true,
                }]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            ilike_hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            n / 100,
            "{label}: expected {} ILIKE hits",
            n / 100
        );
    }
}

#[test]
fn l1_without_pack_local_payload_frames_retain_default_l1_codec() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // > 2 KiB of compressible payload (> INLINE_PAYLOAD_THRESHOLD per row and >= 1024 B frame).
    let n = 8usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| format!("l1_local_row_{i:02}_{}", "compressible_text_".repeat(40)))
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

    let run = |threads: usize| -> Vec<u8> {
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.payload_cols = vec!["input".to_owned()];
        opts.write_threads = threads;

        let mut out = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut out),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        out
    };

    let bytes_1t = run(1);
    let bytes_2t = run(2);
    assert_eq!(
        bytes_1t, bytes_2t,
        "L1 without pack 1T vs 2T output must be bit-exact"
    );

    for (label, out) in [("1T", &bytes_1t), ("2T", &bytes_2t)] {
        let reader = CetraReader::open(Arc::new(SliceReader::new(out.clone())), None).unwrap();
        reader.verify_full().unwrap();
        assert_eq!(reader.meta().rg_dir.len(), 1, "{label}");
        let codecs = inspect_l0_payload_frame_codecs(out, &reader.meta().rg_dir[0]);
        assert_eq!(codecs.len(), 1, "{label}");
        assert_eq!(codecs[0], default_l1_codec(), "{label}");

        let scanned = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(scanned.len(), 1, "{label}");
        assert_eq!(scanned[0].num_rows(), n, "{label}");
        for (idx, exp) in inputs.iter().enumerate() {
            assert_eq!(
                scanned[0].column(1).unwrap().get_scalar(idx).unwrap(),
                ScalarValue::Utf8(exp.clone()),
                "{label}"
            );
        }
    }
}

#[test]
fn write_framed_pack_frame_with_scratch_matches_standard_lz4_and_incompressible() {
    use crate::format::{
        Codec, Lz4FrameScratch, write_framed_pack_frame_with_min_savings,
        write_framed_pack_frame_with_scratch,
    };

    let empty = Vec::new();
    let small_compressible = vec![b'a'; 512];
    let compressible_64k = b"{\"trace\":\"span_payload_pattern_0123456789\"}".repeat(1500);
    let compressible_80k = b"{\"trace\":\"span_payload_pattern_0123456789\"}".repeat(2000);
    let mut incompressible_64k = Vec::with_capacity(64 * 1024);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..(64 * 1024) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        incompressible_64k.push((state >> 24) as u8);
    }
    // ~95% random + ~5% repeated suffix: compresses slightly (< 12% savings) so min_savings_pct = 12
    // rejects LZ4 while min_savings_pct = 0 accepts it.
    let mut low_savings_4k = incompressible_64k[..3900].to_vec();
    low_savings_4k.resize(4096, b'z');

    let mut scratch = Lz4FrameScratch::default();
    let cases: [(&str, &[u8], Codec, u8); 10] = [
        ("empty_lz4", &empty, Codec::Lz4, 0),
        ("small_lz4", &small_compressible, Codec::Lz4, 0),
        ("small_lz4_12pct", &small_compressible, Codec::Lz4, 12),
        ("compressible_64k_lz4", &compressible_64k, Codec::Lz4, 0),
        (
            "compressible_64k_lz4_12pct",
            &compressible_64k,
            Codec::Lz4,
            12,
        ),
        ("compressible_80k_lz4", &compressible_80k, Codec::Lz4, 0),
        ("incompressible_64k_lz4", &incompressible_64k, Codec::Lz4, 0),
        ("low_savings_4k_lz4_0pct", &low_savings_4k, Codec::Lz4, 0),
        ("low_savings_4k_lz4_12pct", &low_savings_4k, Codec::Lz4, 12),
        ("zstd_fallback", &compressible_64k, Codec::Zstd, 12),
    ];

    for (label, raw, codec, min_savings_pct) in cases {
        let mut expected = Vec::new();
        let exp_info = write_framed_pack_frame_with_min_savings(
            raw,
            codec,
            0,
            1,
            min_savings_pct,
            &mut expected,
        )
        .unwrap();

        let mut actual = Vec::new();
        let act_info = write_framed_pack_frame_with_scratch(
            raw,
            codec,
            0,
            1,
            min_savings_pct,
            &mut scratch,
            &mut actual,
        )
        .unwrap();

        assert_eq!(act_info, exp_info, "{label}: FramedWriteInfo mismatch");
        assert_eq!(actual, expected, "{label}: framed bytes mismatch");
    }
}

#[test]
fn l0_payload_reuses_lz4_compress_table_across_frames() {
    use super::l0_payload::LocalL0PayloadBuilder;
    use crate::format::{
        CHUNK_LOC_LEN, ChunkLoc, Codec, MAX_FRAME_RAW_BYTES, PACK_FRAME_HEADER_LEN,
        read_framed_pack_frame,
    };

    let make_chunk = |tag: u8, len: usize| -> Vec<u8> {
        let pattern = format!("{{\"tag\":{tag:03},\"msg\":\"l0_lz4_table_reuse_payload_\"}}");
        pattern.into_bytes().into_iter().cycle().take(len).collect()
    };

    let mut chunks = Vec::new();
    // Alternate small (< 64 KiB) and large (512 KiB) frames repeatedly so both sequential
    // (write_threads = 1) and parallel (write_threads = 2, batch_cap = 8) workers reuse their
    // small and large CompressTables across multiple frame-size transitions.
    for round in 0..4u8 {
        chunks.push((make_chunk(round * 3 + 1, 4_096), true));
        chunks.push((make_chunk(round * 3 + 2, 512 * 1024), false));
        chunks.push((make_chunk(round * 3 + 3, 8_192), true));
    }

    for write_threads in [1usize, 2] {
        let mut builder = LocalL0PayloadBuilder::new_with_threads(Codec::Lz4, 1, write_threads);
        let mut expected_cids = Vec::with_capacity(chunks.len());
        for (chunk, force_flush) in &chunks {
            let cid = builder.add_chunk(chunk).unwrap();
            expected_cids.push(cid);
            if *force_flush {
                builder.flush_frame().unwrap();
            }
        }
        let finalized = builder.finalize().unwrap();
        let mut l0_buf = Vec::new();
        finalized.write_into(&mut l0_buf).unwrap();

        assert_eq!(&l0_buf[0..4], b"L0P2");
        let num_frames = u32::from_le_bytes(l0_buf[4..8].try_into().unwrap()) as usize;
        let num_chunks = u32::from_le_bytes(l0_buf[8..12].try_into().unwrap()) as usize;
        assert_eq!(num_frames, chunks.len());
        assert_eq!(num_chunks, chunks.len());

        let mut decoded_frames = Vec::with_capacity(num_frames);
        for f_idx in 0..num_frames {
            let base = 16 + f_idx * 16;
            let rel_off = u64::from_le_bytes(l0_buf[base..base + 8].try_into().unwrap()) as usize;
            let stored_len =
                u32::from_le_bytes(l0_buf[base + 8..base + 12].try_into().unwrap()) as usize;
            let raw_len =
                u32::from_le_bytes(l0_buf[base + 12..base + 16].try_into().unwrap()) as usize;
            let frame_slice = &l0_buf[rel_off..rel_off + PACK_FRAME_HEADER_LEN + stored_len];
            let (codec, _flags, raw_bytes) =
                read_framed_pack_frame(frame_slice, MAX_FRAME_RAW_BYTES).unwrap();
            assert_eq!(codec, Codec::Lz4);
            assert_eq!(raw_bytes.len(), raw_len);
            decoded_frames.push(raw_bytes);
        }

        let chunk_dir_base = 16 + num_frames * 16;
        for (idx, (expected_chunk, _)) in chunks.iter().enumerate() {
            let cid = expected_cids[idx] as usize;
            let c_off = chunk_dir_base + cid * CHUNK_LOC_LEN;
            let loc = ChunkLoc::decode(&l0_buf[c_off..c_off + CHUNK_LOC_LEN]).unwrap();
            let frame_bytes = &decoded_frames[loc.frame_id as usize];
            let start = loc.offset_in_frame as usize;
            let end = start + loc.raw_len as usize;
            assert_eq!(
                &frame_bytes[start..end],
                expected_chunk.as_slice(),
                "chunk {idx} mismatch for write_threads={write_threads}"
            );
        }
    }
}

#[test]
fn cetra_writer_streams_to_non_seekable_writer() {
    use crate::format::{
        DYNAMIC_FILE_FLAGS, FILE_HEADER_LEN, FLAG_HAS_PACK_REFS, FLAG_HAS_SHREDDED_MAPS,
        FLAG_HAS_TRIGRAM_INDEX, FLAG_HOT_TAIL_LZ4, FLAG_HOT_TAIL_ZSTD, FLAG_L1_COMPACT, FileHeader,
        STATIC_FILE_FLAGS,
    };

    struct WriteOnlySink(Vec<u8>);
    impl Write for WriteOnlySink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("metadata", PhysicalType::map_utf8(), true),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let base4 = |mut v: usize| -> String {
        let mut s = String::with_capacity(8);
        for _ in 0..8 {
            s.push((b'0' + (v & 3) as u8) as char);
            v >>= 2;
        }
        s
    };
    let n = 2048usize;
    let times: Vec<i64> = (0..n as i64)
        .map(|i| 1_700_000_000_000 + i * 1000)
        .collect();
    let names: Vec<String> = (0..n)
        .map(|i| {
            let a = base4(i.wrapping_mul(2654435761) >> 16);
            let b = base4(i.wrapping_mul(1597334677) >> 16);
            let c = base4(i);
            format!("worker.op_{c}_svc_{a}_reg_{b}_xyz")
        })
        .collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let map_offsets: Vec<u32> = (0..=n as u32).collect();
    let map_keys = RawUtf8Buffer::try_from_slices(vec!["env"; n]).unwrap();
    let map_val_strs: Vec<&str> = (0..n)
        .map(|i| if i % 2 == 0 { "prod" } else { "staging" })
        .collect();
    let map_vals = RawUtf8Buffer::try_from_slices(map_val_strs).unwrap();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            if i == 0 {
                "short_inline_payload_needle_xyz".to_owned()
            } else {
                format!("payload_{i:04}_{}", "x".repeat(300))
            }
        })
        .collect();
    let input_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: times,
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
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(map_offsets, map_keys, map_vals, None).unwrap(),
                    )),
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

    // 1. L0Fast to Write-only sink (no Seek).
    {
        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.compress_hot_tail_lz4 = true;
        let mut writer =
            CetraWriter::new(WriteOnlySink(Vec::new()), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        let (sink, stats, _) = writer.finish_into_inner().unwrap();
        assert_eq!(sink.0.len() as u64, stats.total_bytes);

        let hdr = FileHeader::decode(&sink.0[..FILE_HEADER_LEN]).unwrap();
        assert_eq!(hdr.flags, 0);
        assert_eq!(hdr.flags & DYNAMIC_FILE_FLAGS, 0);

        let reader = CetraReader::open(Arc::new(SliceReader::new(sink.0)), None).unwrap();
        reader.verify_full().unwrap();
        let ps = reader.meta().postscript;
        assert_eq!(ps.flags & STATIC_FILE_FLAGS, hdr.flags);
        assert_ne!(ps.flags & FLAG_HOT_TAIL_LZ4, 0);
        let out = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out.iter().map(DecodedBatch::num_rows).sum::<usize>(), n);
    }

    // 2. L1Compact with non-seekable WriteOnlySink for both `.cetra` and `.ctpk`.
    {
        let pack_id = [0x91u8; 16];
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.compress_hot_tail_lz4 = true;
        opts.narrow_trigram_cols = vec!["name".to_owned()];
        opts.payload_cols = vec!["input".to_owned()];
        opts.pack_id = Some(pack_id);
        let pack_builder = ChunkPackBuilder::new_streaming(
            pack_id,
            PackWriteOptions::default(),
            WriteOnlySink(Vec::new()),
        )
        .unwrap();
        let mut writer = CetraWriter::new_with_owned_pack(
            WriteOnlySink(Vec::new()),
            Arc::clone(&schema),
            opts,
            Some(pack_builder),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (cetra_sink, cetra_stats, pack_opt) = writer.finish_into_inner().unwrap();
        assert_eq!(cetra_sink.0.len() as u64, cetra_stats.total_bytes);
        let (pack_sink, pack_stats) = pack_opt.unwrap();
        assert_eq!(pack_sink.0.len() as u64, pack_stats.total_bytes);

        let hdr = FileHeader::decode(&cetra_sink.0[..FILE_HEADER_LEN]).unwrap();
        assert_eq!(hdr.flags, FLAG_L1_COMPACT);
        assert_eq!(hdr.flags & DYNAMIC_FILE_FLAGS, 0);

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_sink.0).unwrap();
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(cetra_sink.0)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        reader.verify_full().unwrap();
        let ps = reader.meta().postscript;
        assert_eq!(ps.flags & STATIC_FILE_FLAGS, hdr.flags);
        assert_ne!(ps.flags & FLAG_HAS_PACK_REFS, 0);
        assert_ne!(ps.flags & FLAG_HAS_SHREDDED_MAPS, 0);
        assert_ne!(ps.flags & FLAG_HAS_TRIGRAM_INDEX, 0);
        #[cfg(not(miri))]
        assert_ne!(ps.flags & FLAG_HOT_TAIL_ZSTD, 0);
        #[cfg(miri)]
        assert_ne!(ps.flags & FLAG_HOT_TAIL_LZ4, 0);
        let out = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(out.iter().map(DecodedBatch::num_rows).sum::<usize>(), n);
    }
}

#[test]
fn layout_hints_interleave_hot_shredded_maps_at_configured_tier() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("cold_col", PhysicalType::Int64, false),
        FormatField::new("t1_col", PhysicalType::Int64, false),
        FormatField::new("t0_col", PhysicalType::Int64, false),
        FormatField::new("t2_col", PhysicalType::Int64, false),
        FormatField::new("hot_map", PhysicalType::map_utf8(), false),
        FormatField::new("other_map", PhysicalType::map_utf8(), false),
    ])
    .unwrap();

    let n = 16usize;
    let make_i64 = |base: i64| {
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Int64((0..n as i64).map(|i| base + i).collect()),
                None,
            )
            .unwrap(),
        )
    };
    let make_map = |k: &str| {
        let mut offs = vec![0u32];
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        for i in 0..n {
            keys.push(k);
            vals.push(if i % 2 == 0 { "a" } else { "b" });
            offs.push((i + 1) as u32);
        }
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(
                    MapUtf8Buffer::try_new(
                        offs,
                        RawUtf8Buffer::try_from_slices(keys).unwrap(),
                        RawUtf8Buffer::try_from_slices(vals).unwrap(),
                        None,
                    )
                    .unwrap(),
                )),
                None,
            )
            .unwrap(),
        )
    };

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            make_i64(100),
            make_i64(200),
            make_i64(300),
            make_i64(400),
            make_map("hot_k"),
            make_map("other_k"),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.layout = LayoutHints {
        core_col_tiers: vec![
            vec!["t0_col".to_owned()],
            vec!["t1_col".to_owned()],
            vec!["t2_col".to_owned()],
        ],
        hot_shredded_map_cols: vec!["hot_map".to_owned()],
        hot_shredded_after_tier: Some(0),
        auto_promote_wide_utf8: false,
        ..LayoutHints::default()
    };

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

    let reader = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
    let meta = reader.meta();
    assert_eq!(meta.schema_meta.shredded_maps.len(), 2);
    let hot_sub = meta.schema_meta.shredded_maps[0].keys[0].sub_col_idx as usize;
    let other_sub = meta.schema_meta.shredded_maps[1].keys[0].sub_col_idx as usize;

    let off = |pidx: usize| meta.rg_blocks(pidx, 0)[0].offset;
    // Tier 0 (`t0_col`, col 2) -> `hot_map` shredded subcol -> Tier 1 (`t1_col`, col 1) ->
    // Tier 2 (`t2_col`, col 3) -> `other_map` shredded subcol -> remaining Core (`cold_col`, col 0).
    assert!(off(2) < off(hot_sub));
    assert!(off(hot_sub) < off(1));
    assert!(off(1) < off(3));
    assert!(off(3) < off(other_sub));
    assert!(off(other_sub) < off(0));

    // When `hot_shredded_after_tier` is out of bounds (`Some(99)`), `HotShredded` is emitted
    // immediately before `OtherShredded` (never dropped).
    let mut oob_layout = LayoutHints {
        core_col_tiers: vec![vec!["t0_col".to_owned()], vec!["t1_col".to_owned()]],
        hot_shredded_map_cols: vec!["hot_map".to_owned()],
        hot_shredded_after_tier: Some(99),
        auto_promote_wide_utf8: false,
        ..LayoutHints::default()
    };
    let mut oob_opts = WriteOptions::new(WriteProfile::L1Compact);
    oob_opts.layout = oob_layout.clone();
    let mut oob_buf = Vec::new();
    let mut w2 = CetraWriter::new(
        std::io::Cursor::new(&mut oob_buf),
        Arc::clone(&schema),
        oob_opts,
        None,
    )
    .unwrap();
    w2.write_batch(&batch).unwrap();
    w2.finish().unwrap();
    let r2 = CetraReader::open(Arc::new(SliceReader::new(oob_buf)), None).unwrap();
    let m2 = r2.meta();
    let hot_sub2 = m2.schema_meta.shredded_maps[0].keys[0].sub_col_idx as usize;
    let other_sub2 = m2.schema_meta.shredded_maps[1].keys[0].sub_col_idx as usize;
    let off2 = |pidx: usize| m2.rg_blocks(pidx, 0)[0].offset;
    assert!(off2(2) < off2(1));
    assert!(off2(1) < off2(hot_sub2));
    assert!(off2(hot_sub2) < off2(other_sub2));
    assert!(off2(other_sub2) < off2(0));
    assert!(off2(0) < off2(3));

    // When `core_col_tiers` is empty, `Core` columns stay in schema order followed by shredded maps.
    oob_layout.core_col_tiers.clear();
    let mut empty_tier_opts = WriteOptions::new(WriteProfile::L1Compact);
    empty_tier_opts.layout = oob_layout;
    let mut empty_buf = Vec::new();
    let mut w3 = CetraWriter::new(
        std::io::Cursor::new(&mut empty_buf),
        Arc::clone(&schema),
        empty_tier_opts,
        None,
    )
    .unwrap();
    w3.write_batch(&batch).unwrap();
    w3.finish().unwrap();
    let r3 = CetraReader::open(Arc::new(SliceReader::new(empty_buf)), None).unwrap();
    let m3 = r3.meta();
    let hot_sub3 = m3.schema_meta.shredded_maps[0].keys[0].sub_col_idx as usize;
    let other_sub3 = m3.schema_meta.shredded_maps[1].keys[0].sub_col_idx as usize;
    let off3 = |pidx: usize| m3.rg_blocks(pidx, 0)[0].offset;
    assert!(off3(0) < off3(1));
    assert!(off3(1) < off3(2));
    assert!(off3(2) < off3(3));
    assert!(off3(3) < off3(hot_sub3));
    assert!(off3(hot_sub3) < off3(other_sub3));
}

#[test]
fn embedded_pack_streams_to_non_seekable_writer_with_zero_extra_gets_on_small_file_and_verify_full()
{
    use crate::format::{
        DEFAULT_TAIL_HINT, FLAG_EMBEDDED_PACK, FLAG_HAS_ARROW_SCHEMA, FLAG_HAS_PACK_REFS,
    };
    use crate::io::{RangeReader, SimulatedS3Config, SimulatedS3Reader};
    use crate::payload::pack::PackWriteOptions;

    struct NonSeekWriter(Vec<u8>);
    impl Write for NonSeekWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let pack_codec = {
        #[cfg(miri)]
        {
            Codec::Lz4
        }
        #[cfg(not(miri))]
        {
            Codec::Zstd
        }
    };
    let pack_opts = PackWriteOptions {
        codec: pack_codec,
        enable_trigram_skip: true,
        compress_toc_lz4: true,
        ..PackWriteOptions::default()
    };

    // 0. Invalid configs write 0 bytes to `out`.
    {
        let mut sink = NonSeekWriter(Vec::new());
        let mut bad_l0 = WriteOptions::new(WriteProfile::L0Fast);
        bad_l0.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        assert!(matches!(
            CetraWriter::new(NonSeekWriter(Vec::new()), Arc::clone(&schema), bad_l0, None),
            Err(FormatError::SchemaMismatch { .. })
        ));

        let mut bad_paths = WriteOptions::new(WriteProfile::L1Compact);
        bad_paths.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        bad_paths.pack_paths = vec!["packs/a.ctpk".to_owned()];
        assert!(matches!(
            CetraWriter::new(&mut sink, Arc::clone(&schema), bad_paths, None),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(sink.0.is_empty());

        let mut bad_local = WriteOptions::new(WriteProfile::L1Compact);
        bad_local.pack_mode = PackMode::LocalL0;
        let mut dummy_pb = ChunkPackBuilder::new([0x11; 16], pack_opts);
        assert!(matches!(
            CetraWriter::new(
                &mut sink,
                Arc::clone(&schema),
                bad_local,
                Some(&mut dummy_pb)
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(sink.0.is_empty());

        let mut bad_ipc = WriteOptions::new(WriteProfile::L1Compact);
        bad_ipc.arrow_schema_ipc = Some(Vec::new());
        assert!(matches!(
            CetraWriter::new(&mut sink, Arc::clone(&schema), bad_ipc, None),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(sink.0.is_empty());
    }

    // 1. Small embedded file (<= DEFAULT_TAIL_HINT): 1 GET cold open + 0 extra GETs via TailCachedReader!
    let small_n = 12usize;
    let small_payloads: Vec<String> = (0..small_n)
        .map(|i| {
            let tag = if i == 5 { "NeedleAlpha" } else { "FillerBeta" };
            format!("{tag}_{i:02}_{}", "p".repeat(600))
        })
        .collect();
    let small_refs: Vec<&str> = small_payloads.iter().map(String::as_str).collect();
    let small_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..small_n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(small_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        small_n,
    )
    .unwrap();

    let mut small_opts = WriteOptions::new(WriteProfile::L1Compact);
    small_opts.payload_cols = vec!["input".to_owned()];
    small_opts.narrow_trigram_cols = vec!["input".to_owned()];
    small_opts.arrow_schema_ipc = Some(vec![0xDE, 0xAD, 0xBE, 0xEF]);
    small_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: pack_opts,
        spill_threshold_bytes: 32 * 1024 * 1024,
    });

    let mut w_small = CetraWriter::new(
        NonSeekWriter(Vec::new()),
        Arc::clone(&schema),
        small_opts,
        None,
    )
    .unwrap();
    w_small.write_batch(&small_batch).unwrap();
    let (small_sink, small_stats, owned) = w_small.finish_into_inner().unwrap();
    assert!(owned.is_none());
    assert!(small_stats.embedded_pack_bytes > 0);
    assert_eq!(small_stats.pack_ids.len(), 1);
    assert!(small_sink.0.len() <= DEFAULT_TAIL_HINT as usize);

    let s3_small = Arc::new(
        SimulatedS3Reader::new(
            Arc::new(SliceReader::new(small_sink.0.clone())),
            SimulatedS3Config::default().with_direct_mode(0),
        )
        .with_remote_hint(true),
    );
    let r_small = CetraReader::open(Arc::clone(&s3_small) as Arc<dyn RangeReader>, None).unwrap();
    assert_eq!(s3_small.counters().gets, 1);
    assert!(r_small.meta().has_embedded_pack());
    assert_ne!(
        r_small.meta().postscript.flags
            & (FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_REFS | FLAG_HAS_ARROW_SCHEMA),
        0
    );
    assert_eq!(
        r_small.meta().schema_meta.arrow_schema_ipc.as_deref(),
        Some([0xDE, 0xAD, 0xBE, 0xEF].as_slice())
    );

    s3_small.reset_counters();
    let hits = r_small
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"needlealpha".to_vec(),
                case_insensitive: true,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(s3_small.counters().gets, 0);
    let hit_rows: usize = hits.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(hit_rows, 1);
    let hit_batch = hits[0].compact().unwrap();
    assert_eq!(
        hit_batch.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(5)
    );

    r_small.verify_full().unwrap();
    r_small
        .verify_full_with_pack(None, small_n as u64, Some(&schema))
        .unwrap();
    let dummy_pack = ChunkPackBuilder::new([0x99; 16], pack_opts);
    let mut dummy_pack_bytes = Vec::new();
    dummy_pack.finish(&mut dummy_pack_bytes).unwrap();
    let dummy_pr = ChunkPackReader::open(Arc::new(SliceReader::new(dummy_pack_bytes))).unwrap();
    assert!(matches!(
        r_small.verify_full_with_pack(Some(([0x99; 16], &dummy_pr)), small_n as u64, Some(&schema)),
        Err(FormatError::SchemaMismatch { .. })
    ));

    // Verify `repack_l1_cetra_preserving_packs` preserves embedded pack + arrow_schema_ipc.
    let mut repacked = NonSeekWriter(Vec::new());
    let repacked_stats = crate::gdpr::repack_l1_cetra_preserving_packs(
        Arc::new(SliceReader::new(small_sink.0)),
        &mut repacked,
        1,
    )
    .unwrap();
    assert_eq!(repacked_stats.pack_ids, small_stats.pack_ids);
    assert!(repacked_stats.embedded_pack_bytes > 0);
    let r_repacked = CetraReader::open(Arc::new(SliceReader::new(repacked.0)), None).unwrap();
    assert!(r_repacked.meta().has_embedded_pack());
    assert_eq!(
        r_repacked.meta().schema_meta.arrow_schema_ipc.as_deref(),
        Some([0xDE, 0xAD, 0xBE, 0xEF].as_slice())
    );
    r_repacked.verify_full().unwrap();

    // 2. Large embedded file (> DEFAULT_TAIL_HINT): 1 GET cold open + 1 lazy GET to open pack.
    let large_n = 320usize;
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let large_payloads: Vec<String> = (0..large_n)
        .map(|i| {
            let mut s = format!("Row{i:04}_");
            if i == 250 {
                s.push_str("TargetOmega_");
            }
            for _ in 0..1200usize {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                // Restrict to digits + lowercase excluding 't'/'a'/'r'/'g' mixups by using hex digits + '_'
                let ch = b"0123456789bcdfhjklmnpqsuvwxyz"[(rng as usize) % 29] as char;
                s.push(ch);
            }
            s
        })
        .collect();
    let large_refs: Vec<&str> = large_payloads.iter().map(String::as_str).collect();
    let large_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..large_n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(large_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        large_n,
    )
    .unwrap();

    let spill_thresh = {
        #[cfg(miri)]
        {
            usize::MAX
        }
        #[cfg(not(miri))]
        {
            1024
        }
    };
    let mut large_opts = WriteOptions::new(WriteProfile::L1Compact);
    large_opts.payload_cols = vec!["input".to_owned()];
    large_opts.narrow_trigram_cols = vec!["input".to_owned()];
    large_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: pack_opts,
        spill_threshold_bytes: spill_thresh,
    });

    let mut w_large = CetraWriter::new(
        NonSeekWriter(Vec::new()),
        Arc::clone(&schema),
        large_opts,
        None,
    )
    .unwrap();
    w_large.write_batch(&large_batch).unwrap();
    let (large_sink, large_stats, _) = w_large.finish_into_inner().unwrap();
    assert!(large_stats.embedded_pack_bytes > u64::from(DEFAULT_TAIL_HINT));

    let s3_large = Arc::new(
        SimulatedS3Reader::new(
            Arc::new(SliceReader::new(large_sink.0)),
            SimulatedS3Config::default().with_direct_mode(0),
        )
        .with_remote_hint(true),
    );
    let r_large = CetraReader::open(Arc::clone(&s3_large) as Arc<dyn RangeReader>, None).unwrap();
    assert_eq!(s3_large.counters().gets, 1);

    // First lazy pack open costs 1 GET (pack postscript + TOC within pack's DEFAULT_TAIL_HINT).
    s3_large.reset_counters();
    let (emb_off, emb_len) = r_large.meta().embedded_pack().unwrap();
    let sub = Arc::new(
        crate::SubRangeReader::new(
            Arc::clone(&s3_large) as Arc<dyn RangeReader>,
            emb_off,
            emb_len,
        )
        .unwrap(),
    );
    let pack = ChunkPackReader::open(sub).unwrap();
    assert_eq!(s3_large.counters().gets, 1);
    assert_eq!(pack.pack_id(), r_large.meta().schema_meta.pack_ids[0]);

    let large_hits = r_large
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"targetomega".to_vec(),
                case_insensitive: true,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        large_hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        1
    );
    let large_hit_batch = large_hits[0].compact().unwrap();
    assert_eq!(
        large_hit_batch.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(250)
    );
    r_large.verify_full().unwrap();

    // 3. 0-chunk empty embedded pack omission (all inline payloads <= INLINE_PAYLOAD_THRESHOLD).
    let inline_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(["short_a", "short_b", "short_c"]).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        3,
    )
    .unwrap();
    let mut inline_opts = WriteOptions::new(WriteProfile::L1Compact);
    inline_opts.payload_cols = vec!["input".to_owned()];
    inline_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: pack_opts,
        spill_threshold_bytes: 4096,
    });
    let mut w_inline = CetraWriter::new(
        NonSeekWriter(Vec::new()),
        Arc::clone(&schema),
        inline_opts,
        None,
    )
    .unwrap();
    w_inline.write_batch(&inline_batch).unwrap();
    let (inline_sink, inline_stats, _) = w_inline.finish_into_inner().unwrap();
    assert_eq!(inline_stats.embedded_pack_bytes, 0);
    assert!(inline_stats.pack_ids.is_empty());

    let r_inline = CetraReader::open(Arc::new(SliceReader::new(inline_sink.0)), None).unwrap();
    assert!(!r_inline.meta().has_embedded_pack());
    assert_eq!(
        r_inline.meta().postscript.flags & (FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_REFS),
        0
    );
    r_inline.verify_full().unwrap();
    r_inline
        .verify_full_with_pack(None, 3, Some(&schema))
        .unwrap();
}

#[test]
fn struct_and_nested_list_of_struct_shredding_roundtrip_with_nulls_and_empty_lists() {
    use crate::codec::ZonePred;
    use crate::format::{
        COL_FLAG_HAS_FILE_DICT, COL_FLAG_IS_VARLEN_CHILD, FLAG_HAS_SHREDDED_STRUCTS, LocalityGroup,
    };
    use crate::reader::{FilterExpr, Predicate};

    let empty_struct_dt = PhysicalType::Struct(vec![]);
    let core_struct_fields = vec![
        FormatField::new("env", PhysicalType::Utf8, false),
        FormatField::new("code", PhysicalType::Int32, true),
    ];
    let core_struct_dt = PhysicalType::Struct(core_struct_fields.clone());
    let tool_call_fields = vec![
        FormatField::new("call_id", PhysicalType::Utf8, false),
        FormatField::new("ok", PhysicalType::Bool, true),
    ];
    let tool_call_dt = PhysicalType::Struct(tool_call_fields.clone());
    let tool_calls_list_dt = PhysicalType::List(Box::new(tool_call_dt));
    let event_fields = vec![
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("ts", PhysicalType::Int64, true),
        FormatField::new("tool_calls", tool_calls_list_dt.clone(), false),
    ];
    let event_struct_dt = PhysicalType::Struct(event_fields.clone());
    let events_list_dt = PhysicalType::List(Box::new(event_struct_dt));

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("empty_struct", empty_struct_dt, true),
        FormatField::new("core_meta", core_struct_dt, true),
        FormatField::new("events", events_list_dt, true),
    ])
    .unwrap();

    // 1. Verify 0-row file emits FLAG_HAS_SHREDDED_STRUCTS and opens/verifies cleanly.
    {
        let mut opts0 = WriteOptions::new(WriteProfile::L1Compact);
        opts0.layout.core_col_tiers = vec![vec!["core_meta".to_owned()]];
        let mut buf0 = Vec::new();
        let w0 = CetraWriter::new(
            std::io::Cursor::new(&mut buf0),
            Arc::clone(&schema),
            opts0,
            None,
        )
        .unwrap();
        let (_, stats0, _) = w0.finish_into_inner().unwrap();
        assert_eq!(stats0.shredded_struct_cols, 7);
        let r0 = CetraReader::open(Arc::new(SliceReader::new(buf0)), None).unwrap();
        assert_ne!(r0.meta().postscript.flags & FLAG_HAS_SHREDDED_STRUCTS, 0);
        assert_eq!(r0.meta().schema_meta.shredded_structs.len(), 3);
        r0.verify_full().unwrap();
        assert!(r0.scan(&ScanRequest::default()).unwrap().is_empty());
    }

    // 2. Build 64 rows across 2 mini-blocks of 32:
    //    - MB 0 (0..32): mix of active rows, NULL empty_struct, NULL core_meta, NULL events (with placeholder!),
    //      NULL event struct items, empty tool_calls, and repeated leaf values ("tool.call", "fn_a") for DT01 dict.
    //    - MB 1 (32..64): ALL non-null empty lists `events = []` -> triggers 0-byte BLOCK_FLAG_CONST_EMPTY_COLLECTION!
    let n = 64usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let empty_struct_valid: Vec<bool> = (0..n).map(|r| r % 5 != 0).collect();
    let empty_struct_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: vec![],
                columns: vec![],
                row_count: n,
            })),
            Some(Bitmap::from_bools(&empty_struct_valid)),
        )
        .unwrap(),
    );

    let mut core_envs = Vec::with_capacity(n);
    let mut core_codes = Vec::with_capacity(n);
    let mut core_code_valid = Vec::with_capacity(n);
    let mut core_valid = Vec::with_capacity(n);
    for r in 0..n {
        if r % 4 == 1 {
            core_valid.push(false);
            core_envs.push("placeholder_env");
            core_codes.push(-999);
            core_code_valid.push(true);
        } else {
            core_valid.push(true);
            core_envs.push(if r % 2 == 0 { "prod" } else { "dev" });
            core_codes.push((r * 10) as i32);
            core_code_valid.push(r % 3 != 0);
        }
    }
    let core_meta_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: core_struct_fields,
                columns: vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(core_envs).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Int32(core_codes),
                            Some(Bitmap::from_bools(&core_code_valid)),
                        )
                        .unwrap(),
                    ),
                ],
                row_count: n,
            })),
            Some(Bitmap::from_bools(&core_valid)),
        )
        .unwrap(),
    );

    let mut ev_offsets = vec![0u32];
    let mut ev_row_valid = Vec::with_capacity(n);
    let mut ev_item_valid = Vec::new();
    let mut ev_names = Vec::new();
    let mut ev_ts = Vec::new();
    let mut ev_ts_valid = Vec::new();

    let mut tc_offsets = vec![0u32];
    let mut tc_item_valid = Vec::new();
    let mut tc_call_ids = Vec::new();
    let mut tc_oks = Vec::new();
    let mut tc_ok_valid = Vec::new();

    for r in 0..n {
        if r >= 32 {
            // MB 1: every row is non-null empty list `[]`.
            ev_row_valid.push(true);
            ev_offsets.push(ev_names.len() as u32);
            continue;
        }
        if r == 3 || r == 11 {
            // NULL list row WITH non-empty placeholder event to verify write compaction!
            ev_row_valid.push(false);
            ev_item_valid.push(true);
            ev_names.push("placeholder_never_interned");
            ev_ts.push(0);
            ev_ts_valid.push(true);
            tc_offsets.push(tc_call_ids.len() as u32);
            ev_offsets.push(ev_names.len() as u32);
            continue;
        }
        ev_row_valid.push(true);
        if r % 7 == 0 {
            ev_offsets.push(ev_names.len() as u32);
            continue;
        }
        for e in 0..3usize {
            if r == 4 && e == 1 {
                // NULL struct element inside events list.
                ev_item_valid.push(false);
                ev_names.push("placeholder_elem_never_interned");
                ev_ts.push(0);
                ev_ts_valid.push(false);
                tc_offsets.push(tc_call_ids.len() as u32);
                continue;
            }
            ev_item_valid.push(true);
            ev_names.push(if (r + e).is_multiple_of(2) {
                "tool.call"
            } else {
                "tool.result"
            });
            ev_ts.push((r * 100 + e) as i64);
            ev_ts_valid.push(e != 2);
            if e == 0 {
                for t in 0..2usize {
                    if r == 6 && t == 1 {
                        tc_item_valid.push(false);
                        tc_call_ids.push("placeholder_tc");
                        tc_oks.push(false);
                        tc_ok_valid.push(false);
                    } else {
                        tc_item_valid.push(true);
                        tc_call_ids.push(if (r + t).is_multiple_of(2) {
                            "fn_a"
                        } else {
                            "fn_b"
                        });
                        tc_oks.push(t == 0);
                        tc_ok_valid.push(r != 2);
                    }
                }
            }
            tc_offsets.push(tc_call_ids.len() as u32);
        }
        ev_offsets.push(ev_names.len() as u32);
    }

    let tc_struct = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: tool_call_fields,
                columns: vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(tc_call_ids).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Bool(Bitmap::from_bools(&tc_oks)),
                            Some(Bitmap::from_bools(&tc_ok_valid)),
                        )
                        .unwrap(),
                    ),
                ],
                row_count: tc_item_valid.len(),
            })),
            Some(Bitmap::from_bools(&tc_item_valid)),
        )
        .unwrap(),
    );
    let tc_list = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Struct(vec![
                    FormatField::new("call_id", PhysicalType::Utf8, false),
                    FormatField::new("ok", PhysicalType::Bool, true),
                ]),
                offsets: tc_offsets,
                values: Box::new(tc_struct),
            })),
            None,
        )
        .unwrap(),
    );
    let ev_struct = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: event_fields,
                columns: vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(ev_names).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Int64(ev_ts),
                            Some(Bitmap::from_bools(&ev_ts_valid)),
                        )
                        .unwrap(),
                    ),
                    tc_list,
                ],
                row_count: ev_item_valid.len(),
            })),
            Some(Bitmap::from_bools(&ev_item_valid)),
        )
        .unwrap(),
    );
    let events_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Struct(vec![
                    FormatField::new("name", PhysicalType::Utf8, false),
                    FormatField::new("ts", PhysicalType::Int64, true),
                    FormatField::new("tool_calls", tool_calls_list_dt, false),
                ]),
                offsets: ev_offsets,
                values: Box::new(ev_struct),
            })),
            Some(Bitmap::from_bools(&ev_row_valid)),
        )
        .unwrap(),
    );

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            empty_struct_col,
            core_meta_col,
            events_col,
        ],
        n,
    )
    .unwrap();

    // Expected columns with canonical NULL-list compaction (matching decode semantics).
    let expected_cols = batch.columns();

    for write_threads in [1usize, 4usize] {
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.mini_block_size = 32;
        opts.row_group_size = 64;
        opts.write_threads = write_threads;
        opts.layout.core_col_tiers = vec![vec!["core_meta".to_owned()]];
        opts.layout.dict_hint_cols = vec![
            "core_meta.env".to_owned(),
            "events.name".to_owned(),
            "events.tool_calls.call_id".to_owned(),
        ];

        let mut bytes = Vec::new();
        let stats = {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            let (_, stats, _) = w.finish_into_inner().unwrap();
            stats
        };
        assert_eq!(stats.shredded_struct_cols, 7);

        let reader = CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap();
        reader.verify_full().unwrap();

        let meta = reader.meta();
        // core_meta (cidx=2) and its children stay Core; empty_struct (cidx=1) and events (cidx=3) are WideRow.
        assert_eq!(meta.col_dir[1].locality_group, LocalityGroup::WideRow);
        assert_eq!(meta.col_dir[2].locality_group, LocalityGroup::Core);
        assert_eq!(meta.col_dir[3].locality_group, LocalityGroup::WideRow);
        let events_dir = meta
            .schema_meta
            .shredded_structs
            .iter()
            .find(|d| d.logical_col_idx == 3)
            .unwrap();
        let ev_name_pidx = events_dir.children[0].phys_col_id as usize;
        assert_eq!(
            meta.col_dir[ev_name_pidx].locality_group,
            LocalityGroup::WideRow
        );
        assert_ne!(
            meta.col_dir[ev_name_pidx].col_flags & COL_FLAG_IS_VARLEN_CHILD,
            0
        );
        assert_ne!(
            meta.col_dir[ev_name_pidx].col_flags & COL_FLAG_HAS_FILE_DICT,
            0
        );
        // Placeholder strings under NULL rows must NOT have been interned into DT01!
        let ev_name_dict = reader.meta().hot_dict(ev_name_pidx).unwrap();
        if let Some(d) = ev_name_dict {
            assert_eq!(d.len(), 2);
        }

        // MB 1 (32..64) on `events` must emit 0-byte ConstEmptyCollection!
        let mb1_blk = &meta.rg_blocks(3, 0)[1];
        assert_eq!(mb1_blk.encoding, Encoding::Const);
        assert_eq!(mb1_blk.stored_len, 0);
        assert_ne!(
            mb1_blk.block_flags & crate::format::BLOCK_FLAG_CONST_EMPTY_COLLECTION,
            0
        );

        // Scan sequentially and in parallel; verify row-by-row scalars match input.
        for rt in [1usize, 4usize] {
            let scanned = reader
                .scan(&ScanRequest {
                    read_threads: rt,
                    ..ScanRequest::default()
                })
                .unwrap();
            let got_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
            assert_eq!(got_rows, n);
            let mut cursor = 0usize;
            for sb in &scanned {
                let compact = sb.compact().unwrap();
                for r in 0..compact.num_rows() {
                    let row = cursor + r;
                    for (col_idx, exp_col) in expected_cols.iter().enumerate() {
                        let got = compact.column(col_idx).unwrap().get_scalar(r).unwrap();
                        let exp = exp_col.get_scalar(row).unwrap();
                        assert!(
                            got.semantic_eq(&exp),
                            "mismatch at row {row} col {col_idx} (wt={write_threads}, rt={rt})"
                        );
                    }
                }
                cursor += compact.num_rows();
            }

            // Verify IsNotNull + Not(Eq) filter on shredded parent column!
            let filtered = reader
                .scan(&ScanRequest {
                    predicates: vec![Predicate {
                        column: "events".to_owned(),
                        map_key: None,
                        pred: ZonePred::IsNotNull,
                    }],
                    filter_exprs: vec![FilterExpr::Not(Box::new(FilterExpr::Pred(Predicate {
                        column: "core_meta".to_owned(),
                        map_key: None,
                        pred: ZonePred::Eq(crate::codec::ZoneValue::I64(0)),
                    })))],
                    read_threads: rt,
                    ..ScanRequest::default()
                })
                .unwrap();
            // `NOT (core_meta = 0)` keeps rows where core_meta IS NOT NULL; combined with `events IS NOT NULL`!
            let hit_ids: Vec<i64> = filtered
                .iter()
                .flat_map(|b| {
                    let cb = b.compact().unwrap();
                    (0..cb.num_rows())
                        .map(|r| match cb.column(0).unwrap().get_scalar(r).unwrap() {
                            ScalarValue::Int64(v) => v,
                            other => panic!("expected Int64, got {other:?}"),
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            let exp_ids: Vec<i64> = (0..n as i64)
                .filter(|&r| r != 3 && r != 11 && (r as usize) % 4 != 1)
                .collect();
            assert_eq!(hit_ids, exp_ids);

            // take_rows across both mini-blocks.
            let taken = reader.take_rows(&[35, 3, 4, 0, 11, 63], None, rt).unwrap();
            let mut got_take_rows = Vec::new();
            for tb in &taken {
                let c = tb.compact().unwrap();
                for r in 0..c.num_rows() {
                    let row_id = match c.column(0).unwrap().get_scalar(r).unwrap() {
                        ScalarValue::Int64(v) => v as usize,
                        other => panic!("expected Int64, got {other:?}"),
                    };
                    for (col_idx, exp_col) in expected_cols.iter().enumerate() {
                        let got = c.column(col_idx).unwrap().get_scalar(r).unwrap();
                        let exp = exp_col.get_scalar(row_id).unwrap();
                        assert!(got.semantic_eq(&exp));
                    }
                    got_take_rows.push(row_id);
                }
            }
            assert_eq!(got_take_rows.len(), 6);
        }

        // Verify GDPR whole-RG read path reconstructs shredded structs & DT01 dicts cleanly.
        let rg_batch = reader.read_non_payload_rg_batch(0).unwrap();
        assert_eq!(rg_batch.num_rows(), n);
        for r in 0..n {
            for (col_idx, exp_col) in expected_cols.iter().enumerate() {
                let got = rg_batch.column(col_idx).unwrap().get_scalar(r).unwrap();
                let exp = exp_col.get_scalar(r).unwrap();
                assert!(got.semantic_eq(&exp));
            }
        }
    }

    // 3. Fused ExternalPayload + ShreddedStruct (exercises Stage 1 & fused take_rows in payload.rs).
    {
        let payload_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
            FormatField::new(
                "core_meta",
                batch.schema().fields()[2].data_type.clone(),
                true,
            ),
            FormatField::new("events", batch.schema().fields()[3].data_type.clone(), true),
        ])
        .unwrap();
        let bodies: Vec<String> = (0..n)
            .map(|r| format!("payload_row_{r}_{}", "p".repeat(300)))
            .collect();
        let pbatch = DecodedBatch::try_new_all(
            Arc::clone(&payload_schema),
            vec![
                batch.column(0).unwrap().clone(),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(bodies.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                batch.column(2).unwrap().clone(),
                batch.column(3).unwrap().clone(),
            ],
            n,
        )
        .unwrap();
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.mini_block_size = 32;
        opts.row_group_size = 64;
        opts.write_threads = 4;
        opts.payload_cols = vec!["body".to_owned()];
        opts.layout.core_col_tiers = vec![vec!["core_meta".to_owned()]];
        opts.layout.dict_hint_cols = vec![
            "core_meta.env".to_owned(),
            "events.name".to_owned(),
            "events.tool_calls.call_id".to_owned(),
        ];
        let mut bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut bytes),
                Arc::clone(&payload_schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&pbatch).unwrap();
            w.finish().unwrap();
        }
        let preader = CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap();
        preader.verify_full().unwrap();

        // Fused scan with OuterNulls P1 filter + payload + shredded struct projection.
        let fused_scan = preader
            .scan(&ScanRequest {
                predicates: vec![Predicate {
                    column: "events".to_owned(),
                    map_key: None,
                    pred: ZonePred::IsNotNull,
                }],
                read_threads: 4,
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            fused_scan.iter().map(DecodedBatch::num_rows).sum::<usize>(),
            n - 2
        );
        for fb in &fused_scan {
            let cb = fb.compact().unwrap();
            for r in 0..cb.num_rows() {
                let row_id = match cb.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Int64(v) => v as usize,
                    other => panic!("expected Int64, got {other:?}"),
                };
                for col_idx in 0..payload_schema.len() {
                    let got = cb.column(col_idx).unwrap().get_scalar(r).unwrap();
                    let exp = pbatch.column(col_idx).unwrap().get_scalar(row_id).unwrap();
                    assert!(got.semantic_eq(&exp));
                }
            }
        }

        // Fused take_rows (with ExternalPayload + ShreddedStruct).
        let fused_taken = preader.take_rows(&[0, 3, 4, 35, 63], None, 4).unwrap();
        let mut total_taken = 0usize;
        for tb in &fused_taken {
            let cb = tb.compact().unwrap();
            for r in 0..cb.num_rows() {
                let row_id = match cb.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Int64(v) => v as usize,
                    other => panic!("expected Int64, got {other:?}"),
                };
                for col_idx in 0..payload_schema.len() {
                    let got = cb.column(col_idx).unwrap().get_scalar(r).unwrap();
                    let exp = pbatch.column(col_idx).unwrap().get_scalar(row_id).unwrap();
                    assert!(got.semantic_eq(&exp));
                }
                total_taken += 1;
            }
        }
        assert_eq!(total_taken, 5);
    }
}

#[test]
fn list_of_struct_over_65535_items_in_single_mini_block_roundtrip() {
    use crate::format::{COL_FLAG_HAS_FILE_DICT, COL_FLAG_IS_VARLEN_CHILD};

    let item_fields = vec![
        FormatField::new("kind", PhysicalType::Utf8, true),
        FormatField::new("val", PhysicalType::Int32, false),
    ];
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "events",
            PhysicalType::List(Box::new(PhysicalType::Struct(item_fields.clone()))),
            false,
        ),
    ])
    .unwrap();

    // 1,000 rows * 70 items = 70,000 nested items in 1 mini-block, with 68,000 nulls (> 65,535!) on `kind`.
    let n = 1_000usize;
    let items_per_row = 70usize;
    let total_items = n * items_per_row;
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    for i in 1..=n {
        offsets.push((i * items_per_row) as u32);
    }
    let mut kinds = Vec::with_capacity(total_items);
    let mut kind_valid = Vec::with_capacity(total_items);
    let mut vals = Vec::with_capacity(total_items);
    let mut expected_nulls = 0u32;
    for idx in 0..total_items {
        vals.push((idx % 100) as i32);
        if idx < 68_000 {
            kinds.push("");
            kind_valid.push(false);
            expected_nulls += 1;
        } else {
            kinds.push(if idx % 2 == 0 { "alpha" } else { "beta" });
            kind_valid.push(true);
        }
    }
    assert_eq!(expected_nulls, 68_000);

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Struct(item_fields.clone()),
                        offsets,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(DecodedStruct {
                                    fields: item_fields,
                                    columns: vec![
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8(
                                                    Utf8Buffer::try_from_slices(kinds).unwrap(),
                                                ),
                                                Some(Bitmap::from_bools(&kind_valid)),
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Int32(vals),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                    ],
                                    row_count: total_items,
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

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.mini_block_size = 2048;
    opts.row_group_size = 2048;
    opts.layout.dict_hint_cols = vec!["events.kind".to_owned()];

    let mut bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap();
    reader.verify_full().unwrap();

    let meta = reader.meta();
    let dir = &meta.schema_meta.shredded_structs[0];
    let kind_pidx = dir.children[0].phys_col_id as usize;
    let val_pidx = dir.children[1].phys_col_id as usize;
    assert_eq!(meta.rg_blocks(kind_pidx, 0).len(), 1);
    assert_eq!(meta.rg_blocks(kind_pidx, 0)[0].row_count, n as u16);
    assert_eq!(meta.rg_blocks(kind_pidx, 0)[0].null_count, 0);
    assert_eq!(meta.rg_blocks(val_pidx, 0)[0].null_count, 0);
    assert_eq!(meta.col_dir[kind_pidx].null_count_total, 68_000);
    assert_ne!(
        meta.col_dir[kind_pidx].col_flags & COL_FLAG_IS_VARLEN_CHILD,
        0
    );
    assert_ne!(
        meta.col_dir[kind_pidx].col_flags & COL_FLAG_HAS_FILE_DICT,
        0
    );
    assert_eq!(meta.rg_blocks(kind_pidx, 0)[0].encoding, Encoding::Dict);

    for rt in [1usize, 4usize] {
        let scanned = reader
            .scan(&ScanRequest {
                read_threads: rt,
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(scanned.len(), 1);
        let got_col = scanned[0].column(1).unwrap();
        assert_eq!(got_col.len(), n);
        for r in [0usize, 500, 970, 971, 999] {
            assert!(
                got_col
                    .get_scalar(r)
                    .unwrap()
                    .semantic_eq(&batch.column(1).unwrap().get_scalar(r).unwrap()),
                "mismatch on row {r} (rt={rt})"
            );
        }

        let taken = reader.take_rows(&[999, 0, 971], None, rt).unwrap();
        let tb = taken[0].compact().unwrap();
        assert_eq!(tb.num_rows(), 3);
        for (pos, expected_row) in [(0usize, 0usize), (1, 971), (2, 999)] {
            assert_eq!(
                tb.column(0).unwrap().get_scalar(pos).unwrap(),
                ScalarValue::Int64(expected_row as i64)
            );
            assert!(
                tb.column(1)
                    .unwrap()
                    .get_scalar(pos)
                    .unwrap()
                    .semantic_eq(&batch.column(1).unwrap().get_scalar(expected_row).unwrap())
            );
        }
    }
}

#[test]
fn spans_with_shredded_events_and_links_hot_tail_under_192_kib() {
    use crate::format::DEFAULT_TAIL_HINT;
    use crate::types::TimeUnit;

    let ts = PhysicalType::timestamp_utc();
    let utf8_list = PhysicalType::List(Box::new(PhysicalType::Utf8));
    let ev_fields = vec![
        FormatField::new("time", ts.clone(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ];
    let lk_fields = vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ];
    let f = |n: &str, t: PhysicalType, nu: bool| FormatField::new(n, t, nu);
    let schema = FormatSchema::try_new_arc(vec![
        f("project_id", PhysicalType::Utf8, false),
        f("trace_id", PhysicalType::fixed_bytes16(), false),
        f("span_id", PhysicalType::fixed_bytes8(), false),
        f("parent_span_id", PhysicalType::fixed_bytes8(), true),
        f("name", PhysicalType::Utf8, false),
        f("span_kind", PhysicalType::Utf8, false),
        f("start_time", ts.clone(), false),
        f("end_time", ts.clone(), false),
        f("duration_ns", PhysicalType::Int64, false),
        f("status", PhysicalType::Utf8, false),
        f("status_message", PhysicalType::Utf8, true),
        f("service_name", PhysicalType::Utf8, true),
        f("session_id", PhysicalType::Utf8, true),
        f("user_id", PhysicalType::Utf8, true),
        f("environment", PhysicalType::Utf8, true),
        f("release", PhysicalType::Utf8, true),
        f("tags", utf8_list.clone(), false),
        f("metadata", PhysicalType::map_utf8(), false),
        f("provider", PhysicalType::Utf8, true),
        f("request_model", PhysicalType::Utf8, true),
        f("response_model", PhysicalType::Utf8, true),
        f("model", PhysicalType::Utf8, true),
        f("prompt_name", PhysicalType::Utf8, true),
        f("prompt_version", PhysicalType::Int64, true),
        f("operation", PhysicalType::Utf8, true),
        f("input_tokens", PhysicalType::Int64, true),
        f("output_tokens", PhysicalType::Int64, true),
        f("cache_read_tokens", PhysicalType::Int64, true),
        f("cache_write_tokens", PhysicalType::Int64, true),
        f("reasoning_tokens", PhysicalType::Int64, true),
        f("total_tokens", PhysicalType::Int64, true),
        f("cost_input", PhysicalType::Float64, true),
        f("cost_output", PhysicalType::Float64, true),
        f("cost_total", PhysicalType::Float64, true),
        f("cost_source", PhysicalType::Utf8, true),
        f("ttft_ns", PhysicalType::Int64, true),
        f("request_params", PhysicalType::Utf8, true),
        f("input", PhysicalType::Utf8, true),
        f("input_format", PhysicalType::Utf8, true),
        f("output", PhysicalType::Utf8, true),
        f("output_format", PhysicalType::Utf8, true),
        f("input_preview", PhysicalType::Utf8, true),
        f("output_preview", PhysicalType::Utf8, true),
        f("system_instructions", PhysicalType::Utf8, true),
        f("tool_definitions", PhysicalType::Utf8, true),
        f("attributes", PhysicalType::map_utf8(), false),
        f("resource_attributes", PhysicalType::map_utf8(), false),
        f("scope_name", PhysicalType::Utf8, true),
        f("scope_version", PhysicalType::Utf8, true),
        f(
            "events",
            PhysicalType::List(Box::new(PhysicalType::Struct(ev_fields.clone()))),
            false,
        ),
        f(
            "links",
            PhysicalType::List(Box::new(PhysicalType::Struct(lk_fields.clone()))),
            false,
        ),
        f("media_refs", utf8_list.clone(), false),
        f("truncated", utf8_list.clone(), false),
        f("conventions", utf8_list, false),
        f("ingest_time", ts, false),
        f("schema_version", PhysicalType::Int64, false),
    ])
    .unwrap();

    // 8 RGs x 16 mini-blocks = 128 mini-blocks per column (~1M-row L1 spans block count),
    // exercising full 56 logical + 6 shredded events/links + shredded map columns.
    let n = 1_024usize;
    let utf8_const =
        |s: &str| DecodedColumn::try_new_const(ScalarValue::Utf8(s.to_owned()), n).unwrap();
    let i64_seq: Vec<i64> = (0..n as i64).collect();
    let tids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&((i / 4) as u64).to_be_bytes());
            b
        })
        .collect();
    let sids: Vec<[u8; 8]> = (0..n).map(|i| (i as u64).to_be_bytes()).collect();
    let sessions: Vec<String> = (0..n).map(|i| format!("sess_{}", i % 64)).collect();
    let users: Vec<String> = (0..n).map(|i| format!("user_{}", i % 16)).collect();
    let spans_names: Vec<&str> = (0..n)
        .map(|i| match i % 4 {
            0 => "openai.chat",
            1 => "anthropic.messages",
            2 => "tool.lookup",
            _ => "agent.plan",
        })
        .collect();

    let empty_list = |item_type: PhysicalType| {
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: item_type.clone(),
                    offsets: vec![0u32; n + 1],
                    values: Box::new(
                        DecodedColumn::try_new_const(ScalarValue::Null(item_type), 0).unwrap(),
                    ),
                })),
                None,
            )
            .unwrap(),
        )
    };
    let map_with_hot_keys = |key: &str| {
        let mut offsets = Vec::with_capacity(n + 1);
        let mut keys = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        offsets.push(0u32);
        for i in 0..n {
            keys.push(key);
            vals.push(if i % 2 == 0 { "v0" } else { "v1" });
            offsets.push((i + 1) as u32);
        }
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(
                    MapUtf8Buffer::try_new(
                        offsets,
                        RawUtf8Buffer::try_from_slices(keys).unwrap(),
                        RawUtf8Buffer::try_from_slices(vals).unwrap(),
                        None,
                    )
                    .unwrap(),
                )),
                None,
            )
            .unwrap(),
        )
    };

    let ev_offsets: Vec<u32> = (0..=n as u32).collect();
    let ev_times: Vec<i64> = (0..n as i64).map(|i| 1_700_000_000_000 + i).collect();
    let ev_names: Vec<&str> = (0..n)
        .map(|i| {
            if i % 2 == 0 {
                "gen_ai.content"
            } else {
                "exception"
            }
        })
        .collect();
    let ev_attrs: Vec<&str> = (0..n).map(|_| "{\"msg\":\"ok\"}").collect();
    let c_events = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Struct(ev_fields.clone()),
                offsets: ev_offsets,
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: ev_fields,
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
                            row_count: n,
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

    let lk_offsets: Vec<u32> = (0..=n as u32).map(|i| i / 2).collect();
    let lk_count = n / 2;
    let lk_tids: Vec<[u8; 16]> = (0..lk_count).map(|i| [i as u8; 16]).collect();
    let lk_sids: Vec<[u8; 8]> = (0..lk_count).map(|i| [i as u8; 8]).collect();
    let lk_attrs: Vec<&str> = vec!["{}"; lk_count];
    let c_links = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Struct(lk_fields.clone()),
                offsets: lk_offsets,
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: lk_fields,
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
                                            FixedBinaryBuffer::try_new(8, lk_sids.into_flattened())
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
                            row_count: lk_count,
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

    let ts_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Timestamp {
                values: i64_seq.iter().map(|i| 1_700_000_000_000 + i).collect(),
                unit: TimeUnit::Nanosecond,
                tz: Some("UTC".to_owned()),
            },
            None,
        )
        .unwrap(),
    );
    let i64_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(DecodedFlat::Int64(i64_seq.clone()), None).unwrap(),
    );
    let f64_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Float64(i64_seq.iter().map(|i| (*i as f64) * 0.001).collect()),
            None,
        )
        .unwrap(),
    );
    let long_io: Vec<&str> = vec!["prompt_body_segment_0123456789abcdef"; n];
    let payload_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(long_io).unwrap()),
            None,
        )
        .unwrap(),
    );

    let cols = vec![
        utf8_const("proj_0"),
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
        DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::fixed_bytes8()), n).unwrap(),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(spans_names).unwrap()),
                None,
            )
            .unwrap(),
        ),
        utf8_const("LLM"),
        ts_col.clone(),
        ts_col.clone(),
        i64_col.clone(),
        utf8_const("OK"),
        utf8_const(""),
        utf8_const("svc"),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(
                        sessions.iter().map(String::as_str).collect::<Vec<_>>(),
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
                    Utf8Buffer::try_from_slices(
                        users.iter().map(String::as_str).collect::<Vec<_>>(),
                    )
                    .unwrap(),
                ),
                None,
            )
            .unwrap(),
        ),
        utf8_const("prod"),
        utf8_const("1.0"),
        empty_list(PhysicalType::Utf8),
        map_with_hot_keys("customer_id"),
        utf8_const("openai"),
        utf8_const("gpt-4o"),
        utf8_const("gpt-4o"),
        utf8_const("gpt-4o"),
        utf8_const("chat_v1"),
        i64_col.clone(),
        utf8_const("chat"),
        i64_col.clone(),
        i64_col.clone(),
        i64_col.clone(),
        i64_col.clone(),
        i64_col.clone(),
        i64_col.clone(),
        f64_col.clone(),
        f64_col.clone(),
        f64_col,
        utf8_const("table"),
        i64_col.clone(),
        utf8_const("{}"),
        payload_col.clone(),
        utf8_const("chat"),
        payload_col,
        utf8_const("chat"),
        utf8_const("hello"),
        utf8_const("world"),
        utf8_const("be helpful"),
        utf8_const("[]"),
        map_with_hot_keys("gen_ai.system"),
        map_with_hot_keys("service.version"),
        utf8_const("cetra"),
        utf8_const("1.0.0"),
        c_events,
        c_links,
        empty_list(PhysicalType::Utf8),
        empty_list(PhysicalType::Utf8),
        empty_list(PhysicalType::Utf8),
        ts_col,
        i64_col,
    ];
    let batch = DecodedBatch::try_new_all(Arc::clone(&schema), cols, n).unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
    opts.row_group_size = 128;
    opts.mini_block_size = 8;
    let mut bytes = Vec::new();
    let stats = {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap()
    };

    let reader = CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap();
    reader.verify_full().unwrap();
    assert_eq!(reader.meta().schema_meta.shredded_structs.len(), 2);
    assert!(
        stats.hot_tail_bytes <= DEFAULT_TAIL_HINT,
        "spans with shredded events/links hot_tail_bytes {} exceeded 192 KiB DEFAULT_TAIL_HINT",
        stats.hot_tail_bytes
    );
    eprintln!(
        "spans_with_shredded_events_and_links_hot_tail: phys_cols={}, hot_tail_bytes={} (<= {})",
        reader.meta().col_dir.len(),
        stats.hot_tail_bytes,
        DEFAULT_TAIL_HINT
    );
}

#[test]
fn trace_id_bloom_uses_tight_fpp_and_other_columns_keep_default() {
    use crate::format::LazyIndexKind;
    use crate::simd::bloom::{BloomIndex, cetra_bloom_hash};

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("session_id", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 5_000usize;
    let trace_ids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0] = 0x01;
            b[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let session_ids: Vec<String> = (0..n).map(|i| format!("session-{i:05}")).collect();
    let session_refs: Vec<&str> = session_ids.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, trace_ids.clone().into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(session_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let opts = test_traces_write_options(WriteProfile::L0Fast);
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

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    reader.verify_full().unwrap();

    let decode_col_bloom = |pidx: usize| -> BloomIndex {
        if let Some(bloom) = reader.meta().hot_bloom(pidx).unwrap() {
            let bloom2 = reader.meta().hot_bloom(pidx).unwrap().unwrap();
            assert!(
                Arc::ptr_eq(&bloom, &bloom2),
                "hot_bloom should return cached Arc without re-decoding"
            );
            return (*bloom).clone();
        }
        let entry = reader
            .meta()
            .lazy_dir
            .iter()
            .find(|e| e.kind == LazyIndexKind::Bloom && e.phys_col_id as usize == pidx)
            .expect("column bloom should be in hot tail or lazy_dir");
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        BloomIndex::from_bytes(&file_bytes[start..end]).unwrap()
    };

    let trace_bloom = decode_col_bloom(0);
    let session_bloom = decode_col_bloom(1);

    let (BloomIndex::PerRowGroup(trace_rgs), BloomIndex::PerRowGroup(session_rgs)) =
        (&trace_bloom, &session_bloom)
    else {
        panic!("expected PerRowGroup bloom indexes");
    };
    assert_eq!(trace_rgs.len(), session_rgs.len());
    assert!(!trace_rgs.is_empty());

    let trace_blocks: usize = trace_rgs.iter().map(|b| b.num_blocks()).sum();
    let session_blocks: usize = session_rgs.iter().map(|b| b.num_blocks()).sum();
    assert!(
        trace_blocks > session_blocks,
        "trace_id bloom ({trace_blocks} blocks at 0.003% FPP) must have strictly more blocks than session_id ({session_blocks} blocks at 1% FPP)"
    );

    for tid in &trace_ids {
        let h = cetra_bloom_hash(tid);
        assert!(
            trace_bloom.contains_any_hash(&[h]),
            "bloom must never false-negative on present trace_id"
        );
    }

    let absent_probes = 10_000usize;
    let mut false_positives = 0usize;
    for j in 0..absent_probes {
        let mut absent = [0u8; 16];
        absent[0] = 0xAA;
        absent[8..16].copy_from_slice(&(j as u64).to_le_bytes());
        let h = cetra_bloom_hash(&absent);
        if trace_bloom.contains_any_hash(&[h]) {
            false_positives += 1;
        }
    }
    assert!(
        false_positives < 10,
        "expected < 0.1% (< 10 / 10,000) empirical FPP on trace_id bloom, got {false_positives}"
    );
}

#[test]
fn trace_id_in_list_filter_with_foldhash_exact_matches() {
    use crate::codec::{ZonePred, ZoneValue};
    use crate::column::Selection;
    use crate::reader::Predicate;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("day", PhysicalType::Date32, false),
    ])
    .unwrap();

    let n = 256usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let trace_ids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0] = 0x11;
            b[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let days: Vec<i32> = (0..n).map(|i| 19_000 + i as i32).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, trace_ids.clone().into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Date32(days), None).unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = test_traces_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 128;
    opts.mini_block_size = 64;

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

    let present_indices = [3usize, 17, 42, 77, 101, 133, 160, 199, 222, 250];
    let mut trace_in_vals: Vec<ZoneValue> = present_indices
        .iter()
        .map(|&idx| ZoneValue::Bytes(trace_ids[idx].to_vec()))
        .collect();
    for j in 0..190usize {
        let mut absent = [0u8; 16];
        absent[0] = 0xFE;
        absent[8..16].copy_from_slice(&(j as u64).to_le_bytes());
        trace_in_vals.push(ZoneValue::Bytes(absent.to_vec()));
    }
    assert_eq!(trace_in_vals.len(), 200);

    let collect_ids = |batches: &[DecodedBatch]| -> Vec<i64> {
        let mut out = Vec::new();
        for b in batches {
            let col = b.columns()[0].materialize().unwrap();
            let DecodedFlat::Int64(vals) = col.data() else {
                panic!("expected Int64 id column");
            };
            match b.selection() {
                Selection::All => out.extend_from_slice(vals),
                Selection::Mask(bm) => {
                    for r in bm.iter_ones() {
                        out.push(vals[r]);
                    }
                }
                Selection::Indices(idxs) => {
                    for &r in idxs {
                        out.push(vals[r as usize]);
                    }
                }
            }
        }
        out
    };

    let trace_batches = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new("trace_id", ZonePred::In(trace_in_vals))],
            ..ScanRequest::default()
        })
        .unwrap();
    let expected_trace_ids: Vec<i64> = present_indices.iter().map(|&i| i as i64).collect();
    assert_eq!(collect_ids(&trace_batches), expected_trace_ids);

    // Date IN predicate with 20 values (> 8 threshold, exercising eval_ord_slice with foldhash::HashSet).
    let expected_date_ids: Vec<i64> = (0..12).map(|k| k * 20).collect();
    let mut date_in_vals: Vec<ZoneValue> = expected_date_ids
        .iter()
        .map(|&id| ZoneValue::Date(19_000 + id as i32))
        .collect();
    for k in 0..8 {
        date_in_vals.push(ZoneValue::Date(30_000 + k));
    }
    assert_eq!(date_in_vals.len(), 20);

    let date_batches = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new("day", ZonePred::In(date_in_vals))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(collect_ids(&date_batches), expected_date_ids);
}

#[test]
fn trace_id_l0_and_l1_bloom_tiers_stay_within_tail_hint() {
    use crate::simd::bloom::{BloomIndex, Sbbf};

    let schema = FormatSchema::try_new_arc(vec![FormatField::new(
        "trace_id",
        PhysicalType::fixed_bytes16(),
        false,
    )])
    .unwrap();

    let make_trace_batch = |n: usize| -> DecodedBatch {
        let trace_ids: Vec<[u8; 16]> = (0..n)
            .map(|i| {
                let mut b = [0u8; 16];
                b[0] = 0x22;
                b[8..16].copy_from_slice(&(i as u64).to_le_bytes());
                b
            })
            .collect();
        DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, trace_ids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            )],
            n,
        )
        .unwrap()
    };

    // L0 tier (ndv = 5_000 <= 16_000 -> 3e-5 FPP)
    let l0_ndv = 5_000usize;
    let l0_batch = make_trace_batch(l0_ndv);
    let l0_opts = test_traces_write_options(WriteProfile::L0Fast);
    let mut l0_bytes = Vec::new();
    let mut l0_writer = CetraWriter::new(
        std::io::Cursor::new(&mut l0_bytes),
        Arc::clone(&schema),
        l0_opts,
        None,
    )
    .unwrap();
    l0_writer.write_batch(&l0_batch).unwrap();
    let l0_stats = l0_writer.finish().unwrap();
    assert!(
        l0_stats.hot_tail_bytes < DEFAULT_TAIL_HINT,
        "L0 trace_id Hot Tail ({} B) must stay < DEFAULT_TAIL_HINT ({DEFAULT_TAIL_HINT} B)",
        l0_stats.hot_tail_bytes
    );
    let l0_reader = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    assert_ne!(
        l0_reader.meta().col_dir[0].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL,
        0,
        "L0 trace_id bloom must reside in Hot Tail"
    );
    let l0_bloom = l0_reader
        .meta()
        .hot_bloom(0)
        .unwrap()
        .expect("L0 hot_bloom must be present");
    let BloomIndex::PerRowGroup(l0_rgs) = l0_bloom.as_ref() else {
        panic!("expected PerRowGroup bloom");
    };
    let l0_blocks: usize = l0_rgs.iter().map(Sbbf::num_blocks).sum();
    let default_blocks = Sbbf::new_for_ndv(l0_ndv, 0.01).num_blocks();
    assert!(
        l0_blocks > default_blocks,
        "L0 3e-5 bloom ({l0_blocks} blocks) must exceed 0.01 bloom ({default_blocks} blocks)"
    );

    // L1 tier (16_000 < ndv = 18_000 <= 80_000 -> 1e-4 FPP, fits in 192 KiB DEFAULT_TAIL_HINT)
    let l1_ndv = 18_000usize;
    let l1_batch = make_trace_batch(l1_ndv);
    let l1_opts = test_traces_write_options(WriteProfile::L1Compact);
    let mut l1_bytes = Vec::new();
    let mut l1_writer = CetraWriter::new(
        std::io::Cursor::new(&mut l1_bytes),
        Arc::clone(&schema),
        l1_opts,
        None,
    )
    .unwrap();
    l1_writer.write_batch(&l1_batch).unwrap();
    let l1_stats = l1_writer.finish().unwrap();
    assert!(
        l1_stats.hot_tail_bytes < DEFAULT_TAIL_HINT,
        "L1 18k-trace Hot Tail ({} B) must stay < DEFAULT_TAIL_HINT ({DEFAULT_TAIL_HINT} B)",
        l1_stats.hot_tail_bytes
    );
    let l1_reader = CetraReader::open(Arc::new(SliceReader::new(l1_bytes)), None).unwrap();
    assert_ne!(
        l1_reader.meta().col_dir[0].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL,
        0,
        "L1 trace_id bloom must reside in Hot Tail"
    );
}

#[test]
fn finish_with_meta_matches_read_from_for_l0_and_l1() {
    use crate::format::LazyIndexKind;
    use crate::reader::CetraFileMeta;
    use crate::simd::cetra_bloom_hash;
    use crate::types::TimeUnit;

    let assert_meta_matches =
        |written_meta: &CetraFileMeta, disk_meta: &CetraFileMeta, probe_hashes: &[u64]| {
            assert_eq!(written_meta.file_len, disk_meta.file_len);
            assert_eq!(written_meta.postscript, disk_meta.postscript);
            assert_eq!(written_meta.col_dir, disk_meta.col_dir);
            assert_eq!(written_meta.rg_dir, disk_meta.rg_dir);
            assert!(written_meta.block_dir == disk_meta.block_dir);
            assert_eq!(written_meta.hot_bloom_bytes, disk_meta.hot_bloom_bytes);
            assert_eq!(written_meta.hot_dict_bytes, disk_meta.hot_dict_bytes);
            assert_eq!(written_meta.lazy_dir, disk_meta.lazy_dir);
            assert_eq!(written_meta.inline_lazy, disk_meta.inline_lazy);
            assert_eq!(written_meta.hot_tail_start, disk_meta.hot_tail_start);

            for cidx in 0..written_meta.col_dir.len() {
                let wb = written_meta.hot_bloom(cidx).unwrap();
                let db = disk_meta.hot_bloom(cidx).unwrap();
                assert_eq!(wb.is_some(), db.is_some());
                if let (Some(wb), Some(db)) = (wb, db) {
                    for &h in probe_hashes {
                        assert_eq!(wb.contains_any_hash(&[h]), db.contains_any_hash(&[h]));
                    }
                }
            }
        };

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let base4 = |mut v: usize| -> String {
        let mut s = String::with_capacity(8);
        for _ in 0..8 {
            s.push((b'0' + (v & 3) as u8) as char);
            v >>= 2;
        }
        s
    };

    let n = 2_048usize;
    let trace_ids: Vec<[u8; 16]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0] = 0x33;
            b[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            b
        })
        .collect();
    let start_times: Vec<i64> = (0..n).map(|i| 1_000_000 + i as i64 * 100).collect();
    let names: Vec<String> = (0..n)
        .map(|i| {
            let a = base4(i.wrapping_mul(2_654_435_761) >> 16);
            let b = base4(i.wrapping_mul(1_597_334_677) >> 16);
            let c = base4(i);
            format!("worker.op_{c}_svc_{a}_reg_{b}_xyz")
        })
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, trace_ids.clone().into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: start_times,
                        unit: TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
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
        ],
        n,
    )
    .unwrap();

    let mut probe_hashes: Vec<u64> = trace_ids
        .iter()
        .take(16)
        .map(|id| cetra_bloom_hash(id))
        .collect();
    for j in 0..16u64 {
        let mut absent = [0u8; 16];
        absent[0] = 0xEE;
        absent[8..16].copy_from_slice(&j.to_le_bytes());
        probe_hashes.push(cetra_bloom_hash(&absent));
    }

    // 1. L0Fast file.
    {
        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.sort_cols = vec![0, 1];
        let mut bytes = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (_, _stats, written_meta, pack) = writer.finish_with_meta().unwrap();
        assert!(pack.is_none());

        let disk_meta = CetraFileMeta::read_from(&SliceReader::new(bytes), None).unwrap();
        assert_meta_matches(&written_meta, &disk_meta, &probe_hashes);
    }

    // 2. L1Compact file with spilled lazy index (narrow trigram on `name`) inside DEFAULT_TAIL_HINT.
    {
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0, 1];
        opts.narrow_trigram_cols = vec!["name".to_owned()];
        let mut bytes = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (_, _stats, written_meta, _) = writer.finish_with_meta().unwrap();

        assert!(
            written_meta
                .lazy_dir
                .iter()
                .any(|e| e.kind == LazyIndexKind::NarrowTrigram),
            "expected NarrowTrigram lazy index in L1Compact file"
        );
        assert!(
            !written_meta.inline_lazy.is_empty(),
            "expected NarrowTrigram within DEFAULT_TAIL_HINT to be inlined"
        );

        let disk_meta = CetraFileMeta::read_from(&SliceReader::new(bytes), None).unwrap();
        assert_meta_matches(&written_meta, &disk_meta, &probe_hashes);
    }

    // 3. Non-zero start_offset (512 bytes).
    {
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0, 1];
        opts.narrow_trigram_cols = vec!["name".to_owned()];
        let mut buf = vec![0xA5u8; 512];
        let mut cursor = std::io::Cursor::new(&mut buf);
        cursor.set_position(512);
        let mut writer = CetraWriter::new(cursor, Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        let (_, _stats, written_meta, _) = writer.finish_with_meta().unwrap();

        let disk_meta =
            CetraFileMeta::read_from(&SliceReader::new(buf[512..].to_vec()), None).unwrap();
        assert_meta_matches(&written_meta, &disk_meta, &probe_hashes);
    }

    // 4. `prefetch_floor` exclusion boundary: `lazy_data_buf > DEFAULT_TAIL_HINT` (192 KiB) so
    //    an earlier lazy section (spilled large FileDict) lies before `file_len - DEFAULT_TAIL_HINT`
    //    and a later lazy section (NarrowTrigram) lies inside it.
    {
        let boundary_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("big_dict", PhysicalType::Utf8, false),
            FormatField::new("trigram_col", PhysicalType::Utf8, false),
        ])
        .unwrap();

        // 7,500 distinct incompressible 60-byte strings repeated 4x across 30,000 rows:
        // FileDict exceeds DEFAULT_TAIL_HINT (192 KiB) and spills before NarrowTrigram.
        let distinct_count = 7_500usize;
        let rows_count = distinct_count * 4;
        let mut lcg: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut distinct_vals = Vec::with_capacity(distinct_count);
        for _ in 0..distinct_count {
            let mut s = String::with_capacity(60);
            for _ in 0..15 {
                lcg = lcg
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let nibble = ((lcg >> 60) & 0xF) as u8;
                let nibble2 = ((lcg >> 56) & 0xF) as u8;
                let nibble3 = ((lcg >> 52) & 0xF) as u8;
                let nibble4 = ((lcg >> 48) & 0xF) as u8;
                s.push(char::from_digit(u32::from(nibble), 16).unwrap());
                s.push(char::from_digit(u32::from(nibble2), 16).unwrap());
                s.push(char::from_digit(u32::from(nibble3), 16).unwrap());
                s.push(char::from_digit(u32::from(nibble4), 16).unwrap());
            }
            distinct_vals.push(s);
        }
        let dict_col_vals: Vec<&str> = (0..rows_count)
            .map(|i| distinct_vals[i % distinct_count].as_str())
            .collect();
        let trigram_col_vals: Vec<String> = (0..rows_count)
            .map(|i| {
                let a = base4(i.wrapping_mul(2_654_435_761) >> 16);
                let b = base4(i.wrapping_mul(1_597_334_677) >> 16);
                let c = base4(i);
                format!("worker.op_{c}_svc_{a}_reg_{b}_xyz")
            })
            .collect();

        let boundary_batch = DecodedBatch::try_new_all(
            Arc::clone(&boundary_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dict_col_vals).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                trigram_col_vals.iter().map(String::as_str),
                            )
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

        let mut bytes = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&boundary_schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&boundary_batch).unwrap();
        let (_, stats, written_meta, _) = writer.finish_with_meta().unwrap();

        assert!(
            stats.lazy_index_bytes > u64::from(DEFAULT_TAIL_HINT),
            "expected lazy_data_buf ({} B) > DEFAULT_TAIL_HINT ({DEFAULT_TAIL_HINT} B)",
            stats.lazy_index_bytes
        );
        let prefetch_floor = written_meta
            .file_len
            .saturating_sub(u64::from(DEFAULT_TAIL_HINT));
        let dict_idx = written_meta
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::Dict)
            .expect("expected spilled Dict lazy entry");
        let trigram_idx = written_meta
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::NarrowTrigram)
            .expect("expected NarrowTrigram lazy entry");
        assert!(
            written_meta.lazy_dir[dict_idx].offset < prefetch_floor,
            "expected Dict entry at {} to precede prefetch_floor {prefetch_floor}",
            written_meta.lazy_dir[dict_idx].offset
        );
        assert!(
            written_meta.lazy_dir[trigram_idx].offset >= prefetch_floor,
            "expected NarrowTrigram entry at {} to lie inside prefetch_floor {prefetch_floor}",
            written_meta.lazy_dir[trigram_idx].offset
        );
        assert!(!written_meta.inline_lazy.contains_key(&dict_idx));
        assert!(written_meta.inline_lazy.contains_key(&trigram_idx));

        let disk_meta = CetraFileMeta::read_from(&SliceReader::new(bytes), None).unwrap();
        assert_meta_matches(&written_meta, &disk_meta, &[]);
    }
}

#[test]
fn shredded_map_subcolumn_mini_blocks_are_contiguous_and_multithread_bit_exact() {
    use std::collections::HashMap;

    use crate::format::BLOCK_FRAME_HEADER_LEN;
    use crate::io::{RangeReader, SimulatedS3Config, SimulatedS3Reader};
    use crate::reader::MapReadMode;

    let schema = FormatSchema::try_new_arc(vec![FormatField::new(
        "attrs",
        PhysicalType::map_utf8(),
        false,
    )])
    .unwrap();

    let n = 24_576usize;
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut keys: Vec<&str> = Vec::with_capacity(n * 4 + 128);
    let mut val_storage: Vec<String> = Vec::with_capacity(n * 4 + 128);

    for i in 0..n {
        // Mix non-trivial varied strings across 4 promoted keys (`k0..k3`) plus a rare
        // residual key (`rare_r`), keeping keys sorted per row and unique per row so
        // `residual_count == 0` for `k0..k3`.
        let mix = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        if !i.is_multiple_of(5) {
            keys.push("k0");
            val_storage.push(format!("v0-{:05}-{:08x}", i % 512, (mix >> 16) as u32));
        }
        keys.push("k1");
        val_storage.push(format!(
            "v1-{:05}-{:016x}-padding-payload-to-exceed-tail-hint",
            i, mix
        ));
        keys.push("k2");
        val_storage.push(format!(
            "v2-{:05}-{:016x}-padding-payload-to-exceed-tail-hint",
            i,
            mix.rotate_left(17)
        ));
        keys.push("k3");
        val_storage.push(format!(
            "v3-{:05}-{:016x}-padding-payload-to-exceed-tail-hint",
            i,
            mix.rotate_left(33)
        ));
        if i.is_multiple_of(250) {
            keys.push("rare_r");
            val_storage.push(format!("res-{i}"));
        }
        offsets.push(keys.len() as u32);
    }

    let map_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::MapUtf8(Box::new(
                MapUtf8Buffer::try_new(
                    offsets,
                    RawUtf8Buffer::try_from_slices(keys).unwrap(),
                    RawUtf8Buffer::try_from_slices(val_storage.iter().map(String::as_str)).unwrap(),
                    None,
                )
                .unwrap(),
            )),
            None,
        )
        .unwrap(),
    );
    let batch = DecodedBatch::try_new_all(Arc::clone(&schema), vec![map_col], n).unwrap();

    let write_with_threads = |threads: usize| -> Vec<u8> {
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.write_threads = threads;
        let mut out = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut out),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        out
    };

    let bytes_1t = write_with_threads(1);
    let bytes_4t = write_with_threads(4);
    assert_eq!(
        bytes_1t, bytes_4t,
        "L1Compact ShreddedMap output must be bit-exact between 1T and 4T"
    );

    let s3 = Arc::new(
        SimulatedS3Reader::new(
            Arc::new(SliceReader::new(bytes_4t)),
            SimulatedS3Config::default().with_direct_mode(0),
        )
        .with_remote_hint(true),
    );
    let reader = CetraReader::open(Arc::clone(&s3) as Arc<dyn RangeReader>, None).unwrap();
    reader.verify_full().unwrap();

    let meta = reader.meta();
    assert_eq!(meta.rg_dir.len(), 1);
    assert_eq!(meta.schema_meta.shredded_maps.len(), 1);
    let sm = &meta.schema_meta.shredded_maps[0];
    assert_eq!(sm.keys.len(), 4);

    for key_entry in &sm.keys {
        assert_eq!(key_entry.residual_count, 0);
        let sub_pidx = key_entry.sub_col_idx as usize;
        let blocks: Vec<_> = meta
            .rg_blocks(sub_pidx, 0)
            .iter()
            .filter(|b| b.stored_len > 0)
            .collect();
        assert!(
            blocks.len() >= 3,
            "expected >= 3 non-empty mini-blocks for key {}, got {}",
            key_entry.key,
            blocks.len()
        );
        for pair in blocks.windows(2) {
            let expected_next =
                pair[0].offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(pair[0].stored_len);
            assert_eq!(
                pair[1].offset, expected_next,
                "sub-column {} ({}) mini-blocks must be strictly contiguous",
                sub_pidx, key_entry.key
            );
        }
    }

    let k0_entry = sm
        .keys
        .iter()
        .find(|k| k.key == "k0")
        .expect("k0 must be promoted");
    let expected_k0_bytes: u64 = meta
        .rg_blocks(k0_entry.sub_col_idx as usize, 0)
        .iter()
        .filter(|b| b.stored_len > 0)
        .map(|b| BLOCK_FRAME_HEADER_LEN as u64 + u64::from(b.stored_len))
        .sum();

    s3.reset_counters();
    let scanned = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            map_projections: HashMap::from([(
                "attrs".to_owned(),
                MapReadMode::Keys(vec!["k0".to_owned()]),
            )]),
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        s3.counters().gets,
        1,
        "all contiguous mini-blocks of k0 must be fetched in 1 single coalesced GET"
    );
    assert_eq!(
        s3.counters().bytes_from_s3,
        expected_k0_bytes,
        "single coalesced GET must read only k0's contiguous blocks with zero gap"
    );

    let scanned_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(scanned_rows, n);
    let mut row_idx = 0usize;
    for b in &scanned {
        let flat_col = b.column(0).unwrap().materialize().unwrap();
        for r in 0..b.num_rows() {
            let ScalarValue::Map(m) = flat_col.get_scalar(r).unwrap() else {
                panic!("expected Map scalar at row {row_idx}");
            };
            if row_idx.is_multiple_of(5) {
                assert!(m.entries.is_empty(), "row {row_idx} should not have k0");
            } else {
                let mix = (row_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let expected_val = format!("v0-{:05}-{:08x}", row_idx % 512, (mix >> 16) as u32);
                assert_eq!(
                    m.entries,
                    vec![(
                        ScalarValue::Utf8("k0".to_owned()),
                        ScalarValue::Utf8(expected_val),
                    )],
                    "row {row_idx} k0 value mismatch"
                );
            }
            row_idx += 1;
        }
    }
    assert_eq!(row_idx, n);
}

#[test]
fn hot_tail_soa_zstd_shrinks_wide_file_and_populates_l0_dir_len_and_pack_mask() {
    use crate::format::{FLAG_HOT_TAIL_LZ4, FLAG_HOT_TAIL_ZSTD, encode_block_dir_soa};

    // 1. Wide L1Compact file (200 columns, 4 RGs): Zstd Hot Tail < 50% of uncompressed dir, 1T == 4T.
    {
        let num_cols = 200usize;
        let fields: Vec<FormatField> = (0..num_cols)
            .map(|c| FormatField::new(format!("c{c:03}"), PhysicalType::Int64, true))
            .collect();
        let schema = FormatSchema::try_new_arc(fields).unwrap();

        let rg_size = 1024usize;
        let mb_size = 256usize;
        let total_rows = rg_size * 4;
        let cols: Vec<DecodedColumn> = (0..num_cols)
            .map(|c| {
                let vals: Vec<i64> = (0..total_rows)
                    .map(|r| (r as i64).wrapping_mul(17) + c as i64)
                    .collect();
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vals), None).unwrap(),
                )
            })
            .collect();
        let batch = DecodedBatch::try_new_all(Arc::clone(&schema), cols, total_rows).unwrap();

        let write_wide = |threads: usize| -> Vec<u8> {
            let mut opts = WriteOptions::new(WriteProfile::L1Compact);
            opts.row_group_size = rg_size;
            opts.mini_block_size = mb_size;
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

        let bytes_1t = write_wide(1);
        let bytes_4t = write_wide(4);
        assert_eq!(
            bytes_1t, bytes_4t,
            "1T vs 4T wide L1Compact must be bit-exact"
        );

        let reader = CetraReader::open(Arc::new(SliceReader::new(bytes_1t)), None).unwrap();
        let meta = reader.meta();
        let ps = meta.postscript;
        assert_eq!(meta.rg_dir.len(), 4);
        #[cfg(not(miri))]
        assert_ne!(ps.flags & FLAG_HOT_TAIL_ZSTD, 0);
        #[cfg(miri)]
        assert_ne!(ps.flags & FLAG_HOT_TAIL_LZ4, 0);

        let raw_block_dir_len = encode_block_dir_soa(&meta.block_dir).unwrap().len();
        assert!(
            (ps.hot_tail_len as usize) * 2 < ps.hot_tail_raw_len as usize,
            "compressed hot_tail_len {} must be < 50% of raw_len {}",
            ps.hot_tail_len,
            ps.hot_tail_raw_len
        );
        assert!(
            (ps.hot_tail_len as usize) * 2 < raw_block_dir_len,
            "compressed hot_tail_len {} must be < 50% of uncompressed SoA block_dir {}",
            ps.hot_tail_len,
            raw_block_dir_len
        );
    }

    // 2. L0Fast with ExternalPayload: FLAG_HOT_TAIL_LZ4 set and exact rg.l0_dir_len == 16 + F*16 + C*12.
    {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("payload", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let n = 64usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let payloads: Vec<String> = (0..n)
            .map(|i| format!("l0_payload_{i:03}_{}", "z".repeat(400)))
            .collect();
        let refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.payload_cols = vec!["payload".to_owned()];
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

        let reader = CetraReader::open(Arc::new(SliceReader::new(buf.clone())), None).unwrap();
        let meta = reader.meta();
        assert_ne!(meta.postscript.flags & FLAG_HOT_TAIL_LZ4, 0);
        let rg = &meta.rg_dir[0];
        assert!(rg.l0_payload_len > 0);
        let off = rg.l0_payload_offset as usize;
        assert_eq!(&buf[off..off + 4], L0_PAYLOAD_DIR_MAGIC);
        let frames = u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap());
        let chunks = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        assert_eq!(rg.l0_dir_len, 16 + frames * 16 + chunks * 12);
        assert_eq!(rg.pack_mask, 0);
    }

    // 3. Multi-RG pack_mask (pack 0 in RG 0, pack 1 in RG 1), nested List<Struct> pack_mask,
    //    and synthetic pack_idx = 70 bit-63 overflow sentinel.
    {
        let msg_fields = vec![FormatField::new("content", PhysicalType::Utf8, true)];
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
            FormatField::new(
                "messages",
                PhysicalType::List(Box::new(PhysicalType::Struct(msg_fields.clone()))),
                true,
            ),
        ])
        .unwrap();

        let rg_size = 16usize;
        let total_rows = rg_size * 2;
        let ids: Vec<i64> = (0..total_rows as i64).collect();
        let dummy_strs = vec!["x"; total_rows];
        let msg_contents = vec!["m"; total_rows];
        let list_offsets: Vec<u32> = (0..=total_rows as u32).collect();

        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dummy_strs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::List(Box::new(DecodedList {
                            item_type: PhysicalType::Struct(msg_fields.clone()),
                            offsets: list_offsets,
                            values: Box::new(DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Struct(Box::new(DecodedStruct {
                                        fields: msg_fields,
                                        columns: vec![DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8(
                                                    Utf8Buffer::try_from_slices(msg_contents)
                                                        .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        )],
                                        row_count: total_rows,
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
            total_rows,
        )
        .unwrap();

        let pack_ids: Vec<[u8; 16]> = (0..72u8).map(|i| [i + 1; 16]).collect();
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.row_group_size = rg_size;
        opts.mini_block_size = 8;
        opts.payload_cols = vec!["body".to_owned(), "messages.content".to_owned()];

        let mut buf = Vec::new();
        let mut w = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts.clone(),
            None::<ChunkPackBuilder>,
        )
        .unwrap();
        w.set_pack_ids(pack_ids[..2].to_vec());
        // Physical col 1 is `body`; physical col 3 is `messages.content` (col 2 is `messages`).
        let mut body_refs = Vec::with_capacity(total_rows);
        let mut nested_refs = Vec::with_capacity(total_rows);
        for r in 0..total_rows {
            if r < rg_size {
                body_refs.push(PayloadRefRow::Chunks(vec![(0, r as u32)]));
                nested_refs.push(PayloadRefRow::Chunks(vec![(0, (100 + r) as u32)]));
            } else {
                body_refs.push(PayloadRefRow::Chunks(vec![(1, r as u32)]));
                nested_refs.push(PayloadRefRow::Chunks(vec![(1, (100 + r) as u32)]));
            }
        }
        let mut prechunked = HashMap::new();
        prechunked.insert(1usize, body_refs);
        prechunked.insert(3usize, nested_refs);
        w.write_batch_with_prechunked_refs(&batch, &prechunked, None)
            .unwrap();
        w.finish().unwrap();

        let reader = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
        let meta = reader.meta();
        assert_eq!(meta.rg_dir.len(), 2);
        assert_eq!(meta.rg_dir[0].pack_mask, 1);
        assert_eq!(meta.rg_dir[1].pack_mask, 2);
        assert!(meta.rg_dir[0].may_ref_pack(0));
        assert!(!meta.rg_dir[0].may_ref_pack(1));
        assert!(!meta.rg_dir[1].may_ref_pack(0));
        assert!(meta.rg_dir[1].may_ref_pack(1));

        // Nested-only List<Struct> external pack_mask check (without top-level `body` refs) + pack_idx 70 overflow sentinel.
        let mut buf_nested = Vec::new();
        let mut wn = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(&mut buf_nested),
            Arc::clone(&schema),
            opts,
            None::<ChunkPackBuilder>,
        )
        .unwrap();
        wn.set_pack_ids(pack_ids);
        let mut nested_only_refs = Vec::with_capacity(total_rows);
        for r in 0..total_rows {
            if r < rg_size {
                nested_only_refs.push(PayloadRefRow::Chunks(vec![(2, r as u32)]));
            } else {
                nested_only_refs.push(PayloadRefRow::Chunks(vec![(70, r as u32)]));
            }
        }
        let mut prechunked_nested = HashMap::new();
        prechunked_nested.insert(3usize, nested_only_refs);
        wn.write_batch_with_prechunked_refs(&batch, &prechunked_nested, None)
            .unwrap();
        wn.finish().unwrap();

        let reader_nested =
            CetraReader::open(Arc::new(SliceReader::new(buf_nested)), None).unwrap();
        let meta_nested = reader_nested.meta();
        assert_eq!(meta_nested.rg_dir[0].pack_mask, 1u64 << 2);
        assert_eq!(meta_nested.rg_dir[1].pack_mask, 1u64 << 63);
        assert!(meta_nested.rg_dir[0].may_ref_pack(2));
        assert!(!meta_nested.rg_dir[0].may_ref_pack(70));
        assert!(meta_nested.rg_dir[1].may_ref_pack(70));
        assert!(!meta_nested.rg_dir[1].may_ref_pack(2));
    }
}

#[test]
fn owned_pack_emits_external_pack_hint_while_borrowed_and_empty_omit_it() {
    use crate::format::{FLAG_HAS_PACK_HINTS, MAX_PACK_HINT_BLOOM_BYTES};

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let make_batch = |body_val: &str| {
        DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20, 30, 40]), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices([
                                body_val,
                                &format!("{body_val}-row1"),
                                &format!("{body_val}-row2"),
                                &format!("{body_val}-row3"),
                            ])
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            4,
        )
        .unwrap()
    };

    let big_payload = "hinted-external-payload-".repeat(200);
    let big_batch = make_batch(&big_payload);
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_mode = PackMode::External;
    opts.payload_cols = vec!["body".to_owned()];

    // 1. 1:1 owned external pack emits FLAG_HAS_PACK_HINTS and exact ExternalPackHint.
    let owned_pack_id = [0x31u8; 16];
    let owned_pb = ChunkPackBuilder::new_streaming(
        owned_pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 2 * 1024,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut owned_writer = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts.clone(),
        Some(owned_pb),
    )
    .unwrap();
    owned_writer.write_batch(&big_batch).unwrap();
    let (cetra_cur, _wstats, meta, pack_opt) = owned_writer.finish_with_meta().unwrap();
    let (pack_cur, pstats) = pack_opt.unwrap();
    let pack_bytes = pack_cur.into_inner();
    let cetra_bytes = cetra_cur.into_inner();

    assert_ne!(meta.postscript.flags & FLAG_HAS_PACK_HINTS, 0);
    let hint = meta
        .pack_hint(owned_pack_id)
        .expect("owned 1:1 pack must emit ExternalPackHint");
    assert_eq!(hint.file_len, pstats.total_bytes);
    assert_eq!(hint.file_len, pack_bytes.len() as u64);
    assert_eq!(hint.toc_stored_len, pstats.toc_stored_bytes);
    assert_eq!(hint.chunk_count, pstats.chunk_count);
    assert_eq!(hint.ts03_off, pstats.trigram_section_off);
    assert_eq!(hint.ts03_len, pstats.trigram_section_bytes);
    assert_eq!(hint.dict_off, pstats.dict_section_off);
    assert_eq!(hint.dict_len, pstats.dict_section_bytes);
    assert_eq!(hint.has_edges, pstats.edge_table_bytes > 0);
    let bloom = hint
        .compact_trigram_bloom
        .as_ref()
        .expect("owned pack hint must carry compact trigram bloom");
    assert!(bloom.as_bytes().len() <= MAX_PACK_HINT_BLOOM_BYTES);

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(owned_pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(cetra_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    assert_ne!(reader.meta().postscript.flags & FLAG_HAS_PACK_HINTS, 0);
    assert_eq!(reader.meta().pack_hint(owned_pack_id), Some(hint));
    reader.verify_full().unwrap();

    // 2. 0-chunk owned pack returns None and omits FLAG_HAS_PACK_HINTS.
    let inline_batch = make_batch("short");
    let empty_pb = ChunkPackBuilder::new_streaming(
        [0x32u8; 16],
        PackWriteOptions::default(),
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut empty_writer = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts.clone(),
        Some(empty_pb),
    )
    .unwrap();
    empty_writer.write_batch(&inline_batch).unwrap();
    let (empty_cur, _empty_stats, empty_meta, empty_pack) =
        empty_writer.finish_with_meta().unwrap();
    assert!(empty_pack.is_none());
    assert_eq!(empty_meta.postscript.flags & FLAG_HAS_PACK_HINTS, 0);
    assert!(empty_meta.schema_meta.pack_hints.is_empty());
    assert!(empty_meta.pack_hint([0x32u8; 16]).is_none());
    let empty_reader =
        CetraReader::open(Arc::new(SliceReader::new(empty_cur.into_inner())), None).unwrap();
    empty_reader.verify_full().unwrap();

    // 3. Borrowed external pack (N:1) omits FLAG_HAS_PACK_HINTS and leaves pack_hints empty.
    let borrowed_pack_id = [0x33u8; 16];
    let mut borrowed_pb = ChunkPackBuilder::new(borrowed_pack_id, PackWriteOptions::default());
    let mut borrowed_opts = opts;
    borrowed_opts.pack_id = Some(borrowed_pack_id);
    let mut borrowed_writer = CetraWriter::new(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        borrowed_opts,
        Some(&mut borrowed_pb),
    )
    .unwrap();
    borrowed_writer.write_batch(&big_batch).unwrap();
    let (borrowed_cur, _bstats, borrowed_meta, borrowed_owned) =
        borrowed_writer.finish_with_meta().unwrap();
    assert!(borrowed_owned.is_none());
    assert_eq!(borrowed_meta.postscript.flags & FLAG_HAS_PACK_HINTS, 0);
    assert!(borrowed_meta.schema_meta.pack_hints.is_empty());
    assert!(borrowed_meta.pack_hint(borrowed_pack_id).is_none());
    let mut borrowed_pack_bytes = Vec::new();
    borrowed_pb.finish(&mut borrowed_pack_bytes).unwrap();
    let mut b_resolver = InMemoryPackResolver::new();
    b_resolver
        .insert_bytes(borrowed_pack_id, borrowed_pack_bytes)
        .unwrap();
    let b_reader = CetraReader::open(
        Arc::new(SliceReader::new(borrowed_cur.into_inner())),
        Some(Arc::new(b_resolver)),
    )
    .unwrap();
    b_reader.verify_full().unwrap();
}

#[test]
fn writer_owned_pack_inlines_small_unindexed_toc_and_respects_caps() {
    use crate::format::{MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES, MAX_PACK_HINT_INLINE_TOC_BYTES};
    use crate::payload::posting::PackPostingGranularity;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Utf8, false),
        FormatField::new("body", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let make_batch = |n_rows: usize, payload_len: usize, prefix: &str| {
        let ids: Vec<String> = (0..n_rows).map(|i| format!("{prefix}-id-{i:06}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let pad = "p".repeat(payload_len);
        let bodies: Vec<String> = (0..n_rows)
            .map(|i| format!("{prefix}-row-{i:06}-{pad}"))
            .collect();
        let body_refs: Vec<&str> = bodies.iter().map(String::as_str).collect();
        DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(id_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(body_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap()
    };

    let unindexed_pack_opts = PackWriteOptions {
        enable_trigram_skip: false,
        target_frame_raw_bytes: 1024,
        ..PackWriteOptions::default()
    };

    // (a) Unindexed owned pack (enable_trigram_skip: false, no dict, TOC <= 32 KiB)
    // emits hint.inline_toc.is_some(), hot_tail_len <= 160 KiB, and memory_bytes() reflects it.
    let small_batch = make_batch(8, 1_500, "small");
    let pack_id_a = [0x51u8; 16];
    let mut opts_a = WriteOptions::new(WriteProfile::L1Compact);
    opts_a.pack_mode = PackMode::External;
    opts_a.payload_cols = vec!["body".to_owned()];
    let pb_a = ChunkPackBuilder::new_streaming(
        pack_id_a,
        unindexed_pack_opts,
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_a = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_a.clone(),
        Some(pb_a),
    )
    .unwrap();
    writer_a.write_batch(&small_batch).unwrap();
    let (cur_a, wstats_a, mut meta_a, pack_opt_a) = writer_a.finish_with_meta().unwrap();
    let (pack_cur_a, pstats_a) = pack_opt_a.unwrap();
    assert_eq!(pstats_a.trigram_section_bytes, 0);
    assert_eq!(pstats_a.dict_section_bytes, 0);
    let inline_toc_a = pstats_a
        .inline_toc
        .as_ref()
        .expect("unindexed small pack must produce PackWriteStats::inline_toc");
    assert!(inline_toc_a.len() <= MAX_PACK_HINT_INLINE_TOC_BYTES);
    assert!(wstats_a.hot_tail_bytes as usize <= MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES);
    let hint_a = meta_a
        .pack_hint(pack_id_a)
        .expect("owned pack must emit ExternalPackHint")
        .clone();
    assert_eq!(hint_a.inline_toc.as_ref(), Some(inline_toc_a));

    let mem_with_inline = meta_a.memory_bytes();
    meta_a.schema_meta.pack_hints[0].inline_toc = None;
    let mem_without_inline = meta_a.memory_bytes();
    assert_eq!(mem_with_inline, mem_without_inline + inline_toc_a.len());

    let mut resolver_a = InMemoryPackResolver::new();
    resolver_a
        .insert_bytes(pack_id_a, pack_cur_a.into_inner())
        .unwrap();
    let reader_a = CetraReader::open(
        Arc::new(SliceReader::new(cur_a.into_inner())),
        Some(Arc::new(resolver_a)),
    )
    .unwrap();
    assert_eq!(reader_a.meta().pack_hint(pack_id_a), Some(&hint_a));
    reader_a.verify_full().unwrap();

    // (b) Indexed owned pack (ts03_len > 0) emits hint.inline_toc.is_none().
    let pack_id_b = [0x52u8; 16];
    let pb_b = ChunkPackBuilder::new_streaming(
        pack_id_b,
        PackWriteOptions {
            enable_trigram_skip: true,
            target_frame_raw_bytes: 1024,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_b = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_a.clone(),
        Some(pb_b),
    )
    .unwrap();
    writer_b.write_batch(&small_batch).unwrap();
    let (_cur_b, _wstats_b, meta_b, pack_opt_b) = writer_b.finish_with_meta().unwrap();
    let (_pack_cur_b, pstats_b) = pack_opt_b.unwrap();
    assert!(pstats_b.trigram_section_bytes > 0);
    assert!(pstats_b.inline_toc.is_none());
    assert!(
        meta_b
            .pack_hint(pack_id_b)
            .expect("indexed pack emits hint")
            .inline_toc
            .is_none()
    );

    // (c1) Unindexed owned pack with toc_stored_bytes > MAX_PACK_HINT_INLINE_TOC_BYTES
    // sets pstats.inline_toc.is_none() and hint.inline_toc.is_none().
    let many_chunks_batch = make_batch(2_400, 1_100, "bigtoc");
    let pack_id_c1 = [0x53u8; 16];
    let pb_c1 = ChunkPackBuilder::new_streaming(
        pack_id_c1,
        PackWriteOptions {
            codec: Codec::Lz4,
            enable_trigram_skip: false,
            compress_toc_lz4: false,
            target_frame_raw_bytes: 1,
            posting_granularity: PackPostingGranularity::Frame,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_c1 = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_a,
        Some(pb_c1),
    )
    .unwrap();
    writer_c1.write_batch(&many_chunks_batch).unwrap();
    let (cur_c1, _wstats_c1, meta_c1, pack_opt_c1) = writer_c1.finish_with_meta().unwrap();
    let (pack_cur_c1, pstats_c1) = pack_opt_c1.unwrap();
    assert_eq!(pstats_c1.trigram_section_bytes, 0);
    assert_eq!(pstats_c1.dict_section_bytes, 0);
    assert!(pstats_c1.toc_stored_bytes as usize > MAX_PACK_HINT_INLINE_TOC_BYTES);
    assert!(pstats_c1.inline_toc.is_none());
    assert!(meta_c1.pack_hint(pack_id_c1).unwrap().inline_toc.is_none());
    let mut resolver_c1 = InMemoryPackResolver::new();
    resolver_c1
        .insert_bytes(pack_id_c1, pack_cur_c1.into_inner())
        .unwrap();
    let reader_c1 = CetraReader::open(
        Arc::new(SliceReader::new(cur_c1.into_inner())),
        Some(Arc::new(resolver_c1)),
    )
    .unwrap();
    reader_c1.verify_full().unwrap();

    // (c2) Unindexed owned pack with pstats.inline_toc.is_some() written into a .cetra file
    // whose baseline hot_tail_len + toc > MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES (160 KiB):
    // both the upfront estimate rejection and the tight Pass-2 prev_hints rollback branch.
    let mut opts_c2 = WriteOptions::new(WriteProfile::L1Compact);
    opts_c2.pack_mode = PackMode::External;
    opts_c2.payload_cols = vec!["body".to_owned()];
    opts_c2.compress_hot_tail_lz4 = false;
    opts_c2.bloom_cols = vec!["id".to_owned()];
    opts_c2.hot_bloom_col = Some("id".to_owned());
    opts_c2.arrow_schema_ipc = Some(vec![0x5Au8; 158 * 1024]);

    let pack_id_c2 = [0x54u8; 16];
    let c2_batch = make_batch(320, 1_100, "cap160k");
    let pb_c2 = ChunkPackBuilder::new_streaming(
        pack_id_c2,
        PackWriteOptions {
            codec: Codec::Lz4,
            enable_trigram_skip: false,
            compress_toc_lz4: false,
            target_frame_raw_bytes: 1,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_c2 = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_c2.clone(),
        Some(pb_c2),
    )
    .unwrap();
    writer_c2.write_batch(&c2_batch).unwrap();
    let (cur_c2, wstats_c2, meta_c2, pack_opt_c2) = writer_c2.finish_with_meta().unwrap();
    let (pack_cur_c2, pstats_c2) = pack_opt_c2.unwrap();
    let toc_len_c2 = pstats_c2
        .inline_toc
        .as_ref()
        .expect("c2 pack itself has inline_toc <= 32 KiB")
        .len();
    assert!(toc_len_c2 <= MAX_PACK_HINT_INLINE_TOC_BYTES);
    assert!(wstats_c2.hot_tail_bytes as usize + toc_len_c2 > MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES);
    assert!(meta_c2.postscript.hot_bloom_len > 0);
    assert!(meta_c2.pack_hint(pack_id_c2).unwrap().inline_toc.is_none());
    let mut resolver_c2 = InMemoryPackResolver::new();
    resolver_c2
        .insert_bytes(pack_id_c2, pack_cur_c2.into_inner())
        .unwrap();
    let reader_c2 = CetraReader::open(
        Arc::new(SliceReader::new(cur_c2.into_inner())),
        Some(Arc::new(resolver_c2)),
    )
    .unwrap();
    reader_c2.verify_full().unwrap();

    // Tight boundary case: baseline.hot_tail_len + inline_toc_bytes == 160 KiB - 2 (passes
    // fits_est_compressed), while with_inline.hot_tail_len == 160 KiB + 2 (includes 4-byte
    // inline_toc length prefix) > 160 KiB, exercising the Pass-2 prev_hints rollback directly.
    let probe_ipc_len = 1024usize;
    let mut opts_probe = opts_c2.clone();
    opts_probe.arrow_schema_ipc = Some(vec![0x5Au8; probe_ipc_len]);
    let pb_probe = ChunkPackBuilder::new_streaming(
        pack_id_c2,
        PackWriteOptions {
            codec: Codec::Lz4,
            enable_trigram_skip: false,
            compress_toc_lz4: false,
            target_frame_raw_bytes: 1,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_probe = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_probe,
        Some(pb_probe),
    )
    .unwrap();
    writer_probe.write_batch(&c2_batch).unwrap();
    let (_cur_p, wstats_p, meta_p, pack_opt_p) = writer_probe.finish_with_meta().unwrap();
    let (_pack_cur_p, pstats_p) = pack_opt_p.unwrap();
    assert!(meta_p.pack_hint(pack_id_c2).unwrap().inline_toc.is_some());
    let baseline_p =
        (wstats_p.hot_tail_bytes as usize) - 4 - pstats_p.inline_toc.as_ref().unwrap().len();
    let exact_ipc_len =
        probe_ipc_len + (MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES - baseline_p - toc_len_c2 - 2);
    let mut opts_boundary = opts_c2;
    opts_boundary.arrow_schema_ipc = Some(vec![0x5Au8; exact_ipc_len]);
    let pb_boundary = ChunkPackBuilder::new_streaming(
        pack_id_c2,
        PackWriteOptions {
            codec: Codec::Lz4,
            enable_trigram_skip: false,
            compress_toc_lz4: false,
            target_frame_raw_bytes: 1,
            ..PackWriteOptions::default()
        },
        std::io::Cursor::new(Vec::new()),
    )
    .unwrap();
    let mut writer_boundary = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts_boundary,
        Some(pb_boundary),
    )
    .unwrap();
    writer_boundary.write_batch(&c2_batch).unwrap();
    let (cur_bd, wstats_bd, meta_bd, pack_opt_bd) = writer_boundary.finish_with_meta().unwrap();
    let (pack_cur_bd, pstats_bd) = pack_opt_bd.unwrap();
    assert_eq!(pstats_bd.inline_toc.as_ref().unwrap().len(), toc_len_c2);
    assert_eq!(
        wstats_bd.hot_tail_bytes as usize + toc_len_c2,
        MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES - 2
    );
    assert!(meta_bd.postscript.hot_bloom_len > 0);
    assert!(meta_bd.pack_hint(pack_id_c2).unwrap().inline_toc.is_none());
    let mut resolver_bd = InMemoryPackResolver::new();
    resolver_bd
        .insert_bytes(pack_id_c2, pack_cur_bd.into_inner())
        .unwrap();
    let reader_bd = CetraReader::open(
        Arc::new(SliceReader::new(cur_bd.into_inner())),
        Some(Arc::new(resolver_bd)),
    )
    .unwrap();
    reader_bd.verify_full().unwrap();
}
