//! Fuzz entry point for `cetra-format` `.cetra`, `.ctpk`, and paired/low-level decoders.
//! Must never panic, unwrap, or OOM on arbitrary untrusted bytes.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;

use crate::bitmap::Bitmap;
use crate::codec::dict::FileDict;
use crate::codec::{
    ZonePred, ZoneValue, decode_mini_block, decode_mini_block_selected, decode_mini_block_take,
};
use crate::format::{
    BlockEntry, Codec, Encoding, KNOWN_BLOCK_FLAGS, KNOWN_FILE_FLAGS, MAX_BATCH_DECODED_BYTES,
    MAX_BLOCK_RAW_BYTES, MAX_FRAME_RAW_BYTES, PackDecoderDict, decode_schema,
    decode_schema_with_flags, read_framed_block_cow, read_framed_pack_frame_with_dict,
};
use crate::gdpr::{GdprFileInput, gdpr_rewrite_day};
use crate::io::{RangeReader, SliceReader};
use crate::payload::chunker::chunk_payload;
use crate::payload::pack::ChunkPackReader;
use crate::payload::search::search_pack_chunks;
use crate::payload::{decode_payload_refs, decode_payload_refs_flat};
use crate::reader::{
    CetraFileMeta, CetraReader, CoalesceMode, IdLookup, InMemoryPackResolver, PackResolver,
    Predicate, ScanRequest, SubstringQuery, TimeRange,
};
use crate::simd::bitpack::{
    delta_decode_i64, delta_decode_i64_indices, unpack_u32, unpack_u32_at, unpack_u32_indices,
    unpack_u64, unpack_u64_at, unpack_u64_indices,
};
use crate::simd::bloom::{BloomIndex, Sbbf};
use crate::simd::filter::{FilterOp, filter_f64, filter_i64, filter_i64_between, filter_u32};
use crate::simd::trigram::{TrigramBloom, ascii_lowercase_into, extract_trigram_hashes};
use crate::types::{FormatField, PhysicalType, TimeUnit};

const MAX_FUZZ_PACK_CHUNKS_TO_READ: usize = 32;
const MAX_FUZZ_PACK_FRAMES_TO_READ: usize = 4;

/// Exercises all untrusted `cetra-format` parsing, scanning, search, GDPR rewrite,
/// and low-level decoder paths on arbitrary bytes `data`.
pub fn fuzz_cetra_file(data: &[u8]) {
    // 1. Low-level decoders directly.
    let _ = decode_schema(data);
    if data.len() >= 2 {
        let flags = u16::from_le_bytes([data[0], data[1]]) & KNOWN_FILE_FLAGS;
        let _ = decode_schema_with_flags(&data[2..], flags);
    }
    let _ = Sbbf::from_bytes(data);
    let _ = BloomIndex::from_bytes(data);
    let _ = FileDict::decode(data, false);
    let _ = FileDict::decode(data, true);
    let _ = read_framed_block_cow(data, MAX_BLOCK_RAW_BYTES);
    let _ = read_framed_pack_frame_with_dict(data, MAX_FRAME_RAW_BYTES, None);
    if let Ok(dict) = PackDecoderDict::new(data) {
        let _ = read_framed_pack_frame_with_dict(data, MAX_FRAME_RAW_BYTES, Some(&dict));
    }

    exercise_direct_mini_block_decoders(data);
    exercise_direct_simd_kernels(data);

    let row_count_hint = if data.len() >= 2 {
        u16::from_le_bytes([data[0], data[1]]) as usize
    } else {
        data.len()
    };
    let payload_slice = if data.len() >= 2 { &data[2..] } else { data };
    let _ = decode_payload_refs(payload_slice, row_count_hint, MAX_BATCH_DECODED_BYTES);
    let _ = decode_payload_refs(data, 4, MAX_BATCH_DECODED_BYTES);
    let _ = decode_payload_refs_flat(payload_slice, row_count_hint, MAX_BATCH_DECODED_BYTES);
    let _ = decode_payload_refs_flat(data, 4, MAX_BATCH_DECODED_BYTES);

    let mut chunks = Vec::new();
    chunk_payload(data, &mut chunks);

    // 2. Standalone `.cetra` path (default tail hint + small 64-byte tail hint).
    exercise_standalone_statam(data);

    // 3. Standalone `.ctpk` pack path.
    exercise_standalone_pack(data);

    // 4. Paired `.cetra` + `.ctpk` path via length-prefixed split (or modulo fallback).
    if data.len() >= 8 {
        let len_a = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let len_b = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
        let exact_fit = 8usize
            .checked_add(len_a)
            .and_then(|end_a| end_a.checked_add(len_b))
            .is_some_and(|total| total <= data.len());
        if exact_fit {
            let statam_bytes = &data[8..8 + len_a];
            let pack_bytes = &data[8 + len_a..8 + len_a + len_b];
            exercise_paired(statam_bytes, pack_bytes);
        } else if data.len() > 8 {
            let body = &data[8..];
            let split = len_a % body.len();
            exercise_paired(&body[..split], &body[split..]);
        }
    }
}

fn exercise_direct_mini_block_decoders(data: &[u8]) {
    if data.len() < 8 {
        return;
    }
    let dt = match data[0] % 32 {
        0 => PhysicalType::Null,
        1 => PhysicalType::Bool,
        2 => PhysicalType::Int8,
        3 => PhysicalType::Int16,
        4 => PhysicalType::Int32,
        5 => PhysicalType::Int64,
        6 => PhysicalType::UInt8,
        7 => PhysicalType::UInt16,
        8 => PhysicalType::UInt32,
        9 => PhysicalType::UInt64,
        10 => PhysicalType::Float16,
        11 => PhysicalType::Float32,
        12 => PhysicalType::Float64,
        13 => PhysicalType::Decimal128 {
            precision: 38,
            scale: 18,
        },
        14 => PhysicalType::Decimal256 {
            precision: 76,
            scale: 18,
        },
        15 => PhysicalType::Date32,
        16 => PhysicalType::Date64,
        17 => PhysicalType::Time32(TimeUnit::Millisecond),
        18 => PhysicalType::Time64(TimeUnit::Nanosecond),
        19 => PhysicalType::timestamp_utc(),
        20 => PhysicalType::Duration(TimeUnit::Microsecond),
        21 => PhysicalType::Interval,
        22 => PhysicalType::Utf8,
        23 => PhysicalType::Binary,
        24 => PhysicalType::FixedSizeBinary(8),
        25 => PhysicalType::FixedSizeBinary(16),
        26 => PhysicalType::FixedSizeBinary(32),
        27 => PhysicalType::List(Box::new(PhysicalType::Utf8)),
        28 => PhysicalType::map_utf8(),
        29 => PhysicalType::FixedSizeList {
            item_type: Box::new(PhysicalType::Float32),
            len: 4,
        },
        30 => PhysicalType::Map {
            key_type: Box::new(PhysicalType::Int64),
            value_type: Box::new(PhysicalType::Float64),
            value_nullable: true,
        },
        _ => PhysicalType::Struct(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("name", PhysicalType::Utf8, true),
        ]),
    };
    let Ok(encoding) = Encoding::from_u8(data[1] % 17) else {
        return;
    };
    let row_count = (u16::from_le_bytes([data[2], data[3]]) % 2_049) as usize;
    let null_count = if row_count == 0 {
        0
    } else {
        (u16::from_le_bytes([data[4], data[5]]) as usize % (row_count + 1)) as u16
    };
    let block_flags = data[6] & KNOWN_BLOCK_FLAGS;
    let inline_len = data[7].min(16);
    let body = &data[8..];
    let mut min_inline = [0u8; 16];
    let copy_n = (inline_len as usize).min(body.len());
    min_inline[..copy_n].copy_from_slice(&body[..copy_n]);

    let entry = BlockEntry {
        first_row: 0,
        row_count: row_count as u16,
        null_count,
        offset: 0,
        stored_len: body.len().min(u32::MAX as usize) as u32,
        raw_len: body.len().min(u32::MAX as usize) as u32,
        encoding,
        codec: Codec::None,
        block_flags,
        min_inline_len: inline_len,
        max_inline_len: inline_len,
        ext_flags: 0,
        reserved: [0; 2],
        min_inline,
        max_inline: min_inline,
    };

    let _ = decode_mini_block(body, &entry, &dt, None);

    if row_count > 0 {
        let mut mask = Bitmap::new_zeroed(row_count);
        let step = (row_count / 8).max(1);
        let mut idx = 0usize;
        let mut take_indices = Vec::with_capacity(12);
        while idx < row_count && take_indices.len() < 8 {
            let _ = mask.set(idx, true);
            take_indices.push(idx);
            idx = idx.saturating_add(step);
        }
        let _ = mask.set(row_count - 1, true);
        take_indices.push(row_count - 1);
        take_indices.push(0); // Exercise duplicate & out-of-order take indices.
        let _ = decode_mini_block_selected(body, &entry, &dt, None, &mask);
        let _ = decode_mini_block_take(body, &entry, &dt, None, &take_indices);
    }
}

fn exercise_direct_simd_kernels(data: &[u8]) {
    if data.is_empty() {
        return;
    }

    // Trigram SIMD kernels (`TrigramBloom::from_bytes`, `ascii_lowercase_into`, `extract_trigram_hashes`).
    let _ = TrigramBloom::from_bytes(data.to_vec());
    let trigram_slice = &data[..data.len().min(4096)];
    let mut lowered = Vec::new();
    ascii_lowercase_into(trigram_slice, &mut lowered);
    let mut hashes = Vec::new();
    extract_trigram_hashes(trigram_slice, false, &mut hashes);
    extract_trigram_hashes(trigram_slice, true, &mut hashes);

    if data.len() < 4 {
        return;
    }

    // Bitpack & delta SIMD kernels (up to 2,050 elements to exercise full 1024-elem tiles + tail).
    let bw_u64 = data[0] % 65;
    let bw_u32 = data[0] % 33;
    let count = (u16::from_le_bytes([data[1], data[2]]) % 2_051) as usize;
    let packed = &data[3..];
    let mut out_u32 = Vec::new();
    let _ = unpack_u32(packed, count, bw_u32, &mut out_u32);
    let mut out_u64 = Vec::new();
    let _ = unpack_u64(packed, count, bw_u64, &mut out_u64);
    if count > 0 {
        let probe_indices = [0usize, count / 2, count - 1, 0];
        let _ = unpack_u32_at(packed, count, bw_u32, count - 1);
        let _ = unpack_u64_at(packed, count, bw_u64, count - 1);
        let mut idx_u32 = Vec::new();
        let _ = unpack_u32_indices(packed, count, bw_u32, &probe_indices, &mut idx_u32);
        let mut idx_u64 = Vec::new();
        let _ = unpack_u64_indices(packed, count, bw_u64, &probe_indices, &mut idx_u64);
        let num_bases = (count / 1024) * 8 + usize::from(!count.is_multiple_of(1024));
        let bases = vec![i64::from(data[3]); num_bases];
        let deltas_i64: Vec<i64> = out_u64.iter().map(|&v| v as i64).collect();
        let mut delta_out = Vec::new();
        let _ = delta_decode_i64(&bases, &deltas_i64, count, &mut delta_out);
        let _ = delta_decode_i64_indices(
            &bases,
            packed,
            count,
            bw_u64,
            (data[3] & 1) != 0,
            &probe_indices,
        );
    }

    // Filter SIMD kernels (`filter_i64`, `filter_i64_between`, `filter_u32`, `filter_f64`).
    let op = match data[0] % 6 {
        0 => FilterOp::Eq,
        1 => FilterOp::Ne,
        2 => FilterOp::Lt,
        3 => FilterOp::Le,
        4 => FilterOp::Gt,
        _ => FilterOp::Ge,
    };
    let n_u32 = (data.len() / 4).min(1_056);
    if n_u32 > 0 {
        let vals_u32: Vec<u32> = data[..n_u32 * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        let _ = filter_u32(&vals_u32, op, vals_u32[0]);
    }
    let n_64 = (data.len() / 8).min(1_056);
    if n_64 > 0 {
        let vals_i64: Vec<i64> = data[..n_64 * 8]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&c| i64::from_le_bytes(c))
            .collect();
        let _ = filter_i64(&vals_i64, op, vals_i64[0]);
        let lo = vals_i64[0].min(vals_i64[n_64 - 1]);
        let hi = vals_i64[0].max(vals_i64[n_64 - 1]);
        let _ = filter_i64_between(&vals_i64, lo, hi);

        let vals_f64: Vec<f64> = vals_i64.iter().map(|&v| f64::from_bits(v as u64)).collect();
        let _ = filter_f64(&vals_f64, op, vals_f64[0]);
    }
}

fn exercise_standalone_statam(data: &[u8]) {
    let slice_reader = Arc::new(SliceReader::new(Bytes::copy_from_slice(data)));
    let _ = CetraFileMeta::read_from(slice_reader.as_ref(), Some(64));

    let Ok(reader) = CetraReader::open(slice_reader, None) else {
        return;
    };
    let _ = reader.verify_full();
    exercise_reader_queries(&reader);

    let inputs = [GdprFileInput {
        file_id: "fuzz-standalone".to_owned(),
        reader: Arc::new(SliceReader::new(Bytes::copy_from_slice(data))),
        write_options: None,
    }];
    let packs = HashMap::new();
    let _ = gdpr_rewrite_day(&inputs, &packs, &|_, row| row.is_multiple_of(2));
}

fn exercise_standalone_pack(data: &[u8]) {
    let slice_reader = Arc::new(SliceReader::new(Bytes::copy_from_slice(data)));
    let _ = ChunkPackReader::open_with_tail_hint(
        Arc::clone(&slice_reader) as Arc<dyn RangeReader>,
        Some(64),
    );

    let Ok(pack) = ChunkPackReader::open(slice_reader) else {
        return;
    };
    let _ = pack.read_edge_table();
    let _ = pack.read_edge_table_flat();
    let _ = pack.read_pack_trigram_bloom();
    if let Ok(Some(meta)) = pack.read_posting_meta()
        && meta.num_buckets > 0
    {
        let _ = pack.load_posting_buckets(&[0]);
    }
    let _ = crate::payload::posting::PostingBucket::decode(data);
    let _ = pack.read_hash_table();

    let n_frames = pack.toc().frames.len().min(MAX_FUZZ_PACK_FRAMES_TO_READ);
    for fid in 0..n_frames {
        let _ = pack.read_frame_raw(fid as u32);
        let _ = pack.read_frame_decompressed(fid as u32);
    }

    let n_chunks = pack.toc().chunks.len().min(MAX_FUZZ_PACK_CHUNKS_TO_READ);
    let ids: Vec<u32> = (0..n_chunks as u32).collect();
    let _ = pack.read_chunks(&ids);

    let _ = search_pack_chunks(&pack, b"err", false);
    let _ = search_pack_chunks(&pack, b"ERR", true);
    let _ = search_pack_chunks(&pack, "Alienación".as_bytes(), true);
    let _ = search_pack_chunks(&pack, &[b'a'; 72], false);
}

fn exercise_paired(statam_bytes: &[u8], pack_bytes: &[u8]) {
    let pack_reader: Arc<dyn RangeReader> =
        Arc::new(SliceReader::new(Bytes::copy_from_slice(pack_bytes)));
    let pack_res = ChunkPackReader::open(Arc::clone(&pack_reader));

    let mut resolver = InMemoryPackResolver::new();
    let mut packs_map: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
    if let Ok(pack) = pack_res {
        let pid = pack.pack_id();
        resolver.insert(pid, Arc::new(pack));
        packs_map.insert(pid, pack_reader);
    }
    let resolver_arc: Arc<dyn PackResolver> = Arc::new(resolver);

    if let Ok(statam) = CetraReader::open(
        Arc::new(SliceReader::new(Bytes::copy_from_slice(statam_bytes))),
        Some(Arc::clone(&resolver_arc)),
    ) {
        let _ = statam.verify_full();
        exercise_reader_queries(&statam);
    }

    let inputs = [GdprFileInput {
        file_id: "fuzz-paired".to_owned(),
        reader: Arc::new(SliceReader::new(Bytes::copy_from_slice(statam_bytes))),
        write_options: None,
    }];
    if let Ok(report) = gdpr_rewrite_day(&inputs, &packs_map, &|_, row| row.is_multiple_of(2)) {
        let mut new_resolver = InMemoryPackResolver::new();
        for np in &report.new_packs {
            let _ = new_resolver.insert_bytes(np.new_pack_id, Bytes::copy_from_slice(&np.bytes));
        }
        let new_res_arc: Arc<dyn PackResolver> = Arc::new(new_resolver);
        for rf in &report.rewritten_files {
            if let Ok(reopened) = CetraReader::open(
                Arc::new(SliceReader::new(Bytes::copy_from_slice(&rf.bytes))),
                Some(Arc::clone(&new_res_arc)),
            ) {
                let _ = reopened.verify_full();
                let _ = reopened.scan(&ScanRequest::default());
            }
        }
    }
}

fn exercise_reader_queries(reader: &CetraReader) {
    let _ = reader.scan(&ScanRequest::default());
    let _ = reader.scan(&ScanRequest {
        projection: Some(Vec::new()),
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        limit: Some(5),
        sort_desc_hint: true,
        coalesce_mode: CoalesceMode::Scan,
        ..Default::default()
    });
    let ts_col_name = reader
        .meta()
        .schema()
        .fields()
        .iter()
        .find(|f| matches!(f.data_type, PhysicalType::Timestamp { .. }))
        .map(|f| f.name.clone());
    let time_range = ts_col_name
        .map(|name| TimeRange::new(name, Some(i64::MIN / 2), Some(i64::MAX / 2)))
        .unwrap_or_else(TimeRange::unbounded);
    let _ = reader.scan(&ScanRequest {
        limit: Some(3),
        coalesce_mode: CoalesceMode::Point,
        time_range,
        ..Default::default()
    });

    let meta = reader.meta();
    let row_count = meta.postscript.row_count;
    let take_indices = [0u64, 1, 5, row_count.saturating_sub(1), row_count];
    let _ = reader.take_rows(&take_indices, None, 1);
    if !meta.schema().is_empty() {
        let _ = reader.take_rows(&take_indices, Some(&[0]), 1);
    }
    let fields = meta.schema().fields();

    let utf8_cols: Vec<&str> = fields
        .iter()
        .filter(|f| f.data_type == PhysicalType::Utf8)
        .map(|f| f.name.as_str())
        .collect();
    if let Some(&first_utf8) = utf8_cols.first() {
        run_utf8_queries(reader, first_utf8);
        if let Some(&last_utf8) = utf8_cols.last()
            && last_utf8 != first_utf8
        {
            run_utf8_queries(reader, last_utf8);
        }
    }

    if let Some(fb16) = fields
        .iter()
        .find(|f| f.data_type == PhysicalType::fixed_bytes16())
    {
        let _ = reader.scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq(&fb16.name, [0u8; 16])],
            coalesce_mode: CoalesceMode::Point,
            ..Default::default()
        });
    }

    if let Some(map_col) = fields.iter().find(|f| f.data_type.is_map_utf8()) {
        let key = meta
            .schema_meta
            .shredded_maps
            .first()
            .and_then(|sm| sm.keys.first())
            .map(|k| k.key.clone())
            .unwrap_or_else(|| "customer_id".to_owned());
        let _ = reader
            .scan(&ScanRequest::default().with_map_keys(map_col.name.clone(), vec![key.clone()]));
        let _ = reader.scan(
            &ScanRequest {
                predicates: vec![Predicate::map_key(
                    &map_col.name,
                    &key,
                    ZonePred::Eq(ZoneValue::Bytes(b"cust_0".to_vec())),
                )],
                ..Default::default()
            }
            .with_map_keys(map_col.name.clone(), vec![key]),
        );
    }

    if let Some(num_col) = fields.iter().find(|f| {
        matches!(
            f.data_type,
            PhysicalType::Int64 | PhysicalType::Timestamp { .. } | PhysicalType::Float64
        )
    }) {
        let pred = match num_col.data_type {
            PhysicalType::Float64 => ZonePred::Lt(ZoneValue::F64(100.0)),
            PhysicalType::Timestamp { .. } => ZonePred::Ge(ZoneValue::TimestampNs(0)),
            _ => ZonePred::Ge(ZoneValue::I64(0)),
        };
        let _ = reader.scan(&ScanRequest {
            predicates: vec![Predicate::new(&num_col.name, pred)],
            ..Default::default()
        });
    }
}

fn run_utf8_queries(reader: &CetraReader, col_name: &str) {
    let _ = reader.scan(&ScanRequest {
        substrings: vec![vec![SubstringQuery::like(col_name, b"err")]],
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        substrings: vec![vec![SubstringQuery::ilike(col_name, b"PROMPT")]],
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        substrings: vec![vec![SubstringQuery::ilike(
            col_name,
            "Alienación".as_bytes(),
        )]],
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        substrings: vec![vec![SubstringQuery::ilike(col_name, "\u{212A}".as_bytes())]],
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        id_lookups: vec![IdLookup::eq(col_name, b"user_0")],
        ..Default::default()
    });
    let _ = reader.scan(&ScanRequest {
        predicates: vec![Predicate::new(
            col_name,
            ZonePred::Eq(ZoneValue::Bytes(b"agent.step".to_vec())),
        )],
        ..Default::default()
    });
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};

    use crate::bitmap::Bitmap;
    use crate::column::{
        BinaryBuffer, DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat,
        DecodedFlatColumn, DecodedRleColumn, FixedBinaryBuffer, MapUtf8Buffer, RawUtf8Buffer,
        Selection, Utf8Buffer,
    };
    use crate::types::ScalarValue;
    use crate::types::{FormatField, FormatSchema, Interval};
    const COST_DECIMAL_PRECISION: u8 = 38;
    const COST_DECIMAL_SCALE: i8 = 18;

    use crate::codec::WriteProfile;
    use crate::codec::dict::DictBuilder;
    use crate::format::{Codec, FileSchemaMeta, LocalityGroup, encode_schema};
    use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
    use crate::payload::{PayloadRefRow, encode_payload_refs};
    use crate::writer::{
        CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions, test_scores_write_options,
        test_spans_write_options, test_traces_write_options,
    };

    use super::*;

    fn corpus_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/cetra_file")
    }

    fn sorted_files(dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .map(|entry| entry.expect("read corpus entry").path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        files
    }

    fn spans_schema() -> Arc<FormatSchema> {
        FormatSchema::try_new_arc(vec![
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("status_code", PhysicalType::Utf8, false),
            FormatField::new("model", PhysicalType::Utf8, false),
            FormatField::new("session_id", PhysicalType::Utf8, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("latency_ms", PhysicalType::Float64, false),
            FormatField::new("is_error", PhysicalType::Bool, false),
            FormatField::new("attributes", PhysicalType::map_utf8(), true),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("output", PhysicalType::Utf8, true),
        ])
        .unwrap()
    }

    fn spans_batch(
        schema: &Arc<FormatSchema>,
        count: usize,
        include_long_payloads: bool,
    ) -> DecodedBatch {
        let mut trace_ids = Vec::with_capacity(count);
        let mut span_ids = Vec::with_capacity(count);
        let mut start_times = Vec::with_capacity(count);
        let mut names = Vec::with_capacity(count);
        let mut status_codes = Vec::with_capacity(count);
        let mut models = Vec::with_capacity(count);
        let mut session_ids = Vec::with_capacity(count);
        let mut user_ids = Vec::with_capacity(count);
        let mut latencies = Vec::with_capacity(count);
        let mut is_errors = Vec::with_capacity(count);
        let mut map_offsets = vec![0u32];
        let mut map_keys = Vec::new();
        let mut map_vals = Vec::new();
        let mut inputs = Vec::with_capacity(count);
        let mut outputs = Vec::with_capacity(count);

        for r in 0..count {
            let mut tid = [0u8; 16];
            tid[0..8].copy_from_slice(&((r / 4) as u64).to_be_bytes());
            tid[15] = 0xAA;
            trace_ids.push(tid);

            let mut sid = [0u8; 8];
            sid.copy_from_slice(&(r as u64).to_be_bytes());
            span_ids.push(sid);

            start_times.push(1_700_000_000_000_000_000i64 + (r as i64) * 1_000_000);
            names.push(if r.is_multiple_of(5) {
                "llm.error.retry"
            } else if r.is_multiple_of(2) {
                "tool.execute"
            } else {
                "agent.step"
            });
            status_codes.push(if r.is_multiple_of(7) { "ERROR" } else { "OK" });
            models.push(if r.is_multiple_of(2) {
                "gpt-4o"
            } else {
                "claude-3-5-sonnet"
            });
            session_ids.push(format!("sess_{}", r / 4));
            user_ids.push(format!("user_{}", r % 3));
            latencies.push(if r.is_multiple_of(11) {
                f64::NAN
            } else if r.is_multiple_of(13) {
                -0.0
            } else {
                (r as f64) * 1.25
            });
            is_errors.push(r.is_multiple_of(5));

            map_keys.push("customer_id".to_owned());
            map_vals.push(format!("cust_{}", r % 4));
            map_keys.push("env".to_owned());
            map_vals.push("production".to_owned());
            if r.is_multiple_of(10) {
                map_keys.push(format!("rare_{r}"));
                map_vals.push("v".to_owned());
            }
            map_offsets.push(map_keys.len() as u32);

            if include_long_payloads && !r.is_multiple_of(3) {
                let msg0 = format!(
                    "{{\"role\":\"system\",\"content\":\"shared system prompt {}\"}}",
                    "S".repeat(260)
                );
                let msg1 = format!(
                    "{{\"role\":\"user\",\"content\":\"turn {r} err prompt {}\"}}",
                    "U".repeat(260)
                );
                inputs.push(format!("[{msg0},{msg1}]"));
                outputs.push(format!("{{\"answer\":\"output {r} {}\"}}", "R".repeat(260)));
            } else {
                inputs.push(format!("short prompt {r} err"));
                outputs.push(format!("short reply {r}"));
            }
        }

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
                        FixedBinaryBuffer::try_new(16, (trace_ids).into_flattened()).unwrap(),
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
                        unit: TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(names).unwrap()),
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
                DecodedFlatColumn::try_new(DecodedFlat::Float64(latencies), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Bool(Bitmap::from_bools(&is_errors)), None)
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

    fn event_fields() -> Vec<FormatField> {
        vec![
            FormatField::new("time", PhysicalType::timestamp_utc(), false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("attributes", PhysicalType::Utf8, true),
        ]
    }

    fn link_fields() -> Vec<FormatField> {
        vec![
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
            FormatField::new("attributes", PhysicalType::Utf8, true),
        ]
    }

    fn all_16_types_schema() -> Arc<FormatSchema> {
        FormatSchema::try_new_arc(vec![
            FormatField::new("null_col", PhysicalType::Null, true),
            FormatField::new("bool_col", PhysicalType::Bool, true),
            FormatField::new("i64_col", PhysicalType::Int64, true),
            FormatField::new("f64_col", PhysicalType::Float64, true),
            FormatField::new(
                "dec_col",
                PhysicalType::Decimal128 {
                    precision: 38,
                    scale: 18,
                },
                true,
            ),
            FormatField::new("ts_col", PhysicalType::timestamp_utc(), true),
            FormatField::new("ts_naive_col", PhysicalType::timestamp_naive_ns(), true),
            FormatField::new("date_col", PhysicalType::Date32, true),
            FormatField::new("iv_col", PhysicalType::Interval, true),
            FormatField::new("utf8_col", PhysicalType::Utf8, true),
            FormatField::new("bin_col", PhysicalType::Binary, true),
            FormatField::new("fb8_col", PhysicalType::fixed_bytes8(), true),
            FormatField::new("fb16_col", PhysicalType::fixed_bytes16(), true),
            FormatField::new(
                "list_col",
                PhysicalType::List(Box::new(PhysicalType::Int64)),
                true,
            ),
            FormatField::new("map_col", PhysicalType::map_utf8(), true),
            FormatField::new(
                "events_col",
                PhysicalType::List(Box::new(PhysicalType::Struct(event_fields()))),
                true,
            ),
            FormatField::new(
                "links_col",
                PhysicalType::List(Box::new(PhysicalType::Struct(link_fields()))),
                true,
            ),
        ])
        .unwrap()
    }

    fn all_16_types_batch() -> DecodedBatch {
        let schema = all_16_types_schema();
        let n = 4usize;
        let nulls = Some(Bitmap::from_bools(&[true, false, true, true]));

        let c_null =
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Null(n), None).unwrap());
        let c_bool = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Bool(Bitmap::from_bools(&[true, false, false, true])),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_i64 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 0, -5, 42]), nulls.clone())
                .unwrap(),
        );
        let c_f64 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Float64(vec![1.25, 0.0, f64::NAN, -0.0]),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_dec = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: vec![1_000_000_000_000_000_000, 0, -42, 999],
                    precision: COST_DECIMAL_PRECISION,
                    scale: COST_DECIMAL_SCALE,
                },
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_ts = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Timestamp {
                    values: vec![1, 0, 2, 3],
                    unit: TimeUnit::Nanosecond,
                    tz: Some("UTC".to_owned()),
                },
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_ts_naive = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Timestamp {
                    values: vec![4, 0, 5, 6],
                    unit: TimeUnit::Nanosecond,
                    tz: None,
                },
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_date = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Date32(vec![19_000, 0, -1, 20_000]),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_iv = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Interval(vec![
                    Interval {
                        months: 1,
                        days: 2,
                        nanos: 3,
                    },
                    Interval::default(),
                    Interval {
                        months: -1,
                        days: -2,
                        nanos: -3,
                    },
                    Interval {
                        months: 0,
                        days: 7,
                        nanos: 0,
                    },
                ]),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_utf8 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(["hello", "", "err-🚀", "world"]).unwrap(),
                ),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_bin = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Binary(
                    BinaryBuffer::try_from_slices([
                        &b"ab"[..],
                        &b""[..],
                        &b"\x00\xff"[..],
                        &b"z"[..],
                    ])
                    .unwrap(),
                ),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_fb8 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(
                        8,
                        vec![[1; 8], [0; 8], [2; 8], [3; 8]].into_flattened(),
                    )
                    .unwrap(),
                ),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_fb16 = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(
                        16,
                        (vec![[4; 16], [0; 16], [5; 16], [6; 16]]).into_flattened(),
                    )
                    .unwrap(),
                ),
                nulls.clone(),
            )
            .unwrap(),
        );
        let list_items = DecodedFlatColumn::try_new(
            DecodedFlat::Int64(vec![1, 0, 3, 4]),
            Some(Bitmap::from_bools(&[true, false, true, true])),
        )
        .unwrap();
        let c_list = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::Int64,
                    offsets: vec![0, 2, 2, 3, 4],
                    values: Box::new(DecodedColumn::Flat(list_items)),
                })),
                nulls.clone(),
            )
            .unwrap(),
        );
        let c_map = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(
                    MapUtf8Buffer::try_new(
                        vec![0, 2, 2, 3, 3],
                        RawUtf8Buffer::try_from_slices(["customer_id", "k2", "customer_id"])
                            .unwrap(),
                        RawUtf8Buffer::try_from_slices(["cust_0", "", "cust_1"]).unwrap(),
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                )),
                nulls.clone(),
            )
            .unwrap(),
        );
        let ev_fields = event_fields();
        let c_events = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::Struct(ev_fields.clone()),
                    offsets: vec![0, 1, 1, 2, 2],
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: ev_fields,
                                columns: vec![
                                    DecodedColumn::Flat(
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
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices(["ev1", "ev2"])
                                                    .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices(["{}", ""]).unwrap(),
                                            ),
                                            Some(Bitmap::from_bools(&[true, false])),
                                        )
                                        .unwrap(),
                                    ),
                                ],
                                row_count: 2,
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                nulls.clone(),
            )
            .unwrap(),
        );
        let lk_fields = link_fields();
        let c_links = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::Struct(lk_fields.clone()),
                    offsets: vec![0, 1, 1, 2, 2],
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: lk_fields,
                                columns: vec![
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::FixedSizeBinary(
                                                FixedBinaryBuffer::try_new(
                                                    16,
                                                    (vec![[9; 16], [8; 16]]).into_flattened(),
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
                                                    vec![[7; 8], [6; 8]].into_flattened(),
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
                                                RawUtf8Buffer::try_from_slices(["", "{\"a\":1}"])
                                                    .unwrap(),
                                            ),
                                            Some(Bitmap::from_bools(&[false, true])),
                                        )
                                        .unwrap(),
                                    ),
                                ],
                                row_count: 2,
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                nulls,
            )
            .unwrap(),
        );

        DecodedBatch::try_new_all(
            schema,
            vec![
                c_null, c_bool, c_i64, c_f64, c_dec, c_ts, c_ts_naive, c_date, c_iv, c_utf8, c_bin,
                c_fb8, c_fb16, c_list, c_map, c_events, c_links,
            ],
            n,
        )
        .unwrap()
    }

    fn write_statam_bytes(
        schema: &Arc<FormatSchema>,
        batches: &[&DecodedBatch],
        opts: WriteOptions,
    ) -> Vec<u8> {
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
        w.finish().unwrap();
        out
    }

    fn encode_paired_seed(statam_bytes: &[u8], pack_bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + statam_bytes.len() + pack_bytes.len());
        out.extend_from_slice(&(statam_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(pack_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(statam_bytes);
        out.extend_from_slice(pack_bytes);
        out
    }

    /// Generates ~18 diverse valid and edge-case seed files into `dir`.
    pub(crate) fn generate_seed_corpus(dir: &Path) {
        std::fs::create_dir_all(dir).expect("create seed corpus dir");
        let write = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.join(name), bytes).expect("write seed file");
        };

        let sp_schema = spans_schema();
        let sp_batch_short = spans_batch(&sp_schema, 16, false);
        let sp_batch_long = spans_batch(&sp_schema, 16, true);

        // 01: L0Fast spans with local L0 payloads & multi-RG.
        let mut l0_opts = test_spans_write_options(WriteProfile::L0Fast);
        l0_opts.row_group_size = 8;
        l0_opts.mini_block_size = 4;
        let l0_spans = write_statam_bytes(&sp_schema, &[&sp_batch_long], l0_opts);
        write("seed-01-l0-spans", &l0_spans);

        // 02: L1Compact spans (inline payloads, narrow trigram on `name`, sorted dicts).
        let mut l1_opts = test_spans_write_options(WriteProfile::L1Compact);
        l1_opts.sort_cols = vec![2, 0];
        l1_opts.row_group_size = 8;
        l1_opts.mini_block_size = 4;
        let l1_spans = write_statam_bytes(&sp_schema, &[&sp_batch_short], l1_opts);
        write("seed-02-l1-spans", &l1_spans);

        // 03: L1Compact traces.
        let traces_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("session_id", PhysicalType::Utf8, true),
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
        ])
        .unwrap();
        let traces_batch = DecodedBatch::try_new_all(
            Arc::clone(&traces_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(
                                16,
                                (0..8u8).flat_map(|i| [i; 16]).collect(),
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
                            Utf8Buffer::try_from_slices([
                                "s0", "s1", "s0", "s2", "s0", "s1", "s3", "s0",
                            ])
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: (0..8).map(|i| 1_700_000_000 + i * 10).collect(),
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64(vec![10, 20, 30, 40, 50, 60, 70, 80]),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Decimal128 {
                            values: vec![100, 200, 300, 400, 500, 600, 700, 800],
                            precision: COST_DECIMAL_PRECISION,
                            scale: COST_DECIMAL_SCALE,
                        },
                        None,
                    )
                    .unwrap(),
                ),
            ],
            8,
        )
        .unwrap();
        let l1_traces = write_statam_bytes(
            &traces_schema,
            &[&traces_batch],
            test_traces_write_options(WriteProfile::L1Compact),
        );
        write("seed-03-l1-traces", &l1_traces);

        // 04: L0Fast scores with NaN / -0.0 / Inf.
        let scores_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("score_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("timestamp", PhysicalType::timestamp_utc(), false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("value", PhysicalType::Float64, false),
            FormatField::new("date", PhysicalType::Date32, false),
        ])
        .unwrap();
        let scores_batch = DecodedBatch::try_new_all(
            Arc::clone(&scores_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(
                                16,
                                (vec![[1; 16], [2; 16], [3; 16], [4; 16]]).into_flattened(),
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
                                16,
                                (vec![[10; 16], [20; 16], [30; 16], [40; 16]]).into_flattened(),
                            )
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: vec![100, 200, 300, 400],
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
                            Utf8Buffer::try_from_slices(["acc", "err_rate", "acc", "lat"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Float64(vec![0.95, f64::NAN, -0.0, f64::INFINITY]),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Date32(vec![19_800, 19_801, 19_802, 19_803]),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            4,
        )
        .unwrap();
        let l0_scores = write_statam_bytes(
            &scores_schema,
            &[&scores_batch],
            test_scores_write_options(WriteProfile::L0Fast),
        );
        write("seed-04-l0-scores", &l0_scores);

        // 05 & 06: All 16 DataTypes in L0Fast and L1Compact.
        let all16_schema = all_16_types_schema();
        let all16_batch = all_16_types_batch();
        write(
            "seed-05-all16-l0",
            &write_statam_bytes(
                &all16_schema,
                &[&all16_batch],
                WriteOptions::new(WriteProfile::L0Fast),
            ),
        );
        write(
            "seed-06-all16-l1",
            &write_statam_bytes(
                &all16_schema,
                &[&all16_batch],
                WriteOptions::new(WriteProfile::L1Compact),
            ),
        );

        // 07: Empty 0-row `.cetra` file.
        let empty_batch = DecodedBatch::empty(Arc::clone(&all16_schema));
        write(
            "seed-07-empty",
            &write_statam_bytes(
                &all16_schema,
                &[&empty_batch],
                WriteOptions::new(WriteProfile::L0Fast),
            ),
        );

        // 08: Encodings + nested list + shredded map edge cases (null values, duplicate keys, Dict/Rle/Const).
        let enc_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("const_str", PhysicalType::Utf8, false),
            FormatField::new("dict_str", PhysicalType::Utf8, true),
            FormatField::new("rle_i64", PhysicalType::Int64, true),
            FormatField::new(
                "nested_list",
                PhysicalType::List(Box::new(PhysicalType::List(Box::new(PhysicalType::Utf8)))),
                true,
            ),
            FormatField::new("attrs", PhysicalType::map_utf8(), true),
        ])
        .unwrap();
        let inner_utf8 = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["a", "b", "c", "d"]).unwrap()),
            None,
        )
        .unwrap();
        let l1_list = DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(crate::column::DecodedList {
                item_type: PhysicalType::Utf8,
                offsets: vec![0, 2, 3, 4],
                values: Box::new(DecodedColumn::Flat(inner_utf8)),
            })),
            None,
        )
        .unwrap();
        let l2_list = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::List(Box::new(PhysicalType::Utf8)),
                    offsets: vec![0, 1, 2, 3],
                    values: Box::new(DecodedColumn::Flat(l1_list)),
                })),
                None,
            )
            .unwrap(),
        );
        let enc_batch = DecodedBatch::try_new(
            Arc::clone(&enc_schema),
            vec![
                DecodedColumn::try_new_const(ScalarValue::Utf8("constant-val".to_owned()), 3)
                    .unwrap(),
                DecodedColumn::Dict(
                    DecodedDictColumn::try_new(
                        Arc::new(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                        vec![0, 1, 0],
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Rle(
                    DecodedRleColumn::try_new(
                        Arc::new(
                            DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![11, 22]), None)
                                .unwrap(),
                        ),
                        vec![2, 3],
                    )
                    .unwrap(),
                ),
                l2_list,
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::MapUtf8(Box::new(
                            MapUtf8Buffer::try_new(
                                vec![0, 3, 5, 7],
                                RawUtf8Buffer::try_from_slices([
                                    "customer_id",
                                    "customer_id",
                                    "null_key",
                                    "customer_id",
                                    "rare_a",
                                    "customer_id",
                                    "null_key",
                                ])
                                .unwrap(),
                                RawUtf8Buffer::try_from_slices([
                                    "cust_0", "cust_dup", "", "cust_1", "v", "cust_2", "",
                                ])
                                .unwrap(),
                                Some(Bitmap::from_bools(&[
                                    true, true, false, true, true, true, false,
                                ])),
                            )
                            .unwrap(),
                        )),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            3,
            Selection::Mask(Bitmap::from_bools(&[true, false, true])),
        )
        .unwrap();
        write(
            "seed-08-shredded-nested",
            &write_statam_bytes(
                &enc_schema,
                &[&enc_batch],
                WriteOptions::new(WriteProfile::L1Compact),
            ),
        );

        // 09 & 10: Standalone `.ctpk` packs (single-frame + multi-frame).
        let pack_id_a = [0x31u8; 16];
        let mut pb_a = ChunkPackBuilder::new(pack_id_a, PackWriteOptions::default());
        for i in 0..8usize {
            let chunk = format!(
                "{{\"turn\":{i},\"msg\":\"payload err text {}\"}}",
                "A".repeat(320)
            );
            pb_a.intern_chunk(chunk.as_bytes()).unwrap();
        }
        // Duplicate chunk to exercise BLAKE3 dedup.
        let dup = format!(
            "{{\"turn\":0,\"msg\":\"payload err text {}\"}}",
            "A".repeat(320)
        );
        pb_a.intern_chunk(dup.as_bytes()).unwrap();
        let mut pack_a_bytes = Vec::new();
        pb_a.finish(&mut pack_a_bytes).unwrap();
        write("seed-09-ctpk-single", &pack_a_bytes);

        let pack_id_b = [0x32u8; 16];
        let multi_opts = PackWriteOptions {
            target_frame_raw_bytes: 2048,
            ..Default::default()
        };
        let mut pb_b = ChunkPackBuilder::new(pack_id_b, multi_opts);
        for i in 0..10usize {
            let chunk = format!("frame-{i}-boundary-{}-end", "XY".repeat(200));
            pb_b.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut pack_b_bytes = Vec::new();
        pb_b.finish(&mut pack_b_bytes).unwrap();
        write("seed-10-ctpk-multi-frame", &pack_b_bytes);

        // 11: Paired L1Compact spans `.cetra` + `.ctpk`.
        let paired_pack_id = [0x41u8; 16];
        let mut paired_opts = test_spans_write_options(WriteProfile::L1Compact);
        paired_opts.pack_id = Some(paired_pack_id);
        paired_opts.row_group_size = 8;
        paired_opts.mini_block_size = 4;
        let mut paired_pb = ChunkPackBuilder::new(paired_pack_id, PackWriteOptions::default());
        let mut paired_statam = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut paired_statam),
                Arc::clone(&sp_schema),
                paired_opts,
                Some(&mut paired_pb),
            )
            .unwrap();
            w.write_batch(&sp_batch_long).unwrap();
            w.finish().unwrap();
        }
        let mut paired_pack = Vec::new();
        paired_pb.finish(&mut paired_pack).unwrap();
        write(
            "seed-11-paired-l1-spans",
            &encode_paired_seed(&paired_statam, &paired_pack),
        );

        // 12: Paired multi-turn conversation tail-sharing + mixed live/dead GDPR frames.
        let mt_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let turn0 = format!(
            "{{\"role\":\"system\",\"content\":\"{}\"}}",
            "S".repeat(320)
        );
        let turn1 = format!(
            "{{\"role\":\"user\",\"content\":\"hello {}\"}}",
            "U".repeat(320)
        );
        let turn2 = format!(
            "{{\"role\":\"assistant\",\"content\":\"reply err {}\"}}",
            "A".repeat(320)
        );
        let turn3 = format!(
            "{{\"role\":\"user\",\"content\":\"follow {}\"}}",
            "F".repeat(320)
        );
        let mt_inputs = [
            format!("[{turn0}]"),
            format!("[{turn0},{turn1}]"),
            format!("[{turn0},{turn1},{turn2}]"),
            format!("[{turn0},{turn1},{turn2},{turn3}]"),
        ];
        let mt_batch = DecodedBatch::try_new_all(
            Arc::clone(&mt_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(["u0", "u1", "u0", "u1"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                mt_inputs.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            4,
        )
        .unwrap();
        let mt_pack_id = [0x42u8; 16];
        let mut mt_opts = test_spans_write_options(WriteProfile::L1Compact);
        mt_opts.payload_cols = vec!["input".to_owned()];
        mt_opts.pack_id = Some(mt_pack_id);
        let mt_pack_opts = PackWriteOptions {
            target_frame_raw_bytes: 512,
            ..Default::default()
        };
        let mut mt_pb = ChunkPackBuilder::new(mt_pack_id, mt_pack_opts);
        let mut mt_statam = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut mt_statam),
                Arc::clone(&mt_schema),
                mt_opts,
                Some(&mut mt_pb),
            )
            .unwrap();
            w.write_batch(&mt_batch).unwrap();
            w.finish().unwrap();
        }
        let mut mt_pack = Vec::new();
        mt_pb.finish(&mut mt_pack).unwrap();
        write(
            "seed-12-paired-multiturn",
            &encode_paired_seed(&mt_statam, &mt_pack),
        );

        // 13: Low-level SBBF (`BF01`).
        let mut sbbf = Sbbf::new_for_ndv(64, 0.01);
        sbbf.insert_bytes(b"trace-1");
        sbbf.insert_bytes(b"trace-2");
        write("seed-13-lowlevel-sbbf", &sbbf.to_bytes());

        // 14: Low-level FileDict (`DT01`).
        let dict_col = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(["alpha", "beta", "gamma", "alpha"]).unwrap(),
            ),
            None,
        )
        .unwrap();
        let (fdict, _) = DictBuilder::l1_compact().build(&dict_col).unwrap().unwrap();
        write(
            "seed-14-lowlevel-dict",
            &fdict.encode(Codec::Lz4, 3).unwrap(),
        );

        // 15: Low-level FileSchemaMeta (`encode_schema`).
        let schema_meta = FileSchemaMeta {
            sort_cols: vec![2],
            pack_ids: vec![[0x55; 16]],
            schema: Arc::clone(&all16_schema),
            locality_groups: vec![LocalityGroup::Core; all16_schema.len()],
            shredded_maps: Vec::new(),
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };
        write(
            "seed-15-lowlevel-schema",
            &encode_schema(&schema_meta).unwrap(),
        );

        // 16: Low-level PayloadRefs (2-byte row count prefix + encoded PayloadRefRow stream).
        let rows = vec![
            PayloadRefRow::Null,
            PayloadRefRow::Inline(b"short-inline".to_vec()),
            PayloadRefRow::Chunks(vec![(0, 0), (0, 1)]),
            PayloadRefRow::Chunks(vec![(0, 0), (0, 1), (0, 2)]),
        ];
        let mut pref_bytes = (rows.len() as u16).to_le_bytes().to_vec();
        encode_payload_refs(&rows, &mut pref_bytes).unwrap();
        write("seed-16-lowlevel-payload-refs", &pref_bytes);

        // 17: Truncated `.cetra` file.
        let trunc_len = l0_spans.len() / 2;
        write("seed-17-truncated-cetra", &l0_spans[..trunc_len]);

        // 18: Corrupted CRC `.cetra` file (bit flipped in Postscript).
        let mut corrupt = l1_spans;
        if let Some(last) = corrupt.last_mut() {
            *last ^= 0xFF;
        }
        write("seed-18-corrupt-crc-cetra", &corrupt);

        // 19: >= 1,030-row L1Compact file exercising full FastLanes-1024 SIMD tiles + scalar tail.
        let simd_n = 1_030usize;
        let simd_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("duration_ns", PhysicalType::Int64, false),
            FormatField::new("cost", PhysicalType::Float64, true),
            FormatField::new("ok", PhysicalType::Bool, false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("model", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let simd_times: Vec<i64> = (0..simd_n as i64)
            .map(|i| 1_700_000_000_000 + i * 1_000 + (i % 7))
            .collect();
        let simd_dur: Vec<i64> = (0..simd_n as i64)
            .map(|i| 500 + (i * 37) % 10_000)
            .collect();
        let simd_cost: Vec<f64> = (0..simd_n)
            .map(|i| match i {
                5 => f64::NAN,
                9 => -0.0,
                _ => ((i % 250) as f64) * 0.01,
            })
            .collect();
        let simd_ok = Bitmap::from_bools(&(0..simd_n).map(|i| i % 5 != 0).collect::<Vec<_>>());
        let simd_tids: Vec<[u8; 16]> = (0..simd_n)
            .map(|i| {
                let mut id = [0u8; 16];
                id[0..8].copy_from_slice(&((i / 4) as u64).to_le_bytes());
                id
            })
            .collect();
        let models = ["gpt-4o", "claude-3-7-sonnet", "gemini-2.5-pro", "llama-3.3"];
        let simd_models: Vec<&str> = (0..simd_n).map(|i| models[i % models.len()]).collect();
        let simd_names: Vec<String> = (0..simd_n)
            .map(|i| format!("agent.step.{:04}.run_{}", i % 192, i % 13))
            .collect();
        let simd_batch = DecodedBatch::try_new_all(
            Arc::clone(&simd_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: simd_times,
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(simd_dur), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Float64(simd_cost), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Bool(simd_ok), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(16, (simd_tids).into_flattened()).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(simd_models).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                simd_names.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            simd_n,
        )
        .unwrap();
        let mut simd_opts = test_spans_write_options(WriteProfile::L1Compact);
        simd_opts.sort_cols = vec![0];
        simd_opts.bloom_cols = vec!["trace_id".to_owned()];
        simd_opts.hot_bloom_col = Some("trace_id".to_owned());
        simd_opts.narrow_trigram_cols = vec!["name".to_owned()];
        simd_opts.payload_cols = Vec::new();
        let simd_bytes = write_statam_bytes(&simd_schema, &[&simd_batch], simd_opts);
        write("seed-19-simd-1030-l1", &simd_bytes);

        // 20: Standalone `.ctpk` pack trained with `ChunkPackBuilder::new_with_dict` (>= 2 MiB raw).
        let dict_pack_id = [0x61u8; 16];
        let mut dict_pb =
            ChunkPackBuilder::new_with_dict(dict_pack_id, PackWriteOptions::default());
        for i in 0..1_080u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"{}\"}}",
                "structured_observability_json_segment_alpha_beta_".repeat(42)
            );
            dict_pb.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut dict_pack_bytes = Vec::new();
        dict_pb.finish(&mut dict_pack_bytes).unwrap();
        write("seed-20-ctpk-zstd-dict", &dict_pack_bytes);

        // 21: 1,030-row L1Compact file with ~60 B strings + List<Utf8> triggering BLOCK_FLAG_FSST_SUBCHUNKED.
        let fsst_n = 1_030usize;
        let fsst_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("url", PhysicalType::Utf8, true),
            FormatField::new(
                "tags_list",
                PhysicalType::List(Box::new(PhysicalType::Utf8)),
                true,
            ),
        ])
        .unwrap();
        let fsst_ids: Vec<i64> = (0..fsst_n as i64).collect();
        let mut url_strings = Vec::with_capacity(fsst_n);
        let mut url_valid = Vec::with_capacity(fsst_n);
        let mut list_offsets = Vec::with_capacity(fsst_n + 1);
        list_offsets.push(0u32);
        let mut list_items = Vec::with_capacity(fsst_n);
        for i in 0..fsst_n {
            let h1 = (i as u32).wrapping_mul(2654435761);
            let h2 = (i as u32).wrapping_mul(2246822519);
            if i % 37 == 0 {
                url_strings.push(String::new());
                url_valid.push(false);
            } else {
                url_strings.push(format!(
                    "https://observability.cetra.sh/api/v1/traces/span_{i:06}/req_{h1:08x}/event_{:03}",
                    i % 97
                ));
                url_valid.push(true);
            }
            list_items.push(format!(
                "https://cdn.cetra.sh/assets/service_worker/chunk_{i:06}_{h2:08x}_region_{:02}.js",
                i % 31
            ));
            list_offsets.push(list_items.len() as u32);
        }
        let fsst_batch = DecodedBatch::try_new_all(
            Arc::clone(&fsst_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(fsst_ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                url_strings.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                        ),
                        Some(Bitmap::from_bools(&url_valid)),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::List(Box::new(crate::column::DecodedList {
                            item_type: PhysicalType::Utf8,
                            offsets: list_offsets,
                            values: Box::new(DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Utf8(
                                        Utf8Buffer::try_from_slices(
                                            list_items
                                                .iter()
                                                .map(String::as_str)
                                                .collect::<Vec<_>>(),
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
            ],
            fsst_n,
        )
        .unwrap();
        let mut fsst_opts = WriteOptions::new(WriteProfile::L1Compact);
        fsst_opts.sort_cols = vec![0];
        let fsst_bytes = write_statam_bytes(&fsst_schema, &[&fsst_batch], fsst_opts);
        let fsst_meta =
            CetraFileMeta::read_from(&SliceReader::new(fsst_bytes.clone()), None).unwrap();
        assert_ne!(
            fsst_meta.rg_blocks(1, 0)[0].block_flags & crate::format::BLOCK_FLAG_FSST_SUBCHUNKED,
            0,
            "seed-21 must trigger BLOCK_FLAG_FSST_SUBCHUNKED"
        );
        write("seed-21-fsst-subchunked-l1", &fsst_bytes);

        // 22: Paired `.cetra` + `.ctpk` with `PhysicalType::Binary` in `payload_cols` (dedicated blob frames).
        let blob_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("blob", PhysicalType::Binary, true),
        ])
        .unwrap();
        let mut comp_blob = Vec::with_capacity(36 * 1024);
        while comp_blob.len() < 36 * 1024 {
            comp_blob
                .extend_from_slice(b"PDF-object-stream-repetitive-binary-payload-0123456789\n");
        }
        let mut small_raw_blob = Vec::with_capacity(2_048);
        let mut prng = 0x1234_5678_9abc_def0u64;
        for _ in 0..2_048 {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            small_raw_blob.push((prng & 0xFF) as u8);
        }
        let blob_slices: Vec<&[u8]> = vec![
            &[],
            &[],
            b"inline-bin-16b!!",
            &small_raw_blob,
            &comp_blob,
            &comp_blob[..33 * 1024],
        ];
        let blob_nulls = Bitmap::from_bools(&[false, true, true, true, true, true]);
        let blob_batch = DecodedBatch::try_new_all(
            Arc::clone(&blob_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1, 2, 3, 4, 5]), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(BinaryBuffer::try_from_slices(blob_slices).unwrap()),
                        Some(blob_nulls),
                    )
                    .unwrap(),
                ),
            ],
            6,
        )
        .unwrap();
        let blob_pack_id = [0x62u8; 16];
        let mut blob_opts = WriteOptions::new(WriteProfile::L1Compact);
        blob_opts.payload_cols = vec!["blob".to_owned()];
        blob_opts.pack_id = Some(blob_pack_id);
        let mut blob_pb = ChunkPackBuilder::new(blob_pack_id, PackWriteOptions::default());
        let mut blob_statam = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut blob_statam),
                Arc::clone(&blob_schema),
                blob_opts,
                Some(&mut blob_pb),
            )
            .unwrap();
            w.write_batch(&blob_batch).unwrap();
            w.finish().unwrap();
        }
        let mut blob_pack = Vec::new();
        blob_pb.finish(&mut blob_pack).unwrap();
        write(
            "seed-22-binary-blobs-ctpk",
            &encode_paired_seed(&blob_statam, &blob_pack),
        );

        // 23: L1Compact `BLOCK_FLAG_PLAIN_SUBCHUNKED` (`Binary` > 512 rows, >= 64 KiB raw, tiny Zstd-compressed seed).
        let ps_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("bin", PhysicalType::Binary, true),
        ])
        .unwrap();
        let ps_rows = 520usize;
        let ps_ids: Vec<i64> = (0..ps_rows as i64).collect();
        let mut ps_rng = 0x2323_cafe_babe_1234u64;
        let ps_bins: Vec<Vec<u8>> = (0..ps_rows)
            .map(|i| {
                let mut v = format!("plain_subchunked_seed_row_{i:04}_").into_bytes();
                for _ in 0..110 {
                    ps_rng = ps_rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    v.push((ps_rng >> 56) as u8);
                }
                v
            })
            .collect();
        let mut ps_valid = vec![true; ps_rows];
        ps_valid[0] = false;
        ps_valid[256] = false;
        let ps_batch = DecodedBatch::try_new_all(
            Arc::clone(&ps_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ps_ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            BinaryBuffer::try_from_slices(ps_bins.iter().map(Vec::as_slice))
                                .unwrap(),
                        ),
                        Some(Bitmap::from_bools(&ps_valid)),
                    )
                    .unwrap(),
                ),
            ],
            ps_rows,
        )
        .unwrap();
        let mut ps_opts = WriteOptions::new(WriteProfile::L1Compact);
        ps_opts.row_group_size = ps_rows;
        ps_opts.mini_block_size = ps_rows;
        let mut ps_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut ps_bytes),
                Arc::clone(&ps_schema),
                ps_opts,
                None,
            )
            .unwrap();
            w.write_batch(&ps_batch).unwrap();
            w.finish().unwrap();
        }
        let ps_meta = CetraFileMeta::read_from(&SliceReader::new(ps_bytes.clone()), None).unwrap();
        assert_ne!(
            ps_meta.rg_blocks(1, 0)[0].block_flags & crate::format::BLOCK_FLAG_PLAIN_SUBCHUNKED,
            0,
            "seed-23 must trigger BLOCK_FLAG_PLAIN_SUBCHUNKED"
        );
        write("seed-23-plain-subchunked-l1", &ps_bytes);

        // 24: Self-contained L1Compact file with `PackMode::Embedded` (`FLAG_EMBEDDED_PACK`).
        let mut emb_opts = test_spans_write_options(WriteProfile::L1Compact);
        emb_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        emb_opts.payload_cols = vec!["input".to_owned(), "output".to_owned()];
        emb_opts.row_group_size = 8;
        emb_opts.mini_block_size = 4;
        let emb_bytes = write_statam_bytes(&sp_schema, &[&sp_batch_long], emb_opts);
        let emb_meta =
            CetraFileMeta::read_from(&SliceReader::new(emb_bytes.clone()), None).unwrap();
        assert_ne!(
            emb_meta.postscript.flags & crate::format::FLAG_EMBEDDED_PACK,
            0,
            "seed-24 must set FLAG_EMBEDDED_PACK"
        );
        write("seed-24-embedded-ctpk-l1", &emb_bytes);

        // 25: L1Compact with Arrow scalars, `FixedSizeList`, typed `Map`, and `arrow_schema_ipc`.
        let arrow_ext_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("i8", PhysicalType::Int8, true),
            FormatField::new("i16", PhysicalType::Int16, true),
            FormatField::new("i32", PhysicalType::Int32, true),
            FormatField::new("u8", PhysicalType::UInt8, true),
            FormatField::new("u16", PhysicalType::UInt16, true),
            FormatField::new("u32", PhysicalType::UInt32, true),
            FormatField::new("u64", PhysicalType::UInt64, true),
            FormatField::new("f16", PhysicalType::Float16, true),
            FormatField::new("f32", PhysicalType::Float32, true),
            FormatField::new(
                "d256",
                PhysicalType::Decimal256 {
                    precision: 76,
                    scale: 18,
                },
                true,
            ),
            FormatField::new("d64", PhysicalType::Date64, true),
            FormatField::new("t32", PhysicalType::Time32(TimeUnit::Millisecond), true),
            FormatField::new("t64", PhysicalType::Time64(TimeUnit::Nanosecond), true),
            FormatField::new("dur", PhysicalType::Duration(TimeUnit::Microsecond), true),
            FormatField::new("fb32", PhysicalType::FixedSizeBinary(32), true),
            FormatField::new(
                "emb",
                PhysicalType::FixedSizeList {
                    item_type: Box::new(PhysicalType::Float32),
                    len: 3,
                },
                true,
            ),
            FormatField::new(
                "metrics",
                PhysicalType::Map {
                    key_type: Box::new(PhysicalType::Int64),
                    value_type: Box::new(PhysicalType::Float64),
                    value_nullable: true,
                },
                true,
            ),
        ])
        .unwrap();
        let ae_nulls = Some(Bitmap::from_bools(&[true, false, true]));
        let ae_batch = DecodedBatch::try_new_all(
            Arc::clone(&arrow_ext_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int8(vec![-5, 0, 12]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int16(vec![-300, 0, 1024]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int32(vec![-100_000, 0, 42]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::UInt8(vec![1, 0, 250]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::UInt16(vec![7, 0, 65_000]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::UInt32(vec![9, 0, 123_456]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::UInt64(vec![11, 0, 9_000_000_000]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Float16(vec![0x3C00, 0x0000, 0x4000]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Float32(vec![1.5, 0.0, -2.25]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Decimal256 {
                            values: vec![[1u8; 32], [0u8; 32], [2u8; 32]],
                            precision: 76,
                            scale: 18,
                        },
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Date64(vec![1_700_000_000_000, 0, 1_700_086_400_000]),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Time32 {
                            values: vec![1_000, 0, 2_000],
                            unit: TimeUnit::Millisecond,
                        },
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Time64 {
                            values: vec![1_000_000, 0, 2_000_000],
                            unit: TimeUnit::Nanosecond,
                        },
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Duration {
                            values: vec![500, 0, -250],
                            unit: TimeUnit::Microsecond,
                        },
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(
                                32,
                                vec![[0x11; 32], [0x00; 32], [0x22; 32]].into_flattened(),
                            )
                            .unwrap(),
                        ),
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeList {
                            item_type: PhysicalType::Float32,
                            len: 3,
                            values: Box::new(DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Float32(vec![
                                        1.0, 2.0, 3.0, 0.0, 0.0, 0.0, -1.0, 0.5, 4.0,
                                    ]),
                                    None,
                                )
                                .unwrap(),
                            )),
                        },
                        ae_nulls.clone(),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Map(Box::new(crate::column::DecodedMap {
                            key_type: PhysicalType::Int64,
                            value_type: PhysicalType::Float64,
                            value_nullable: true,
                            offsets: vec![0, 2, 2, 3],
                            keys: Box::new(DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3]), None)
                                    .unwrap(),
                            )),
                            values: Box::new(DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Float64(vec![0.1, 0.0, 0.9]),
                                    Some(Bitmap::from_bools(&[true, false, true])),
                                )
                                .unwrap(),
                            )),
                        })),
                        ae_nulls,
                    )
                    .unwrap(),
                ),
            ],
            3,
        )
        .unwrap();
        let mut ae_opts = WriteOptions::new(WriteProfile::L1Compact);
        ae_opts.arrow_schema_ipc = Some(vec![0xFF, 0xFF, 0xFF, 0xFF, 0x10, 0x00, 0x00, 0x00]);
        let ae_bytes = write_statam_bytes(&arrow_ext_schema, &[&ae_batch], ae_opts);
        write("seed-25-arrow-scalars-fsl-l1", &ae_bytes);

        // 26: Nested `List<Struct<...>>` + top-level `Struct` + nested `payload_cols` (self-contained `PackMode::Embedded`).
        let tc_fields = vec![
            FormatField::new("id", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
        ];
        let msg_fields = vec![
            FormatField::new("role", PhysicalType::Utf8, false),
            FormatField::new("content", PhysicalType::Utf8, true),
            FormatField::new(
                "tool_calls",
                PhysicalType::List(Box::new(PhysicalType::Struct(tc_fields.clone()))),
                true,
            ),
        ];
        let meta_fields = vec![
            FormatField::new("step", PhysicalType::Int32, false),
            FormatField::new("tag", PhysicalType::Utf8, true),
        ];
        let nested_struct_schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("meta", PhysicalType::Struct(meta_fields.clone()), true),
            FormatField::new(
                "messages",
                PhysicalType::List(Box::new(PhysicalType::Struct(msg_fields.clone()))),
                false,
            ),
        ])
        .unwrap();
        let tc_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::Struct(tc_fields.clone()),
                    offsets: vec![0, 1, 1, 2],
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: tc_fields,
                                columns: vec![
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices([
                                                    "call_1", "call_2",
                                                ])
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices([
                                                    "search",
                                                    "summarize",
                                                ])
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                ],
                                row_count: 2,
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                Some(Bitmap::from_bools(&[true, false, true])),
            )
            .unwrap(),
        );
        let msg_long = "nested_struct_external_payload_content_".repeat(120);
        let msg_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(crate::column::DecodedList {
                    item_type: PhysicalType::Struct(msg_fields.clone()),
                    offsets: vec![0, 2, 3],
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                                fields: msg_fields,
                                columns: vec![
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices([
                                                    "assistant",
                                                    "tool",
                                                    "user",
                                                ])
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices([
                                                    msg_long.as_str(),
                                                    "",
                                                    "short question",
                                                ])
                                                .unwrap(),
                                            ),
                                            Some(Bitmap::from_bools(&[true, false, true])),
                                        )
                                        .unwrap(),
                                    ),
                                    tc_col,
                                ],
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
        let meta_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                    fields: meta_fields,
                    columns: vec![
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Int32(vec![1, 2]), None)
                                .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8Raw(
                                    RawUtf8Buffer::try_from_slices(["ok", ""]).unwrap(),
                                ),
                                Some(Bitmap::from_bools(&[true, false])),
                            )
                            .unwrap(),
                        ),
                    ],
                    row_count: 2,
                })),
                Some(Bitmap::from_bools(&[true, false])),
            )
            .unwrap(),
        );
        let ns_batch = DecodedBatch::try_new_all(
            Arc::clone(&nested_struct_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20]), None).unwrap(),
                ),
                meta_col,
                msg_col,
            ],
            2,
        )
        .unwrap();
        let mut ns_opts = WriteOptions::new(WriteProfile::L1Compact);
        ns_opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        ns_opts.payload_cols = vec!["messages.content".to_owned()];
        let ns_bytes = write_statam_bytes(&nested_struct_schema, &[&ns_batch], ns_opts);
        write("seed-26-nested-struct-list-l1", &ns_bytes);
    }

    /// Writes the seed corpus for `cetra_file` (`just fuzz-seed`).
    #[test]
    #[ignore]
    fn write_seed_corpus() {
        generate_seed_corpus(&corpus_dir());
    }

    #[test]
    fn replay_corpus_and_regressions() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz");
        let corpus = sorted_files(&root.join("corpus/cetra_file"));
        assert!(
            !corpus.is_empty(),
            "cetra_file seed corpus must not be empty"
        );
        assert!(corpus.len() <= 300, "cetra_file corpus exceeds 300 files");
        let total_bytes: u64 = corpus
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum();
        assert!(
            total_bytes < 512 * 1024,
            "cetra_file seed corpus ({total_bytes} bytes) exceeds 512 KiB"
        );

        let regressions = sorted_files(&root.join("regressions/cetra_file"));
        for path in corpus.into_iter().chain(regressions) {
            let data = std::fs::read(&path).expect("read cetra_file corpus entry");
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fuzz_cetra_file(&data);
            }));
            if outcome.is_err() {
                panic!("cetra_file: {} panicked", path.display());
            }
        }
    }

    #[test]
    fn valid_cetra_and_paired_seeds_verify_and_scan() {
        use crate::format::{BLOCK_FLAG_PLAIN_SUBCHUNKED, PACK_FLAG_HAS_DICT};

        let corpus_dir = corpus_dir();

        for name in [
            "seed-01-l0-spans",
            "seed-02-l1-spans",
            "seed-03-l1-traces",
            "seed-04-l0-scores",
            "seed-05-all16-l0",
            "seed-06-all16-l1",
            "seed-07-empty",
            "seed-08-shredded-nested",
            "seed-19-simd-1030-l1",
            "seed-21-fsst-subchunked-l1",
            "seed-23-plain-subchunked-l1",
            "seed-24-embedded-ctpk-l1",
            "seed-25-arrow-scalars-fsl-l1",
            "seed-26-nested-struct-list-l1",
        ] {
            let data = std::fs::read(corpus_dir.join(name)).expect(name);
            let reader = CetraReader::open(Arc::new(SliceReader::new(data)), None).expect(name);
            reader.verify_full().expect(name);
            reader.scan(&ScanRequest::default()).expect(name);
            if name == "seed-23-plain-subchunked-l1" {
                let has_plain_sub = reader.meta().block_dir.iter().any(|b| {
                    b.encoding == Encoding::Plain
                        && (b.block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
                        && b.codec == Codec::None
                        && b.raw_len == b.stored_len
                });
                assert!(
                    has_plain_sub,
                    "seed-23-plain-subchunked-l1 must contain a BLOCK_FLAG_PLAIN_SUBCHUNKED block"
                );
                let taken = reader.take_rows(&[0, 1, 256, 519], None, 1).expect(name);
                assert_eq!(taken.len(), 1);
                assert_eq!(taken[0].num_rows(), 4);
            }
            if name == "seed-21-fsst-subchunked-l1" {
                let has_subchunked = reader.meta().block_dir.iter().any(|b| {
                    b.encoding == Encoding::Fsst
                        && (b.block_flags & crate::format::BLOCK_FLAG_FSST_SUBCHUNKED) != 0
                        && b.codec == Codec::None
                        && b.raw_len == b.stored_len
                });
                assert!(
                    has_subchunked,
                    "seed-21-fsst-subchunked-l1 must contain a BLOCK_FLAG_FSST_SUBCHUNKED block"
                );
                let has_subchunked_list = reader
                    .meta()
                    .block_dir
                    .iter()
                    .any(|b| b.encoding == Encoding::ListEncoded && b.codec == Codec::None);
                assert!(
                    has_subchunked_list,
                    "seed-21-fsst-subchunked-l1 ListEncoded block with sub-chunked FSST child must use outer Codec::None"
                );
                let taken = reader.take_rows(&[0, 256, 512, 1029], None, 1).expect(name);
                assert_eq!(taken.len(), 1);
                assert_eq!(taken[0].num_rows(), 4);
            }
        }

        for name in [
            "seed-09-ctpk-single",
            "seed-10-ctpk-multi-frame",
            "seed-20-ctpk-zstd-dict",
        ] {
            let data = std::fs::read(corpus_dir.join(name)).expect(name);
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(data))).expect(name);
            pack.read_edge_table().expect(name);
            pack.read_hash_table().expect(name);
            if name == "seed-20-ctpk-zstd-dict" {
                assert_ne!(
                    pack.postscript().flags & PACK_FLAG_HAS_DICT,
                    0,
                    "seed-20-ctpk-zstd-dict must carry PACK_FLAG_HAS_DICT"
                );
                let chunks = pack.read_chunks(&[0, 1, 100]).expect(name);
                assert_eq!(chunks.len(), 3);
            }
        }

        for name in [
            "seed-11-paired-l1-spans",
            "seed-12-paired-multiturn",
            "seed-22-binary-blobs-ctpk",
        ] {
            let data = std::fs::read(corpus_dir.join(name)).expect(name);
            let len_a = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
            let len_b = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
            let cetra_bytes = data[8..8 + len_a].to_vec();
            let pack_bytes = data[8 + len_a..8 + len_a + len_b].to_vec();

            let pack = Arc::new(
                ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap(),
            );
            let mut resolver = InMemoryPackResolver::new();
            resolver.insert(pack.pack_id(), Arc::clone(&pack));
            let cetra = CetraReader::open(
                Arc::new(SliceReader::new(cetra_bytes.clone())),
                Some(Arc::new(resolver)),
            )
            .expect(name);
            cetra.verify_full().expect(name);
            let batches = cetra.scan(&ScanRequest::default()).expect(name);
            assert!(!batches.is_empty(), "{name} produced empty scan");
        }
    }
}
