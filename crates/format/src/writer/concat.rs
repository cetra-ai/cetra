//! Column concatenation and slice size estimation helpers for Row Group buffering.

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::column::{
    DecodedColumn, DecodedFlat, concat_column_refs, estimate_column_slice_bytes,
    estimate_column_slice_materialized_bytes,
};
#[cfg(test)]
use crate::column::{DecodedFlatColumn, concat_flat_columns};
use crate::types::PhysicalType;
use crate::types::ScalarValue;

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
