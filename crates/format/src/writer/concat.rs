//! Column concatenation and slice size estimation helpers for Row Group buffering.

use std::borrow::Cow;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::column::{
    BinaryBuffer, DecodedColumn, DecodedFlat, DecodedFlatColumn, FixedBinaryBuffer, MapUtf8Buffer,
    RawUtf8Buffer, Utf8Buffer, check_max_batch_decoded_bytes, logical_column_materialized_bytes,
    logical_flat_data_bytes,
};
use crate::types::PhysicalType;
use crate::types::ScalarValue;

use super::rg_encode::as_flat_cow;

fn null_type_byte_len(dt: &PhysicalType) -> usize {
    match dt {
        PhysicalType::FixedSizeBinary(w) => *w as usize,
        PhysicalType::Decimal256 { .. } => 32,
        PhysicalType::FixedSizeList { item_type, len } => {
            null_type_byte_len(item_type).saturating_mul(*len as usize)
        }
        PhysicalType::Struct(fields) => fields
            .iter()
            .map(|f| null_type_byte_len(&f.data_type))
            .fold(0usize, usize::saturating_add),
        _ => 1,
    }
}

fn scalar_byte_len(v: &ScalarValue) -> usize {
    match v {
        ScalarValue::Null(dt) => null_type_byte_len(dt),
        ScalarValue::Bool(_) | ScalarValue::Int8(_) | ScalarValue::UInt8(_) => 1,
        ScalarValue::Int16(_) | ScalarValue::UInt16(_) | ScalarValue::Float16(_) => 2,
        ScalarValue::Int32(_)
        | ScalarValue::UInt32(_)
        | ScalarValue::Float32(_)
        | ScalarValue::Date32(_)
        | ScalarValue::Time32 { .. } => 4,
        ScalarValue::Int64(_)
        | ScalarValue::UInt64(_)
        | ScalarValue::Float64(_)
        | ScalarValue::Date64(_)
        | ScalarValue::Time64 { .. }
        | ScalarValue::Timestamp { .. }
        | ScalarValue::Duration { .. } => 8,
        ScalarValue::Decimal128 { .. } | ScalarValue::Interval(_) => 16,
        ScalarValue::Decimal256 { .. } => 32,
        ScalarValue::FixedSizeBinary(b) => b.len(),
        ScalarValue::Utf8(s) => s.len().saturating_add(4),
        ScalarValue::Binary(b) => b.len().saturating_add(4),
        ScalarValue::List { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(4usize, usize::saturating_add),
        ScalarValue::FixedSizeList { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(0usize, usize::saturating_add),
        ScalarValue::Map { entries, .. } => entries.iter().fold(4usize, |acc, (k, val)| {
            acc.saturating_add(scalar_byte_len(k))
                .saturating_add(scalar_byte_len(val))
        }),
        ScalarValue::Struct { values, .. } => values
            .iter()
            .map(scalar_byte_len)
            .fold(0usize, usize::saturating_add),
    }
}

fn flat_fixed_data_bytes(data: &DecodedFlat, len: usize) -> Option<usize> {
    if matches!(data, DecodedFlat::Null(_)) {
        return Some(0);
    }
    if matches!(data, DecodedFlat::Bool(_)) {
        return Some(len.div_ceil(8));
    }
    let w = match data {
        DecodedFlat::Int8(_) | DecodedFlat::UInt8(_) => 1,
        DecodedFlat::Int16(_) | DecodedFlat::UInt16(_) | DecodedFlat::Float16(_) => 2,
        DecodedFlat::Int32(_)
        | DecodedFlat::UInt32(_)
        | DecodedFlat::Float32(_)
        | DecodedFlat::Date32(_)
        | DecodedFlat::Time32 { .. } => 4,
        DecodedFlat::Int64(_)
        | DecodedFlat::UInt64(_)
        | DecodedFlat::Float64(_)
        | DecodedFlat::Date64(_)
        | DecodedFlat::Time64 { .. }
        | DecodedFlat::Timestamp { .. }
        | DecodedFlat::Duration { .. } => 8,
        DecodedFlat::Decimal128 { .. } | DecodedFlat::Interval(_) => 16,
        DecodedFlat::Decimal256 { .. } => 32,
        DecodedFlat::FixedSizeBinary(v) => v.width() as usize,
        _ => return None,
    };
    Some(len.saturating_mul(w))
}

fn estimate_flat_column_bytes(f: &DecodedFlatColumn) -> usize {
    let null_bytes = f.nulls().map_or(0, |bm| bm.len().div_ceil(8));
    let data_bytes = if let Some(fixed) = flat_fixed_data_bytes(f.data(), f.len()) {
        fixed
    } else {
        match f.data() {
            DecodedFlat::Utf8(u) => u.bytes().len().saturating_add(u.len().saturating_mul(4)),
            DecodedFlat::Utf8Raw(u) => u.bytes().len().saturating_add(u.len().saturating_mul(4)),
            DecodedFlat::Binary(b) => b.bytes().len().saturating_add(b.len().saturating_mul(4)),
            DecodedFlat::List {
                offsets, values, ..
            } => offsets
                .len()
                .saturating_mul(4)
                .saturating_add(estimate_column_bytes(values)),
            DecodedFlat::FixedSizeList { values, .. } => estimate_column_bytes(values),
            DecodedFlat::Map {
                offsets,
                keys,
                values,
                ..
            } => offsets
                .len()
                .saturating_mul(4)
                .saturating_add(estimate_column_bytes(keys))
                .saturating_add(estimate_column_bytes(values)),
            DecodedFlat::MapUtf8(m) => m
                .offsets()
                .len()
                .saturating_mul(4)
                .saturating_add(m.keys().bytes().len())
                .saturating_add(m.values().bytes().len())
                .saturating_add(m.entry_count().saturating_mul(8)),
            DecodedFlat::Struct { columns, .. } => columns
                .iter()
                .map(estimate_column_bytes)
                .fold(0usize, usize::saturating_add),
            _ => 0,
        }
    };
    data_bytes.saturating_add(null_bytes)
}

fn estimate_flat_slice_bytes(f: &DecodedFlatColumn, offset: usize, len: usize) -> usize {
    estimate_flat_slice_bytes_inner(f, offset, len, false)
}

fn estimate_flat_slice_bytes_inner(
    f: &DecodedFlatColumn,
    offset: usize,
    len: usize,
    materialized: bool,
) -> usize {
    let col_len = f.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
    let end = offset.saturating_add(len);
    let data_bytes = if let Some(fixed) = flat_fixed_data_bytes(f.data(), len) {
        fixed
    } else {
        match f.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                let Some((offs, _)) = f.data().as_utf8_raw_parts() else {
                    unreachable!("Utf8 | Utf8Raw always yields raw parts");
                };
                let s = offs.get(offset).copied().unwrap_or(0) as usize;
                let e = offs.get(end).copied().unwrap_or(0) as usize;
                e.saturating_sub(s).saturating_add(len.saturating_mul(4))
            }
            DecodedFlat::Binary(b) => {
                let offs = b.offsets();
                let s = offs.get(offset).copied().unwrap_or(0) as usize;
                let e = offs.get(end).copied().unwrap_or(0) as usize;
                e.saturating_sub(s).saturating_add(len.saturating_mul(4))
            }
            DecodedFlat::List {
                offsets, values, ..
            } => {
                let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                let e = offsets.get(end).copied().unwrap_or(0) as usize;
                let child_len = e.saturating_sub(s);
                let child_bytes = if materialized {
                    estimate_column_slice_materialized_bytes(values, s, child_len)
                } else {
                    estimate_column_slice_bytes(values, s, child_len)
                };
                len.saturating_mul(4).saturating_add(child_bytes)
            }
            DecodedFlat::FixedSizeList {
                len: list_len,
                values,
                ..
            } => {
                let stride = *list_len as usize;
                let s = offset.saturating_mul(stride);
                let child_len = len.saturating_mul(stride);
                if materialized {
                    estimate_column_slice_materialized_bytes(values, s, child_len)
                } else {
                    estimate_column_slice_bytes(values, s, child_len)
                }
            }
            DecodedFlat::Map {
                offsets,
                keys,
                values,
                ..
            } => {
                let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                let e = offsets.get(end).copied().unwrap_or(0) as usize;
                let child_len = e.saturating_sub(s);
                let (key_bytes, val_bytes) = if materialized {
                    (
                        estimate_column_slice_materialized_bytes(keys, s, child_len),
                        estimate_column_slice_materialized_bytes(values, s, child_len),
                    )
                } else {
                    (
                        estimate_column_slice_bytes(keys, s, child_len),
                        estimate_column_slice_bytes(values, s, child_len),
                    )
                };
                len.saturating_mul(4)
                    .saturating_add(key_bytes)
                    .saturating_add(val_bytes)
            }
            DecodedFlat::MapUtf8(m) => {
                let offs = m.offsets();
                let es = offs.get(offset).copied().unwrap_or(0) as usize;
                let ee = offs.get(end).copied().unwrap_or(0) as usize;
                let k_offs = m.keys().offsets();
                let v_offs = m.values().offsets();
                let ks = k_offs.get(es).copied().unwrap_or(0) as usize;
                let ke = k_offs.get(ee).copied().unwrap_or(0) as usize;
                let vs = v_offs.get(es).copied().unwrap_or(0) as usize;
                let ve = v_offs.get(ee).copied().unwrap_or(0) as usize;
                len.saturating_mul(4)
                    .saturating_add(ke.saturating_sub(ks))
                    .saturating_add(ve.saturating_sub(vs))
                    .saturating_add(ee.saturating_sub(es).saturating_mul(8))
            }
            DecodedFlat::Struct { columns, .. } => columns
                .iter()
                .map(|c| {
                    if materialized {
                        estimate_column_slice_materialized_bytes(c, offset, len)
                    } else {
                        estimate_column_slice_bytes(c, offset, len)
                    }
                })
                .fold(0usize, usize::saturating_add),
            _ => 0,
        }
    };
    data_bytes.saturating_add(null_bytes)
}

pub(crate) fn estimate_column_bytes(col: &DecodedColumn) -> usize {
    match col {
        DecodedColumn::Const { value, len } => scalar_byte_len(value).saturating_mul(*len),
        DecodedColumn::Dict(d) => {
            let codes = d.codes();
            let vals = d.values();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), codes.len()) {
                fixed
            } else {
                match vals.data() {
                    DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                        let Some((offs, _)) = vals.data().as_utf8_raw_parts() else {
                            unreachable!("Utf8 | Utf8Raw always yields raw parts");
                        };
                        let bytes: usize = codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(codes.len().saturating_mul(4))
                    }
                    DecodedFlat::Binary(b) => {
                        let offs = b.offsets();
                        let bytes: usize = codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(codes.len().saturating_mul(4))
                    }
                    _ => codes
                        .iter()
                        .map(|&c| estimate_flat_slice_bytes(vals, c as usize, 1))
                        .fold(0usize, usize::saturating_add),
                }
            };
            let null_bytes = if d.nulls().is_some() || vals.has_nulls() {
                codes.len().div_ceil(8)
            } else {
                0
            };
            codes
                .len()
                .saturating_mul(4)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Rle(r) => {
            let vals = r.values();
            let run_ends = r.run_ends();
            let total_rows = r.len();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), total_rows) {
                fixed
            } else {
                let mut prev = 0usize;
                let mut sum = 0usize;
                for (run_idx, &end) in run_ends.iter().enumerate() {
                    let end_usize = end as usize;
                    let run_len = end_usize.saturating_sub(prev);
                    prev = end_usize;
                    sum = sum.saturating_add(
                        estimate_flat_slice_bytes(vals, run_idx, 1).saturating_mul(run_len),
                    );
                }
                sum
            };
            let null_bytes = if vals.has_nulls() {
                total_rows.div_ceil(8)
            } else {
                0
            };
            run_ends
                .len()
                .saturating_mul(12)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Flat(f) => estimate_flat_column_bytes(f),
    }
}

pub(super) fn estimate_column_slice_bytes(col: &DecodedColumn, offset: usize, len: usize) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match col {
        DecodedColumn::Const { .. } => 64,
        DecodedColumn::Dict(_) => len.saturating_mul(4),
        DecodedColumn::Rle(r) => {
            let total = col_len.max(1);
            r.run_ends()
                .len()
                .saturating_mul(12)
                .saturating_mul(len)
                .div_ceil(total)
        }
        DecodedColumn::Flat(f) => estimate_flat_slice_bytes(f, offset, len),
    }
}

fn count_intersecting_runs(run_ends: &[u32], offset: usize, slice_end: usize) -> usize {
    if offset >= slice_end || run_ends.is_empty() {
        return 0;
    }
    let first = run_ends.partition_point(|&e| (e as usize) <= offset);
    if first >= run_ends.len() {
        return 0;
    }
    let last = run_ends
        .partition_point(|&e| (e as usize) < slice_end)
        .min(run_ends.len() - 1);
    last.saturating_sub(first).saturating_add(1)
}

/// Conservative materialized byte estimate for a slice `offset..offset + len` of `col`,
/// mirroring [`estimate_column_bytes`] for `Const`/`Dict`/`Rle`/`Flat` (including `List<Dict>`).
pub(super) fn estimate_column_slice_materialized_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match col {
        DecodedColumn::Flat(f) => estimate_flat_slice_bytes_inner(f, offset, len, true),
        DecodedColumn::Const { value, .. } => scalar_byte_len(value).saturating_mul(len),
        DecodedColumn::Dict(d) => {
            let codes = d.codes();
            let slice_end = offset.saturating_add(len).min(codes.len());
            let slice_start = offset.min(slice_end);
            let sub_codes = &codes[slice_start..slice_end];
            let sub_len = sub_codes.len();
            let vals = d.values();
            let mat_bytes = if let Some(fixed) = flat_fixed_data_bytes(vals.data(), sub_len) {
                fixed
            } else {
                match vals.data() {
                    DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                        let Some((offs, _)) = vals.data().as_utf8_raw_parts() else {
                            unreachable!("Utf8 | Utf8Raw always yields raw parts");
                        };
                        let bytes: usize = sub_codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(sub_len.saturating_mul(4))
                    }
                    DecodedFlat::Binary(b) => {
                        let offs = b.offsets();
                        let bytes: usize = sub_codes
                            .iter()
                            .map(|&c| {
                                let i = c as usize;
                                offs.get(i + 1)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_sub(offs.get(i).copied().unwrap_or(0))
                                    as usize
                            })
                            .fold(0usize, usize::saturating_add);
                        bytes.saturating_add(sub_len.saturating_mul(4))
                    }
                    _ => sub_codes
                        .iter()
                        .map(|&c| estimate_flat_slice_bytes_inner(vals, c as usize, 1, true))
                        .fold(0usize, usize::saturating_add),
                }
            };
            let null_bytes = if d.nulls().is_some() || vals.has_nulls() {
                sub_len.div_ceil(8)
            } else {
                0
            };
            sub_len
                .saturating_mul(4)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
        DecodedColumn::Rle(r) => {
            let vals = r.values();
            let run_ends = r.run_ends();
            let slice_end = offset.saturating_add(len);
            let (intersecting_runs, mat_bytes) =
                if let Some(fixed) = flat_fixed_data_bytes(vals.data(), len) {
                    (count_intersecting_runs(run_ends, offset, slice_end), fixed)
                } else {
                    let first_idx = run_ends.partition_point(|&e| (e as usize) <= offset);
                    let mut prev = if first_idx == 0 {
                        0usize
                    } else {
                        run_ends[first_idx - 1] as usize
                    };
                    let mut runs = 0usize;
                    let mut sum = 0usize;
                    for (rel_idx, &end) in run_ends[first_idx..].iter().enumerate() {
                        let run_idx = first_idx + rel_idx;
                        let end_usize = end as usize;
                        let lo = prev.max(offset);
                        let hi = end_usize.min(slice_end);
                        if hi > lo {
                            runs = runs.saturating_add(1);
                            sum = sum.saturating_add(
                                estimate_flat_slice_bytes_inner(vals, run_idx, 1, true)
                                    .saturating_mul(hi - lo),
                            );
                        }
                        prev = end_usize;
                        if prev >= slice_end {
                            break;
                        }
                    }
                    (runs, sum)
                };
            let null_bytes = if vals.has_nulls() { len.div_ceil(8) } else { 0 };
            intersecting_runs
                .saturating_mul(12)
                .saturating_add(mat_bytes)
                .saturating_add(null_bytes)
        }
    }
}

const SAMPLE_FIXED_ROWS: usize = 192;
const SAMPLE_OFFSET_COUNT: usize = 1024;
const STORED_PROBE_MAX_DEPTH: usize = 16;

/// Reusable scratch buffers for zero-allocation LZ4 stored-size probing.
#[derive(Default)]
pub(super) struct StoredProbeScratch {
    sample: Vec<u8>,
    lz4_out: Vec<u8>,
}

fn compress_sample_len(scratch: &mut StoredProbeScratch) -> usize {
    if scratch.sample.is_empty() {
        return 0;
    }
    crate::format::compress_lz4_block_into(&scratch.sample, &mut scratch.lz4_out)
        .map_or(scratch.sample.len(), <[u8]>::len)
}

fn three_windows(start: usize, len: usize, budget: usize) -> [(usize, usize); 3] {
    if len == 0 || budget == 0 {
        return [(0, 0); 3];
    }
    if len <= budget {
        return [(start, len), (0, 0), (0, 0)];
    }
    let w0 = budget.saturating_add(2) / 3;
    let w1 = budget.saturating_add(1) / 3;
    let w2 = budget / 3;
    let s0 = start;
    let s2 = if w2 > 0 {
        start.saturating_add(len - w2)
    } else {
        0
    };
    let mid_space = len.saturating_sub(w0).saturating_sub(w2);
    let s1 = if w1 > 0 {
        start
            .saturating_add(w0)
            .saturating_add(mid_space.saturating_sub(w1) / 2)
    } else {
        0
    };
    [(s0, w0), (s1, w1), (s2, w2)]
}

fn sample_delta_offsets(
    offsets: &[u32],
    start_idx: usize,
    count: usize,
    scratch: &mut StoredProbeScratch,
) -> usize {
    let max_pairs = offsets.len().saturating_sub(1);
    let start = start_idx.min(max_pairs);
    let count = count.min(max_pairs - start);
    if count == 0 {
        return 0;
    }
    let raw = count.saturating_mul(4);
    let windows = three_windows(start, count, SAMPLE_OFFSET_COUNT);
    scratch.sample.clear();
    let mut sampled = 0usize;
    for (ws, wl) in windows {
        for i in ws..ws.saturating_add(wl) {
            let delta = offsets[i + 1].saturating_sub(offsets[i]);
            scratch.sample.extend_from_slice(&delta.to_le_bytes());
            sampled = sampled.saturating_add(1);
        }
    }
    if sampled == 0 {
        return 0;
    }
    let nominal = sampled.saturating_mul(4);
    let compressed = compress_sample_len(scratch);
    let est = ((raw as u128).saturating_mul(compressed.min(nominal) as u128)
        / (nominal.max(1) as u128)) as usize;
    est.clamp(1.min(raw), raw)
}

fn sample_fixed_rows(
    total_rows: usize,
    nulls: Option<&Bitmap>,
    offset: usize,
    len: usize,
    elem_width: usize,
    write_row: impl Fn(usize, &mut Vec<u8>),
    scratch: &mut StoredProbeScratch,
) -> usize {
    let start = offset.min(total_rows);
    let len = len.min(total_rows - start);
    if len == 0 {
        return 0;
    }
    let windows = three_windows(start, len, SAMPLE_FIXED_ROWS);
    let sampled_rows: usize = windows.iter().map(|&(_, wl)| wl).sum();
    if sampled_rows == 0 {
        return 0;
    }
    scratch.sample.clear();
    let validity_bytes = if nulls.is_some() {
        sampled_rows.div_ceil(8)
    } else {
        0
    };
    if let Some(bm) = nulls {
        scratch.sample.resize(validity_bytes, 0);
        let mut bit_idx = 0usize;
        let mut non_null_rows = 0usize;
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                if bm.get(r) {
                    scratch.sample[bit_idx / 8] |= 1u8 << (bit_idx % 8);
                    non_null_rows = non_null_rows.saturating_add(1);
                }
                bit_idx = bit_idx.saturating_add(1);
            }
        }
        if len <= SAMPLE_FIXED_ROWS && non_null_rows == 0 {
            return 0;
        }
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                if bm.get(r) {
                    write_row(r, &mut scratch.sample);
                }
            }
        }
    } else {
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                write_row(r, &mut scratch.sample);
            }
        }
    }
    let raw = len
        .saturating_mul(elem_width)
        .saturating_add(if nulls.is_some() { len.div_ceil(8) } else { 0 });
    let nominal = sampled_rows
        .saturating_mul(elem_width)
        .saturating_add(validity_bytes);
    let compressed = compress_sample_len(scratch);
    let est = ((raw as u128).saturating_mul(compressed.min(nominal) as u128)
        / (nominal.max(1) as u128)) as usize;
    est.clamp(1.min(raw), raw)
}

fn sample_bool_slice(
    b: &Bitmap,
    nulls: Option<&Bitmap>,
    offset: usize,
    len: usize,
    scratch: &mut StoredProbeScratch,
) -> usize {
    let start = offset.min(b.len());
    let len = len.min(b.len() - start);
    if len == 0 {
        return 0;
    }
    let windows = three_windows(start, len, SAMPLE_FIXED_ROWS);
    let sampled_rows: usize = windows.iter().map(|&(_, wl)| wl).sum();
    if sampled_rows == 0 {
        return 0;
    }
    let raw = len
        .div_ceil(8)
        .saturating_add(if nulls.is_some() { len.div_ceil(8) } else { 0 });
    let validity_bytes = if nulls.is_some() {
        sampled_rows.div_ceil(8)
    } else {
        0
    };
    let nominal = sampled_rows.div_ceil(8).saturating_add(validity_bytes);
    scratch.sample.clear();
    if let Some(bm) = nulls {
        scratch.sample.resize(validity_bytes, 0);
        let mut bit_idx = 0usize;
        let mut non_null_rows = 0usize;
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                if bm.get(r) {
                    scratch.sample[bit_idx / 8] |= 1u8 << (bit_idx % 8);
                    non_null_rows = non_null_rows.saturating_add(1);
                }
                bit_idx = bit_idx.saturating_add(1);
            }
        }
        if len <= SAMPLE_FIXED_ROWS && non_null_rows == 0 {
            return 0;
        }
        let val_bytes = non_null_rows.div_ceil(8);
        scratch
            .sample
            .resize(validity_bytes.saturating_add(val_bytes), 0);
        let mut v_idx = 0usize;
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                if bm.get(r) {
                    if b.get(r) {
                        scratch.sample[validity_bytes + v_idx / 8] |= 1u8 << (v_idx % 8);
                    }
                    v_idx = v_idx.saturating_add(1);
                }
            }
        }
    } else {
        let val_bytes = sampled_rows.div_ceil(8);
        scratch.sample.resize(val_bytes, 0);
        let mut v_idx = 0usize;
        for (ws, wl) in windows {
            for r in ws..ws.saturating_add(wl) {
                if b.get(r) {
                    scratch.sample[v_idx / 8] |= 1u8 << (v_idx % 8);
                }
                v_idx = v_idx.saturating_add(1);
            }
        }
    }
    let compressed = compress_sample_len(scratch);
    let est = ((raw as u128).saturating_mul(compressed.min(nominal) as u128)
        / (nominal.max(1) as u128)) as usize;
    est.clamp(1.min(raw), raw)
}

fn sample_byte_buffer(
    bytes: &[u8],
    byte_lo: usize,
    byte_hi: usize,
    budget: usize,
    scratch: &mut StoredProbeScratch,
) -> usize {
    let lo = byte_lo.min(bytes.len());
    let hi = byte_hi.min(bytes.len()).max(lo);
    let span = hi - lo;
    if span == 0 {
        return 0;
    }
    let windows = three_windows(lo, span, budget);
    scratch.sample.clear();
    for (ws, wl) in windows {
        if wl > 0 {
            scratch.sample.extend_from_slice(&bytes[ws..ws + wl]);
        }
    }
    let actual_in = scratch.sample.len().max(1);
    let compressed = compress_sample_len(scratch);
    let est = ((span as u128).saturating_mul(compressed.min(actual_in) as u128)
        / (actual_in as u128)) as usize;
    est.clamp(1.min(span), span)
}

fn is_fully_inspected_all_null(nulls: Option<&Bitmap>, offset: usize, len: usize) -> bool {
    if let Some(bm) = nulls
        && len <= SAMPLE_FIXED_ROWS
    {
        return (offset..offset.saturating_add(len)).all(|r| !bm.get(r));
    }
    false
}

/// Fast, skew-proof, zero-allocation stored-size estimator for a column slice.
pub(super) fn estimate_column_slice_stored_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
    scratch: &mut StoredProbeScratch,
) -> usize {
    estimate_column_slice_stored_bytes_inner(col, offset, len, scratch, 0)
}

fn estimate_column_slice_stored_bytes_inner(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
    scratch: &mut StoredProbeScratch,
    depth: usize,
) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    let raw = estimate_column_slice_bytes(col, offset, len);
    if len == 0 || raw < 64 {
        return raw;
    }
    match col {
        DecodedColumn::Const { .. } | DecodedColumn::Rle(_) => raw,
        DecodedColumn::Dict(d) => sample_fixed_rows(
            d.codes().len(),
            d.nulls(),
            offset,
            len,
            4,
            |r, out| out.extend_from_slice(&d.codes()[r].to_le_bytes()),
            scratch,
        )
        .min(raw),
        DecodedColumn::Flat(f) => {
            let end = offset.saturating_add(len);
            let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
            match f.data() {
                DecodedFlat::Null(_) => 0,
                DecodedFlat::Bool(b) => {
                    sample_bool_slice(b, f.nulls(), offset, len, scratch).min(raw)
                }
                DecodedFlat::Int8(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    1,
                    |r, out| out.push(v[r] as u8),
                    scratch,
                )
                .min(raw),
                DecodedFlat::UInt8(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    1,
                    |r, out| out.push(v[r]),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Int16(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    2,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::UInt16(v) | DecodedFlat::Float16(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    2,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Int32(v)
                | DecodedFlat::Date32(v)
                | DecodedFlat::Time32 { values: v, .. } => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    4,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::UInt32(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    4,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Float32(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    4,
                    |r, out| out.extend_from_slice(&v[r].to_bits().to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Int64(v)
                | DecodedFlat::Date64(v)
                | DecodedFlat::Time64 { values: v, .. }
                | DecodedFlat::Timestamp { values: v, .. }
                | DecodedFlat::Duration { values: v, .. } => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    8,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::UInt64(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    8,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Float64(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    8,
                    |r, out| out.extend_from_slice(&v[r].to_bits().to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Decimal128 { values: v, .. } => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    16,
                    |r, out| out.extend_from_slice(&v[r].to_le_bytes()),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Decimal256 { values: v, .. } => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    32,
                    |r, out| out.extend_from_slice(&v[r]),
                    scratch,
                )
                .min(raw),
                DecodedFlat::Interval(v) => sample_fixed_rows(
                    v.len(),
                    f.nulls(),
                    offset,
                    len,
                    16,
                    |r, out| {
                        let iv = &v[r];
                        out.extend_from_slice(&iv.months.to_le_bytes());
                        out.extend_from_slice(&iv.days.to_le_bytes());
                        out.extend_from_slice(&iv.nanos.to_le_bytes());
                    },
                    scratch,
                )
                .min(raw),
                DecodedFlat::FixedSizeBinary(v) => {
                    let w = v.width() as usize;
                    let bytes = v.bytes();
                    sample_fixed_rows(
                        v.len(),
                        f.nulls(),
                        offset,
                        len,
                        w.max(1),
                        |r, out| out.extend_from_slice(&bytes[r * w..(r + 1) * w]),
                        scratch,
                    )
                    .min(raw)
                }
                DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                    let Some((offs, all_bytes)) = f.data().as_utf8_raw_parts() else {
                        unreachable!("Utf8 | Utf8Raw always yields raw parts");
                    };
                    let byte_lo = offs.get(offset).copied().unwrap_or(0) as usize;
                    let byte_hi = offs.get(end).copied().unwrap_or(0) as usize;
                    let span = byte_hi.saturating_sub(byte_lo);
                    if span == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let data_est = sample_byte_buffer(all_bytes, byte_lo, byte_hi, 4096, scratch);
                    let off_est =
                        sample_delta_offsets(offs, offset, len, scratch).saturating_add(null_bytes);
                    data_est.saturating_add(off_est).clamp(1.min(raw), raw)
                }
                DecodedFlat::Binary(b) => {
                    let offs = b.offsets();
                    let byte_lo = offs.get(offset).copied().unwrap_or(0) as usize;
                    let byte_hi = offs.get(end).copied().unwrap_or(0) as usize;
                    let span = byte_hi.saturating_sub(byte_lo);
                    if span == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let data_est = sample_byte_buffer(b.bytes(), byte_lo, byte_hi, 4096, scratch);
                    let off_est =
                        sample_delta_offsets(offs, offset, len, scratch).saturating_add(null_bytes);
                    data_est.saturating_add(off_est).clamp(1.min(raw), raw)
                }
                DecodedFlat::MapUtf8(m) => {
                    let offs = m.offsets();
                    let es = offs.get(offset).copied().unwrap_or(0) as usize;
                    let ee = offs.get(end).copied().unwrap_or(0) as usize;
                    let entry_count = ee.saturating_sub(es);
                    if entry_count == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let k_offs = m.keys().offsets();
                    let v_offs = m.values().offsets();
                    let ks = k_offs.get(es).copied().unwrap_or(0) as usize;
                    let ke = k_offs.get(ee).copied().unwrap_or(0) as usize;
                    let vs = v_offs.get(es).copied().unwrap_or(0) as usize;
                    let ve = v_offs.get(ee).copied().unwrap_or(0) as usize;
                    let k_est = sample_byte_buffer(m.keys().bytes(), ks, ke, 2048, scratch);
                    let v_est = sample_byte_buffer(m.values().bytes(), vs, ve, 2048, scratch);
                    let off_est = sample_delta_offsets(offs, offset, len, scratch)
                        .saturating_add(sample_delta_offsets(k_offs, es, entry_count, scratch))
                        .saturating_add(sample_delta_offsets(v_offs, es, entry_count, scratch))
                        .saturating_add(null_bytes);
                    k_est
                        .saturating_add(v_est)
                        .saturating_add(off_est)
                        .clamp(1.min(raw), raw)
                }
                DecodedFlat::List {
                    offsets, values, ..
                } => {
                    if depth >= STORED_PROBE_MAX_DEPTH {
                        return raw;
                    }
                    let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                    let e = offsets.get(end).copied().unwrap_or(0) as usize;
                    let child_len = e.saturating_sub(s);
                    if child_len == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    // Complete child recursion before using `scratch` for list offsets.
                    let val_est = estimate_column_slice_stored_bytes_inner(
                        values,
                        s,
                        child_len,
                        scratch,
                        depth + 1,
                    );
                    let off_est = sample_delta_offsets(offsets, offset, len, scratch)
                        .saturating_add(null_bytes);
                    val_est.saturating_add(off_est).clamp(1.min(raw), raw)
                }
                DecodedFlat::FixedSizeList {
                    len: list_len,
                    values,
                    ..
                } => {
                    if depth >= STORED_PROBE_MAX_DEPTH {
                        return raw;
                    }
                    let stride = *list_len as usize;
                    let s = offset.saturating_mul(stride);
                    let child_len = len.saturating_mul(stride);
                    if child_len == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let val_est = estimate_column_slice_stored_bytes_inner(
                        values,
                        s,
                        child_len,
                        scratch,
                        depth + 1,
                    );
                    val_est.saturating_add(null_bytes).clamp(1.min(raw), raw)
                }
                DecodedFlat::Map {
                    offsets,
                    keys,
                    values,
                    ..
                } => {
                    if depth >= STORED_PROBE_MAX_DEPTH {
                        return raw;
                    }
                    let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                    let e = offsets.get(end).copied().unwrap_or(0) as usize;
                    let child_len = e.saturating_sub(s);
                    if child_len == 0 && is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let k_est = estimate_column_slice_stored_bytes_inner(
                        keys,
                        s,
                        child_len,
                        scratch,
                        depth + 1,
                    );
                    let v_est = estimate_column_slice_stored_bytes_inner(
                        values,
                        s,
                        child_len,
                        scratch,
                        depth + 1,
                    );
                    let off_est = sample_delta_offsets(offsets, offset, len, scratch)
                        .saturating_add(null_bytes);
                    k_est
                        .saturating_add(v_est)
                        .saturating_add(off_est)
                        .clamp(1.min(raw), raw)
                }
                DecodedFlat::Struct { columns, .. } => {
                    if depth >= STORED_PROBE_MAX_DEPTH {
                        return raw;
                    }
                    if is_fully_inspected_all_null(f.nulls(), offset, len) {
                        return 0;
                    }
                    let mut total = null_bytes;
                    for col in columns {
                        total = total.saturating_add(estimate_column_slice_stored_bytes_inner(
                            col,
                            offset,
                            len,
                            scratch,
                            depth + 1,
                        ));
                    }
                    total.clamp(1.min(raw), raw)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum NestedPayloadTree {
    LeafPayload,
    Node {
        list_depth: u8,
        children: Vec<Option<NestedPayloadTree>>,
    },
}

pub(super) fn estimate_payload_leaf_slice_raw_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match col {
        DecodedColumn::Flat(f) => match f.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                let Some((offs, _)) = f.data().as_utf8_raw_parts() else {
                    unreachable!("Utf8 | Utf8Raw always yields raw parts");
                };
                let start = offs.get(offset).copied().unwrap_or(0) as usize;
                let end = offs.get(offset + len).copied().unwrap_or(0) as usize;
                end.saturating_sub(start)
            }
            DecodedFlat::Binary(b) => {
                let offs = b.offsets();
                let start = offs.get(offset).copied().unwrap_or(0) as usize;
                let end = offs.get(offset + len).copied().unwrap_or(0) as usize;
                end.saturating_sub(start)
            }
            _ => 0,
        },
        DecodedColumn::Const { value, .. } => match value {
            ScalarValue::Utf8(s) => s.len().saturating_mul(len),
            ScalarValue::Binary(b) => b.len().saturating_mul(len),
            _ => 0,
        },
        DecodedColumn::Dict(d) => match d.values().data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                let Some((offs, _)) = d.values().data().as_utf8_raw_parts() else {
                    unreachable!("Utf8 | Utf8Raw always yields raw parts");
                };
                let codes = d.codes();
                let end = (offset + len).min(codes.len());
                let mut acc = 0usize;
                for &code in &codes[offset.min(end)..end] {
                    acc = acc.saturating_add(crate::codec::utf8_len_at(offs, code as usize));
                }
                acc
            }
            DecodedFlat::Binary(b) => {
                let codes = d.codes();
                let end = (offset + len).min(codes.len());
                let mut acc = 0usize;
                for &code in &codes[offset.min(end)..end] {
                    if let Some(s) = b.get(code as usize) {
                        acc = acc.saturating_add(s.len());
                    }
                }
                acc
            }
            _ => 0,
        },
        DecodedColumn::Rle(r) => match r.values().data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                let Some((offs, _)) = r.values().data().as_utf8_raw_parts() else {
                    unreachable!("Utf8 | Utf8Raw always yields raw parts");
                };
                let mut acc = 0usize;
                let mut run_start = 0usize;
                let slice_end = offset.saturating_add(len);
                for (run_idx, &run_end_u32) in r.run_ends().iter().enumerate() {
                    let run_end = run_end_u32 as usize;
                    let lo = run_start.max(offset);
                    let hi = run_end.min(slice_end);
                    if hi > lo {
                        acc = acc.saturating_add(
                            crate::codec::utf8_len_at(offs, run_idx).saturating_mul(hi - lo),
                        );
                    }
                    run_start = run_end;
                    if run_start >= slice_end {
                        break;
                    }
                }
                acc
            }
            DecodedFlat::Binary(b) => {
                let mut acc = 0usize;
                let mut run_start = 0usize;
                let slice_end = offset.saturating_add(len);
                for (run_idx, &run_end_u32) in r.run_ends().iter().enumerate() {
                    let run_end = run_end_u32 as usize;
                    let lo = run_start.max(offset);
                    let hi = run_end.min(slice_end);
                    if hi > lo
                        && let Some(s) = b.get(run_idx)
                    {
                        acc = acc.saturating_add(s.len().saturating_mul(hi - lo));
                    }
                    run_start = run_end;
                    if run_start >= slice_end {
                        break;
                    }
                }
                acc
            }
            _ => 0,
        },
    }
}

fn estimate_scalar_nested_payload_bytes(val: &ScalarValue, tree: &NestedPayloadTree) -> usize {
    match tree {
        NestedPayloadTree::LeafPayload => match val {
            ScalarValue::Utf8(s) => s.len(),
            ScalarValue::Binary(b) => b.len(),
            _ => 0,
        },
        NestedPayloadTree::Node {
            list_depth,
            children,
        } => {
            if *list_depth > 0 {
                match val {
                    ScalarValue::List { values, .. } => {
                        let sub = NestedPayloadTree::Node {
                            list_depth: list_depth - 1,
                            children: children.clone(),
                        };
                        values
                            .iter()
                            .map(|v| estimate_scalar_nested_payload_bytes(v, &sub))
                            .fold(0usize, usize::saturating_add)
                    }
                    _ => 0,
                }
            } else if let ScalarValue::Struct { values, .. } = val {
                children
                    .iter()
                    .enumerate()
                    .filter_map(|(i, opt)| opt.as_ref().zip(values.get(i)))
                    .map(|(sub, v)| estimate_scalar_nested_payload_bytes(v, sub))
                    .fold(0usize, usize::saturating_add)
            } else {
                0
            }
        }
    }
}

pub(super) fn estimate_nested_payload_slice_raw_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
    tree: &NestedPayloadTree,
) -> usize {
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match tree {
        NestedPayloadTree::LeafPayload => estimate_payload_leaf_slice_raw_bytes(col, offset, len),
        NestedPayloadTree::Node {
            list_depth,
            children,
        } => {
            if *list_depth > 0 {
                match col {
                    DecodedColumn::Const { value, .. } => {
                        estimate_scalar_nested_payload_bytes(value, tree).saturating_mul(len)
                    }
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::List {
                            offsets, values, ..
                        } => {
                            let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                            let e = offsets.get(offset + len).copied().unwrap_or(s as u32) as usize;
                            let child_len = e.saturating_sub(s);
                            let sub = NestedPayloadTree::Node {
                                list_depth: list_depth - 1,
                                children: children.clone(),
                            };
                            estimate_nested_payload_slice_raw_bytes(values, s, child_len, &sub)
                        }
                        _ => 0,
                    },
                    _ => {
                        if let Ok(sliced) = col.slice(offset, len)
                            && let Ok(flat) = sliced.materialize()
                        {
                            estimate_nested_payload_slice_raw_bytes(
                                &DecodedColumn::Flat(flat),
                                0,
                                len,
                                tree,
                            )
                        } else {
                            0
                        }
                    }
                }
            } else {
                match col {
                    DecodedColumn::Const { value, .. } => {
                        estimate_scalar_nested_payload_bytes(value, tree).saturating_mul(len)
                    }
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::Struct { columns, .. } => children
                            .iter()
                            .enumerate()
                            .filter_map(|(i, opt)| opt.as_ref().zip(columns.get(i)))
                            .map(|(sub, c)| {
                                estimate_nested_payload_slice_raw_bytes(c, offset, len, sub)
                            })
                            .fold(0usize, usize::saturating_add),
                        _ => 0,
                    },
                    _ => 0,
                }
            }
        }
    }
}

pub(super) fn estimate_column_slice_non_payload_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
    tree: Option<&NestedPayloadTree>,
    materialized: bool,
) -> usize {
    let Some(tree) = tree else {
        return if materialized {
            estimate_column_slice_materialized_bytes(col, offset, len)
        } else {
            estimate_column_slice_bytes(col, offset, len)
        };
    };
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    match tree {
        NestedPayloadTree::LeafPayload => 0,
        NestedPayloadTree::Node {
            list_depth,
            children,
        } => {
            if *list_depth > 0 {
                match col {
                    DecodedColumn::Const { .. } => {
                        if materialized {
                            len.saturating_mul(4)
                        } else {
                            64
                        }
                    }
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::List {
                            offsets, values, ..
                        } => {
                            let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
                            let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                            let e = offsets.get(offset + len).copied().unwrap_or(s as u32) as usize;
                            let child_len = e.saturating_sub(s);
                            let sub = NestedPayloadTree::Node {
                                list_depth: list_depth - 1,
                                children: children.clone(),
                            };
                            let child_bytes = estimate_column_slice_non_payload_bytes(
                                values,
                                s,
                                child_len,
                                Some(&sub),
                                materialized,
                            );
                            len.saturating_mul(4)
                                .saturating_add(child_bytes)
                                .saturating_add(null_bytes)
                        }
                        _ => 0,
                    },
                    _ => 0,
                }
            } else {
                match col {
                    DecodedColumn::Const { .. } => {
                        if materialized {
                            len.saturating_mul(4)
                        } else {
                            64
                        }
                    }
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::Struct { columns, .. } => {
                            let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
                            let child_sum = columns
                                .iter()
                                .enumerate()
                                .map(|(i, c)| {
                                    let sub = children.get(i).and_then(Option::as_ref);
                                    estimate_column_slice_non_payload_bytes(
                                        c,
                                        offset,
                                        len,
                                        sub,
                                        materialized,
                                    )
                                })
                                .fold(0usize, usize::saturating_add);
                            child_sum.saturating_add(null_bytes)
                        }
                        _ => 0,
                    },
                    _ => 0,
                }
            }
        }
    }
}

pub(super) fn estimate_column_slice_non_payload_stored_bytes(
    col: &DecodedColumn,
    offset: usize,
    len: usize,
    tree: Option<&NestedPayloadTree>,
    scratch: &mut StoredProbeScratch,
) -> usize {
    let Some(tree) = tree else {
        return estimate_column_slice_stored_bytes(col, offset, len, scratch);
    };
    let col_len = col.len();
    let offset = offset.min(col_len);
    let len = len.min(col_len - offset);
    if len == 0 {
        return 0;
    }
    let raw = estimate_column_slice_non_payload_bytes(col, offset, len, Some(tree), false);
    if raw < 64 {
        return raw;
    }
    match tree {
        NestedPayloadTree::LeafPayload => 0,
        NestedPayloadTree::Node {
            list_depth,
            children,
        } => {
            if *list_depth > 0 {
                match col {
                    DecodedColumn::Const { .. } => raw,
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::List {
                            offsets, values, ..
                        } => {
                            let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
                            let s = offsets.get(offset).copied().unwrap_or(0) as usize;
                            let e = offsets.get(offset + len).copied().unwrap_or(s as u32) as usize;
                            let child_len = e.saturating_sub(s);
                            if child_len == 0 && is_fully_inspected_all_null(f.nulls(), offset, len)
                            {
                                return 0;
                            }
                            let sub = NestedPayloadTree::Node {
                                list_depth: list_depth - 1,
                                children: children.clone(),
                            };
                            let val_est = estimate_column_slice_non_payload_stored_bytes(
                                values,
                                s,
                                child_len,
                                Some(&sub),
                                scratch,
                            );
                            let off_est = sample_delta_offsets(offsets, offset, len, scratch)
                                .saturating_add(null_bytes);
                            val_est.saturating_add(off_est).clamp(1.min(raw), raw)
                        }
                        _ => raw,
                    },
                    _ => raw,
                }
            } else {
                match col {
                    DecodedColumn::Const { .. } => raw,
                    DecodedColumn::Flat(f) => match f.data() {
                        DecodedFlat::Struct { columns, .. } => {
                            if is_fully_inspected_all_null(f.nulls(), offset, len) {
                                return 0;
                            }
                            let null_bytes = if f.has_nulls() { len.div_ceil(8) } else { 0 };
                            let mut total = null_bytes;
                            for (i, c) in columns.iter().enumerate() {
                                let sub = children.get(i).and_then(Option::as_ref);
                                total = total.saturating_add(
                                    estimate_column_slice_non_payload_stored_bytes(
                                        c, offset, len, sub, scratch,
                                    ),
                                );
                            }
                            total.clamp(1.min(raw), raw)
                        }
                        _ => raw,
                    },
                    _ => raw,
                }
            }
        }
    }
}

pub(crate) fn concat_rg_column(
    dt: &PhysicalType,
    pieces: &mut Vec<DecodedColumn>,
    total_rows: usize,
) -> Result<DecodedColumn, FormatError> {
    if pieces.len() == 1
        && let Some(only) = pieces.pop()
    {
        return Ok(only);
    }
    let refs: Vec<&DecodedColumn> = pieces.iter().collect();
    concat_column_refs(dt, &refs, total_rows)
}

pub(crate) fn concat_column_refs(
    dt: &PhysicalType,
    pieces: &[&DecodedColumn],
    total_rows: usize,
) -> Result<DecodedColumn, FormatError> {
    if pieces.len() == 1 {
        return Ok(pieces[0].clone());
    }
    // Preserve DecodedColumn::Const if every piece is an identical Const.
    if let Some(DecodedColumn::Const {
        value: first_val, ..
    }) = pieces.first().copied()
        && pieces.iter().all(
            |p| matches!(p, DecodedColumn::Const { value, .. } if value.semantic_eq(first_val)),
        )
    {
        return DecodedColumn::try_new_const(first_val.clone(), total_rows);
    }

    let mut total_mat_bytes = 0usize;
    for &p in pieces {
        total_mat_bytes = total_mat_bytes
            .checked_add(logical_column_materialized_bytes(p, p.len())?)
            .ok_or(FormatError::BoundsExceeded {
                reason: "concat column size overflow",
            })?;
    }
    check_max_batch_decoded_bytes(total_mat_bytes)?;

    let mut flats = Vec::with_capacity(pieces.len());
    for &p in pieces {
        flats.push(as_flat_cow(p)?);
    }
    let flat_refs: Vec<&DecodedFlatColumn> = flats.iter().map(Cow::as_ref).collect();
    let merged = concat_flat_columns(dt, &flat_refs, total_rows)?;
    Ok(DecodedColumn::Flat(merged))
}

fn concat_copy_vec<T: Copy>(
    parts: &[&DecodedFlatColumn],
    total_rows: usize,
    extract: impl Fn(&DecodedFlat) -> Option<&[T]>,
) -> Vec<T> {
    let mut out = Vec::with_capacity(total_rows);
    for p in parts {
        if let Some(slice) = extract(p.data()) {
            out.extend_from_slice(slice);
        }
    }
    out
}

/// Concatenates flat columns of identical `PhysicalType` into one `DecodedFlatColumn`.
pub(crate) fn concat_flat_columns(
    dt: &PhysicalType,
    parts: &[&DecodedFlatColumn],
    total_rows: usize,
) -> Result<DecodedFlatColumn, FormatError> {
    if parts.len() == 1 {
        return Ok(parts[0].clone());
    }
    if matches!(dt, PhysicalType::Null) {
        return DecodedFlatColumn::try_new(DecodedFlat::Null(total_rows), None);
    }

    let has_nulls = parts.iter().any(|p| p.has_nulls());
    let nulls_bytes = if has_nulls {
        total_rows.div_ceil(64) * 8
    } else {
        0
    };
    let precheck_bytes = if matches!(dt, PhysicalType::FixedSizeList { .. }) {
        nulls_bytes
    } else {
        let data_bytes = logical_flat_data_bytes(dt, total_rows)?;
        data_bytes
            .checked_add(nulls_bytes)
            .ok_or(FormatError::BoundsExceeded {
                reason: "concat column size overflow",
            })?
    };
    check_max_batch_decoded_bytes(precheck_bytes)?;

    let nulls = if has_nulls {
        let mut bm = Bitmap::new_ones(total_rows);
        let mut pos = 0usize;
        for p in parts {
            if let Some(p_nulls) = p.nulls() {
                for i in 0..p.len() {
                    if !p_nulls.get(i) {
                        let _ = bm.set(pos + i, false);
                    }
                }
            }
            pos += p.len();
        }
        if bm.all_ones() { None } else { Some(bm) }
    } else {
        None
    };

    let data = match dt {
        PhysicalType::Null => DecodedFlat::Null(total_rows),
        PhysicalType::Bool => {
            let mut bm = Bitmap::new_zeroed(total_rows);
            let mut pos = 0usize;
            for p in parts {
                if let DecodedFlat::Bool(src) = p.data() {
                    for i in 0..p.len() {
                        if src.get(i) {
                            let _ = bm.set(pos + i, true);
                        }
                    }
                }
                pos += p.len();
            }
            DecodedFlat::Bool(bm)
        }
        PhysicalType::Int8 => DecodedFlat::Int8(concat_copy_vec(parts, total_rows, |d| match d {
            DecodedFlat::Int8(v) => Some(v.as_slice()),
            _ => None,
        })),
        PhysicalType::Int16 => {
            DecodedFlat::Int16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Int32 => {
            DecodedFlat::Int32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Int64 => {
            DecodedFlat::Int64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Int64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt8 => {
            DecodedFlat::UInt8(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt8(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt16 => {
            DecodedFlat::UInt16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt32 => {
            DecodedFlat::UInt32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::UInt64 => {
            DecodedFlat::UInt64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::UInt64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float16 => {
            DecodedFlat::Float16(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float16(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float32 => {
            DecodedFlat::Float32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Float64 => {
            DecodedFlat::Float64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Float64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Decimal128 { precision, scale } => DecodedFlat::Decimal128 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Decimal128 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Decimal256 { precision, scale } => DecodedFlat::Decimal256 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Decimal256 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            precision: *precision,
            scale: *scale,
        },
        PhysicalType::Date32 => {
            DecodedFlat::Date32(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Date32(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Date64 => {
            DecodedFlat::Date64(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Date64(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Time32(unit) => DecodedFlat::Time32 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Time32 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Time64(unit) => DecodedFlat::Time64 {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Time64 { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Timestamp { unit, tz } => DecodedFlat::Timestamp {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Timestamp { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
            tz: tz.clone(),
        },
        PhysicalType::Duration(unit) => DecodedFlat::Duration {
            values: concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Duration { values, .. } => Some(values.as_slice()),
                _ => None,
            }),
            unit: *unit,
        },
        PhysicalType::Interval => {
            DecodedFlat::Interval(concat_copy_vec(parts, total_rows, |d| match d {
                DecodedFlat::Interval(v) => Some(v.as_slice()),
                _ => None,
            }))
        }
        PhysicalType::Utf8 => {
            let all_validated = parts
                .iter()
                .all(|p| matches!(p.data(), DecodedFlat::Utf8(_)));
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_bytes = 0usize;
            for p in parts {
                if let Some((_, b)) = p.data().as_utf8_raw_parts() {
                    total_bytes =
                        total_bytes
                            .checked_add(b.len())
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "utf8 concat byte length overflow",
                            })?;
                }
            }
            let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
                reason: "utf8 concat exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total_bytes);
            for p in parts {
                if let Some((u_offs, u_bytes)) = p.data().as_utf8_raw_parts() {
                    let base =
                        u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "utf8 concat base offset exceeds u32::MAX",
                        })?;
                    bytes.extend_from_slice(u_bytes);
                    for &o in &u_offs[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "utf8 concat offset overflows u32",
                        })?);
                    }
                }
            }
            if all_validated {
                DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, bytes)?)
            } else {
                DecodedFlat::Utf8Raw(RawUtf8Buffer::try_new(offsets, bytes)?)
            }
        }
        PhysicalType::Binary => {
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_bytes = 0usize;
            for p in parts {
                if let DecodedFlat::Binary(b) = p.data() {
                    total_bytes = total_bytes.checked_add(b.bytes().len()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "binary concat byte length overflow",
                        },
                    )?;
                }
            }
            let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
                reason: "binary concat exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total_bytes);
            for p in parts {
                if let DecodedFlat::Binary(b) = p.data() {
                    let base =
                        u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "binary concat base offset exceeds u32::MAX",
                        })?;
                    bytes.extend_from_slice(b.bytes());
                    for &o in &b.offsets()[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "binary concat offset overflows u32",
                        })?);
                    }
                }
            }
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        PhysicalType::FixedSizeBinary(width) => {
            let expected_bytes =
                total_rows
                    .checked_mul(*width as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "FixedSizeBinary concat byte length overflow",
                    })?;
            let mut out = Vec::with_capacity(expected_bytes);
            for p in parts {
                if let DecodedFlat::FixedSizeBinary(v) = p.data() {
                    out.extend_from_slice(v.bytes());
                }
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(*width, out)?)
        }
        PhysicalType::List(inner) => {
            let mut offsets = Vec::with_capacity(total_rows + 1);
            offsets.push(0u32);
            let mut total_child = 0usize;
            let mut child_cols = Vec::with_capacity(parts.len());
            for p in parts {
                if let DecodedFlat::List {
                    item_type,
                    offsets: p_off,
                    values,
                } = p.data()
                {
                    if item_type != inner.as_ref() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    let base =
                        u32::try_from(total_child).map_err(|_| FormatError::BoundsExceeded {
                            reason: "list concat child offset exceeds u32::MAX",
                        })?;
                    for &o in &p_off[1..] {
                        offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                            reason: "list concat offset overflows u32",
                        })?);
                    }
                    total_child = total_child.checked_add(values.len()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "list concat child length overflow",
                        },
                    )?;
                    child_cols.push(values.as_ref());
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let merged_child = concat_column_refs(inner, &child_cols, total_child)?;
            DecodedFlat::List {
                item_type: (**inner).clone(),
                offsets,
                values: Box::new(merged_child),
            }
        }
        PhysicalType::FixedSizeList {
            item_type,
            len: list_len,
        } => {
            let total_child =
                total_rows
                    .checked_mul(*list_len as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "FixedSizeList concat child length overflow",
                    })?;
            let _ = u32::try_from(total_child).map_err(|_| FormatError::BoundsExceeded {
                reason: "FixedSizeList concat child length exceeds u32::MAX",
            })?;
            let mut child_cols = Vec::with_capacity(parts.len());
            for p in parts {
                if let DecodedFlat::FixedSizeList {
                    item_type: pi,
                    len: pl,
                    values,
                } = p.data()
                {
                    if pi != item_type.as_ref() || pl != list_len {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    child_cols.push(values.as_ref());
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let merged_values = concat_column_refs(item_type, &child_cols, total_child)?;
            DecodedFlat::FixedSizeList {
                item_type: (**item_type).clone(),
                len: *list_len,
                values: Box::new(merged_values),
            }
        }
        PhysicalType::Map {
            key_type,
            value_type,
            value_nullable,
        } => {
            if dt.is_map_utf8() {
                let mut offsets = Vec::with_capacity(total_rows + 1);
                offsets.push(0u32);
                let mut total_entries = 0usize;
                let mut key_parts = Vec::with_capacity(parts.len());
                let mut val_parts = Vec::with_capacity(parts.len());
                for p in parts {
                    if let DecodedFlat::MapUtf8(m) = p.data() {
                        let base = u32::try_from(total_entries).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "map concat entry offset exceeds u32::MAX",
                            }
                        })?;
                        for &o in &m.offsets()[1..] {
                            offsets.push(base.checked_add(o).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "map concat offset overflows u32",
                                },
                            )?);
                        }
                        total_entries = total_entries.checked_add(m.entry_count()).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "map concat entry count overflow",
                            },
                        )?;
                        key_parts.push(m.keys());
                        val_parts.push(m.values());
                    }
                }
                let keys = concat_raw_utf8_data(&key_parts)?;
                let values = concat_raw_utf8_data(&val_parts)?;
                let val_nulls = concat_entry_bitmaps(
                    parts.iter().filter_map(|p| match p.data() {
                        DecodedFlat::MapUtf8(m) => Some((m.entry_count(), m.value_nulls())),
                        _ => None,
                    }),
                    total_entries,
                );
                DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::try_new(
                    offsets, keys, values, val_nulls,
                )?))
            } else {
                let mut offsets = Vec::with_capacity(total_rows + 1);
                offsets.push(0u32);
                let mut total_entries = 0usize;
                let mut key_cols = Vec::with_capacity(parts.len());
                let mut val_cols = Vec::with_capacity(parts.len());
                for p in parts {
                    if let DecodedFlat::Map {
                        key_type: pk,
                        value_type: pv,
                        value_nullable: pn,
                        offsets: p_off,
                        keys,
                        values,
                    } = p.data()
                    {
                        if pk != key_type.as_ref()
                            || pv != value_type.as_ref()
                            || pn != value_nullable
                        {
                            return Err(FormatError::InvalidBatch {
                                reason: "concat column data type mismatch",
                            });
                        }
                        let base = u32::try_from(total_entries).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "map concat entry offset exceeds u32::MAX",
                            }
                        })?;
                        for &o in &p_off[1..] {
                            offsets.push(base.checked_add(o).ok_or(
                                FormatError::BoundsExceeded {
                                    reason: "map concat offset overflows u32",
                                },
                            )?);
                        }
                        total_entries = total_entries.checked_add(keys.len()).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "map concat entry count overflow",
                            },
                        )?;
                        key_cols.push(keys.as_ref());
                        val_cols.push(values.as_ref());
                    } else {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                }
                let merged_keys = concat_column_refs(key_type, &key_cols, total_entries)?;
                let merged_vals = concat_column_refs(value_type, &val_cols, total_entries)?;
                DecodedFlat::Map {
                    key_type: (**key_type).clone(),
                    value_type: (**value_type).clone(),
                    value_nullable: *value_nullable,
                    offsets,
                    keys: Box::new(merged_keys),
                    values: Box::new(merged_vals),
                }
            }
        }
        PhysicalType::Struct(fields) => {
            let mut col_parts: Vec<Vec<&DecodedColumn>> =
                vec![Vec::with_capacity(parts.len()); fields.len()];
            for p in parts {
                if let DecodedFlat::Struct {
                    fields: pf,
                    columns: pc,
                    ..
                } = p.data()
                {
                    if pf != fields || pc.len() != fields.len() {
                        return Err(FormatError::InvalidBatch {
                            reason: "concat column data type mismatch",
                        });
                    }
                    for (idx, c) in pc.iter().enumerate() {
                        col_parts[idx].push(c);
                    }
                } else {
                    return Err(FormatError::InvalidBatch {
                        reason: "concat column data type mismatch",
                    });
                }
            }
            let mut merged_cols = Vec::with_capacity(fields.len());
            for (idx, f) in fields.iter().enumerate() {
                merged_cols.push(concat_column_refs(
                    &f.data_type,
                    &col_parts[idx],
                    total_rows,
                )?);
            }
            DecodedFlat::Struct {
                fields: fields.clone(),
                columns: merged_cols,
                row_count: total_rows,
            }
        }
    };

    DecodedFlatColumn::try_new(data, nulls)
}

fn concat_raw_utf8_data(parts: &[&RawUtf8Buffer]) -> Result<RawUtf8Buffer, FormatError> {
    let total_rows: usize = parts.iter().map(|p| p.len()).sum();
    let total_bytes = parts.iter().try_fold(0usize, |acc, p| {
        acc.checked_add(p.bytes().len())
            .ok_or(FormatError::BoundsExceeded {
                reason: "utf8 concat byte length overflow",
            })
    })?;
    let _ = u32::try_from(total_bytes).map_err(|_| FormatError::BoundsExceeded {
        reason: "utf8 concat exceeds u32::MAX",
    })?;
    let mut offsets = Vec::with_capacity(total_rows + 1);
    offsets.push(0u32);
    let mut bytes = Vec::with_capacity(total_bytes);
    for p in parts {
        let base = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "utf8 concat base offset exceeds u32::MAX",
        })?;
        bytes.extend_from_slice(p.bytes());
        for &o in &p.offsets()[1..] {
            offsets.push(base.checked_add(o).ok_or(FormatError::BoundsExceeded {
                reason: "utf8 concat offset overflows u32",
            })?);
        }
    }
    RawUtf8Buffer::try_new(offsets, bytes)
}

fn concat_entry_bitmaps<'a>(
    parts: impl Iterator<Item = (usize, Option<&'a Bitmap>)> + Clone,
    total_len: usize,
) -> Option<Bitmap> {
    let any_nulls = parts.clone().any(|(_, bm)| bm.is_some());
    if !any_nulls {
        return None;
    }
    let mut out = Bitmap::new_ones(total_len);
    let mut pos = 0usize;
    for (len, bm) in parts {
        if let Some(b) = bm {
            for i in 0..len {
                if !b.get(i) {
                    let _ = out.set(pos + i, false);
                }
            }
        }
        pos += len;
    }
    if out.all_ones() { None } else { Some(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_flat_fixed_size_list_const_null_children_stays_o1() {
        let dt = PhysicalType::FixedSizeList {
            item_type: Box::new(PhysicalType::Int64),
            len: 65_536,
        };
        let make_part = || {
            let child =
                DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::Int64), 300 * 65_536)
                    .unwrap();
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeList {
                    item_type: PhysicalType::Int64,
                    len: 65_536,
                    values: Box::new(child),
                },
                None,
            )
            .unwrap()
        };
        let p1 = make_part();
        let p2 = make_part();
        let merged = concat_flat_columns(&dt, &[&p1, &p2], 600).unwrap();
        assert_eq!(merged.len(), 600);
        match merged.data() {
            DecodedFlat::FixedSizeList { values, len, .. } => {
                assert_eq!(*len, 65_536);
                assert!(matches!(
                    values.as_ref(),
                    DecodedColumn::Const {
                        value: ScalarValue::Null(PhysicalType::Int64),
                        len: 39_321_600, // 600 * 65_536
                    }
                ));
            }
            other => panic!("expected FixedSizeList, got {other:?}"),
        }
    }
}
