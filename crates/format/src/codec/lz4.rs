//! Pure-Rust raw-block LZ4 fast encoder.
//!
//! Algorithm ported from Yann Collet's `liblz4` (`lz4.c`, BSD-2-Clause license):
//! Copyright (c) 2011-2020, Yann Collet.
//!
//! Redistribution and use in source and binary forms, with or without modification,
//! are permitted provided that the following conditions are met:
//!
//! * Redistributions of source code must retain the above copyright notice, this
//!   list of conditions and the following disclaimer.
//!
//! * Redistributions in binary form must reproduce the above copyright notice, this
//!   list of conditions and the following disclaimer in the documentation and/or
//!   other materials provided with the distribution.
//!
//! THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
//! ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
//! WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
//! DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
//! ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
//! (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
//! LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
//! ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
//! (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
//! SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

use std::cell::RefCell;

/// Default LZ4 acceleration factor (`1`, best fast-mode compression ratio).
pub(crate) const ACCEL_DEFAULT: i32 = 1;

/// Maximum LZ4 acceleration factor (`65_537`, matching `LZ4_ACCELERATION_MAX`).
const ACCEL_MAX: i32 = 65_537;

/// Maximum raw LZ4 block input size (`0x7E00_0000`, matching `LZ4_MAX_INPUT_SIZE`).
const MAX_INPUT_SIZE: usize = 0x7E00_0000;

/// Error returned when raw LZ4 block compression cannot complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Lz4CompressError {
    /// Input length exceeds [`MAX_INPUT_SIZE`].
    #[error("lz4 input exceeds max compressed size")]
    InputTooLarge,
    /// Destination slice is too small to hold the compressed block.
    #[error("lz4 output buffer too small")]
    OutputTooSmall,
}

const MINMATCH: usize = 4;
const LASTLITERALS: usize = 5;
const MFLIMIT: usize = 12;
const MIN_LENGTH: usize = MFLIMIT + 1;
const LZ4_64K_LIMIT: usize = 65_536 + (MFLIMIT - 1);
const DISTANCE_MAX: usize = 65_535;
const SKIP_TRIGGER: u32 = 6;
const RUN_MASK: usize = 15;
const ML_MASK: usize = 15;
const ML_BITS: u32 = 4;
const HASH_LOG_U32: u32 = 12;
const TABLE_LEN_U32: usize = 4096;
const HASH_LOG_U16: u32 = 13;
const TABLE_LEN_U16: usize = 8192;
const CLEAR_TABLE_THRESHOLD: usize = 8192;
const PRIME4: u32 = 2_654_435_761;
#[cfg(target_pointer_width = "64")]
const PRIME5: u64 = 889_523_592_379;

struct Lz4FastState {
    table_u32: Box<[u32; TABLE_LEN_U32]>,
    u32_dirty: bool,
    table_u16: Box<[u16; TABLE_LEN_U16]>,
    offset_u16: u32,
    u16_dirty: bool,
}

impl Lz4FastState {
    fn new() -> Self {
        Self {
            table_u32: Box::new([0u32; TABLE_LEN_U32]),
            u32_dirty: false,
            table_u16: Box::new([0u16; TABLE_LEN_U16]),
            offset_u16: 0,
            u16_dirty: false,
        }
    }

    fn prepare_u32(&mut self) {
        if self.u32_dirty {
            self.table_u32.fill(0);
        } else {
            self.u32_dirty = true;
        }
    }

    fn prepare_u16(&mut self, input_len: usize) -> u16 {
        let len_u32 = input_len as u32;
        if !self.u16_dirty {
            self.u16_dirty = true;
            self.offset_u16 = len_u32;
            return 0;
        }
        if input_len >= CLEAR_TABLE_THRESHOLD || self.offset_u16.saturating_add(len_u32) >= 0xFFFF {
            self.table_u16.fill(0);
            self.offset_u16 = len_u32;
            return 0;
        }
        let start = self.offset_u16 as u16;
        self.offset_u16 += len_u32;
        start
    }
}

thread_local! {
    static STATE: RefCell<Lz4FastState> = RefCell::new(Lz4FastState::new());
}

/// Returns the worst-case compressed size for `input_size`, or `0` if `input_size > MAX_INPUT_SIZE`.
#[must_use]
pub(crate) const fn max_compressed_size(input_size: usize) -> usize {
    if input_size > MAX_INPUT_SIZE {
        0
    } else {
        input_size + (input_size / 255) + 16
    }
}

/// Compresses `src` into `dst` as a raw LZ4 block using `acceleration` (clamped to
/// `ACCEL_DEFAULT..=ACCEL_MAX`, matching `liblz4`'s `LZ4_clampAcceleration`), reusing
/// thread-local hash tables (`fastReset`). Returns the number of compressed bytes written.
///
/// For `src.is_empty()`, writes nothing and returns `Ok(0)`.
pub(crate) fn compress_fast(
    src: &[u8],
    dst: &mut [u8],
    acceleration: i32,
) -> Result<usize, Lz4CompressError> {
    if src.is_empty() {
        return Ok(0);
    }
    let bound = max_compressed_size(src.len());
    if bound == 0 {
        return Err(Lz4CompressError::InputTooLarge);
    }
    if dst.is_empty() {
        return Err(Lz4CompressError::OutputTooSmall);
    }

    let accel = clamp_accel(acceleration);
    let limited = dst.len() < bound;

    let mut run = |state: &mut Lz4FastState| {
        if src.len() < LZ4_64K_LIMIT {
            let start_index = state.prepare_u16(src.len());
            match (limited, start_index != 0) {
                (false, false) => {
                    compress_u16::<false, false>(src, dst, &mut state.table_u16, start_index, accel)
                }
                (false, true) => {
                    compress_u16::<false, true>(src, dst, &mut state.table_u16, start_index, accel)
                }
                (true, false) => {
                    compress_u16::<true, false>(src, dst, &mut state.table_u16, start_index, accel)
                }
                (true, true) => {
                    compress_u16::<true, true>(src, dst, &mut state.table_u16, start_index, accel)
                }
            }
        } else {
            state.prepare_u32();
            if limited {
                compress_u32::<true>(src, dst, &mut state.table_u32, accel)
            } else {
                compress_u32::<false>(src, dst, &mut state.table_u32, accel)
            }
        }
    };

    match STATE.try_with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => Some(run(&mut guard)),
        Err(_) => None,
    }) {
        Ok(Some(res)) => res,
        Ok(None) | Err(_) => {
            let mut local = Lz4FastState::new();
            run(&mut local)
        }
    }
}

/// Compresses `src` as a raw LZ4 block and appends the compressed bytes to `out`.
///
/// Reserves `max_compressed_size(src.len())` bytes up front and truncates `out` to the
/// exact compressed length. For `src.is_empty()`, leaves `out` unchanged and returns `Ok(0)`.
pub(crate) fn compress_fast_to_vec(
    src: &[u8],
    out: &mut Vec<u8>,
    acceleration: i32,
) -> Result<usize, Lz4CompressError> {
    if src.is_empty() {
        return Ok(0);
    }
    let bound = max_compressed_size(src.len());
    if bound == 0 {
        return Err(Lz4CompressError::InputTooLarge);
    }
    let base = out.len();
    out.reserve(bound);
    out.resize(base + bound, 0);
    match compress_fast(src, &mut out[base..], acceleration) {
        Ok(n) => {
            out.truncate(base + n);
            Ok(n)
        }
        Err(err) => {
            out.truncate(base);
            Err(err)
        }
    }
}

#[inline(always)]
fn clamp_accel(accel: i32) -> u32 {
    if accel < ACCEL_DEFAULT {
        ACCEL_DEFAULT as u32
    } else if accel > ACCEL_MAX {
        ACCEL_MAX as u32
    } else {
        accel as u32
    }
}

#[inline(always)]
fn hash4_u16(b: &[u8]) -> usize {
    let seq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    ((seq.wrapping_mul(PRIME4)) >> (32 - HASH_LOG_U16)) as usize & (TABLE_LEN_U16 - 1)
}

#[inline(always)]
fn hash4_and_seq_u16(b: &[u8]) -> (usize, u32) {
    let seq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let h = ((seq.wrapping_mul(PRIME4)) >> (32 - HASH_LOG_U16)) as usize & (TABLE_LEN_U16 - 1);
    (h, seq)
}

#[inline(always)]
fn hash5_u32(b: &[u8]) -> usize {
    #[cfg(target_pointer_width = "64")]
    {
        let seq = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        (((seq << 24).wrapping_mul(PRIME5)) >> (64 - HASH_LOG_U32)) as usize & (TABLE_LEN_U32 - 1)
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let seq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        ((seq.wrapping_mul(PRIME4)) >> (32 - HASH_LOG_U32)) as usize & (TABLE_LEN_U32 - 1)
    }
}

#[inline(always)]
fn hash5_and_seq_u32(b: &[u8]) -> (usize, u32) {
    #[cfg(target_pointer_width = "64")]
    {
        let v = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        let h = (((v << 24).wrapping_mul(PRIME5)) >> (64 - HASH_LOG_U32)) as usize
            & (TABLE_LEN_U32 - 1);
        (h, v as u32)
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let seq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let h = ((seq.wrapping_mul(PRIME4)) >> (32 - HASH_LOG_U32)) as usize & (TABLE_LEN_U32 - 1);
        (h, seq)
    }
}

#[inline(always)]
fn count_match(src: &[u8], p_in: usize, p_match: usize, match_limit: usize) -> usize {
    let a = &src[p_in..match_limit];
    let len = a.len();
    let b = &src[p_match..p_match + len];
    let mut n = 0usize;
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (&xa, &xb) in ca.iter().zip(cb.iter()) {
        let va = u64::from_le_bytes(xa);
        let vb = u64::from_le_bytes(xb);
        let diff = va ^ vb;
        if diff != 0 {
            return n + (diff.trailing_zeros() >> 3) as usize;
        }
        n += 8;
    }
    for (&ba, &bb) in ra.iter().zip(rb.iter()) {
        if ba != bb {
            break;
        }
        n += 1;
    }
    n
}

#[cold]
#[inline(never)]
fn copy_literals_cold(dst: &mut [u8], op: usize, src: &[u8], anchor: usize, lit_len: usize) {
    dst[op..op + lit_len].copy_from_slice(&src[anchor..anchor + lit_len]);
}

#[inline(always)]
fn copy_literals(dst: &mut [u8], op: usize, src: &[u8], anchor: usize, lit_len: usize) {
    if lit_len <= 8 {
        if let (Some(d), Some(s)) = (dst.get_mut(op..op + 8), src.get(anchor..anchor + 8)) {
            d.copy_from_slice(s);
            return;
        }
    } else if lit_len <= 16
        && let (Some(d), Some(s)) = (dst.get_mut(op..op + 16), src.get(anchor..anchor + 16))
    {
        d.copy_from_slice(s);
        return;
    }
    copy_literals_cold(dst, op, src, anchor, lit_len);
}

#[cold]
#[inline(never)]
fn write_len_bytes(dst: &mut [u8], mut op: usize, mut rem: usize) -> usize {
    while rem >= 4 * 255 {
        dst[op..op + 4].copy_from_slice(&[255; 4]);
        op += 4;
        rem -= 4 * 255;
    }
    while rem >= 255 {
        dst[op] = 255;
        op += 1;
        rem -= 255;
    }
    dst[op] = rem as u8;
    op + 1
}

#[inline(always)]
fn encode_last_literals<const LIMITED: bool>(
    src: &[u8],
    anchor: usize,
    dst: &mut [u8],
    mut op: usize,
) -> Result<usize, Lz4CompressError> {
    let last_run = src.len() - anchor;
    if LIMITED && op + last_run + 1 + (last_run + 255 - RUN_MASK) / 255 > dst.len() {
        return Err(Lz4CompressError::OutputTooSmall);
    }
    if last_run >= RUN_MASK {
        dst[op] = (RUN_MASK as u8) << ML_BITS;
        op = write_len_bytes(dst, op + 1, last_run - RUN_MASK);
    } else {
        dst[op] = (last_run as u8) << ML_BITS;
        op += 1;
    }
    dst[op..op + last_run].copy_from_slice(&src[anchor..anchor + last_run]);
    Ok(op + last_run)
}

fn compress_u32<const LIMITED: bool>(
    src: &[u8],
    dst: &mut [u8],
    table: &mut [u32; TABLE_LEN_U32],
    accel: u32,
) -> Result<usize, Lz4CompressError> {
    if src.len() < MIN_LENGTH {
        return encode_last_literals::<LIMITED>(src, 0, dst, 0);
    }

    let mflimit_plus_one = src.len() - MFLIMIT + 1;
    let match_limit = src.len() - LASTLITERALS;
    let mut anchor: usize = 0;
    let mut op: usize = 0;

    table[hash5_u32(&src[0..8])] = 0;
    let mut ip: usize = 1;
    let (mut forward_h, mut forward_seq) = hash5_and_seq_u32(&src[ip..ip + 8]);

    'outer: loop {
        let mut forward_ip = ip;
        let mut step: usize = 1;
        let mut search_match_nb = accel << SKIP_TRIGGER;
        let mut match_pos: usize;

        loop {
            let h = forward_h;
            let seq = forward_seq;
            ip = forward_ip;
            let match_idx = table[h];
            forward_ip += step;
            step = (search_match_nb >> SKIP_TRIGGER) as usize;
            search_match_nb += 1;
            let Some(fwd) = src.get(forward_ip..forward_ip + (MFLIMIT - 1)) else {
                break 'outer;
            };
            (forward_h, forward_seq) = hash5_and_seq_u32(fwd);
            table[h] = ip as u32;

            let cand = match_idx as usize;
            if let Some(m4) = src.get(cand..cand + 4)
                && u32::from_le_bytes([m4[0], m4[1], m4[2], m4[3]]) == seq
                && cand < ip
                && ip - cand <= DISTANCE_MAX
            {
                match_pos = cand;
                break;
            }
        }

        while ip > anchor && match_pos > 0 && src[ip - 1] == src[match_pos - 1] {
            ip -= 1;
            match_pos -= 1;
        }

        let lit_len = ip - anchor;
        let mut token_pos = op;
        op += 1;
        if LIMITED && op + lit_len + (2 + 1 + LASTLITERALS) + (lit_len / 255) > dst.len() {
            return Err(Lz4CompressError::OutputTooSmall);
        }
        if lit_len >= RUN_MASK {
            dst[token_pos] = (RUN_MASK as u8) << ML_BITS;
            op = write_len_bytes(dst, op, lit_len - RUN_MASK);
        } else {
            dst[token_pos] = (lit_len as u8) << ML_BITS;
        }
        copy_literals(dst, op, src, anchor, lit_len);
        op += lit_len;

        loop {
            let offset = (ip - match_pos) as u16;
            dst[op..op + 2].copy_from_slice(&offset.to_le_bytes());
            op += 2;

            let match_code = count_match(src, ip + MINMATCH, match_pos + MINMATCH, match_limit);
            ip += match_code + MINMATCH;
            if LIMITED && op + (1 + LASTLITERALS) + (match_code + 240) / 255 > dst.len() {
                return Err(Lz4CompressError::OutputTooSmall);
            }
            if match_code >= ML_MASK {
                dst[token_pos] += ML_MASK as u8;
                op = write_len_bytes(dst, op, match_code - ML_MASK);
            } else {
                dst[token_pos] += match_code as u8;
            }

            anchor = ip;
            if ip >= mflimit_plus_one {
                break 'outer;
            }

            table[hash5_u32(&src[ip - 2..ip + 6])] = (ip - 2) as u32;

            let (h, seq) = hash5_and_seq_u32(&src[ip..ip + 8]);
            let match_idx = table[h];
            table[h] = ip as u32;

            let cand = match_idx as usize;
            if let Some(m4) = src.get(cand..cand + 4)
                && u32::from_le_bytes([m4[0], m4[1], m4[2], m4[3]]) == seq
                && cand < ip
                && ip - cand <= DISTANCE_MAX
            {
                token_pos = op;
                dst[op] = 0;
                op += 1;
                match_pos = cand;
                continue;
            }

            ip += 1;
            (forward_h, forward_seq) = hash5_and_seq_u32(&src[ip..ip + 8]);
            break;
        }
    }

    encode_last_literals::<LIMITED>(src, anchor, dst, op)
}

fn compress_u16<const LIMITED: bool, const DICT_SMALL: bool>(
    src: &[u8],
    dst: &mut [u8],
    table: &mut [u16; TABLE_LEN_U16],
    start_index: u16,
    accel: u32,
) -> Result<usize, Lz4CompressError> {
    if src.len() < MIN_LENGTH {
        return encode_last_literals::<LIMITED>(src, 0, dst, 0);
    }

    let start_idx: u16 = if DICT_SMALL { start_index } else { 0 };
    let mflimit_plus_one = src.len() - MFLIMIT + 1;
    let match_limit = src.len() - LASTLITERALS;
    let mut anchor: usize = 0;
    let mut op: usize = 0;

    table[hash4_u16(&src[0..4])] = start_idx;
    let mut ip: usize = 1;
    let (mut forward_h, mut forward_seq) = hash4_and_seq_u16(&src[ip..ip + 4]);

    'outer: loop {
        let mut forward_ip = ip;
        let mut step: usize = 1;
        let mut search_match_nb = accel << SKIP_TRIGGER;
        let mut match_pos: usize;

        loop {
            let h = forward_h;
            let seq = forward_seq;
            ip = forward_ip;
            let cur_idx = start_idx + ip as u16;
            let match_idx = table[h];
            forward_ip += step;
            step = (search_match_nb >> SKIP_TRIGGER) as usize;
            search_match_nb += 1;
            let Some(fwd) = src.get(forward_ip..forward_ip + (MFLIMIT - 1)) else {
                break 'outer;
            };
            (forward_h, forward_seq) = hash4_and_seq_u16(fwd);
            table[h] = cur_idx;

            if DICT_SMALL && match_idx < start_idx {
                continue;
            }
            let cand = usize::from(match_idx - start_idx);
            if let Some(m4) = src.get(cand..cand + 4)
                && u32::from_le_bytes([m4[0], m4[1], m4[2], m4[3]]) == seq
                && cand < ip
            {
                match_pos = cand;
                break;
            }
        }

        while ip > anchor && match_pos > 0 && src[ip - 1] == src[match_pos - 1] {
            ip -= 1;
            match_pos -= 1;
        }

        let lit_len = ip - anchor;
        let mut token_pos = op;
        op += 1;
        if LIMITED && op + lit_len + (2 + 1 + LASTLITERALS) + (lit_len / 255) > dst.len() {
            return Err(Lz4CompressError::OutputTooSmall);
        }
        if lit_len >= RUN_MASK {
            dst[token_pos] = (RUN_MASK as u8) << ML_BITS;
            op = write_len_bytes(dst, op, lit_len - RUN_MASK);
        } else {
            dst[token_pos] = (lit_len as u8) << ML_BITS;
        }
        copy_literals(dst, op, src, anchor, lit_len);
        op += lit_len;

        loop {
            let offset = (ip - match_pos) as u16;
            dst[op..op + 2].copy_from_slice(&offset.to_le_bytes());
            op += 2;

            let match_code = count_match(src, ip + MINMATCH, match_pos + MINMATCH, match_limit);
            ip += match_code + MINMATCH;
            if LIMITED && op + (1 + LASTLITERALS) + (match_code + 240) / 255 > dst.len() {
                return Err(Lz4CompressError::OutputTooSmall);
            }
            if match_code >= ML_MASK {
                dst[token_pos] += ML_MASK as u8;
                op = write_len_bytes(dst, op, match_code - ML_MASK);
            } else {
                dst[token_pos] += match_code as u8;
            }

            anchor = ip;
            if ip >= mflimit_plus_one {
                break 'outer;
            }

            table[hash4_u16(&src[ip - 2..ip + 2])] = start_idx + (ip - 2) as u16;

            let (h, seq) = hash4_and_seq_u16(&src[ip..ip + 4]);
            let match_idx = table[h];
            table[h] = start_idx + ip as u16;

            if !DICT_SMALL || match_idx >= start_idx {
                let cand = usize::from(match_idx - start_idx);
                if let Some(m4) = src.get(cand..cand + 4)
                    && u32::from_le_bytes([m4[0], m4[1], m4[2], m4[3]]) == seq
                    && cand < ip
                {
                    token_pos = op;
                    dst[op] = 0;
                    op += 1;
                    match_pos = cand;
                    continue;
                }
            }

            ip += 1;
            (forward_h, forward_seq) = hash4_and_seq_u16(&src[ip..ip + 4]);
            break;
        }
    }

    encode_last_literals::<LIMITED>(src, anchor, dst, op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn assert_roundtrips(src: &[u8], accel: i32) {
        let bound = max_compressed_size(src.len());
        let mut dst = vec![0u8; bound];
        let n = compress_fast(src, &mut dst, accel).unwrap();
        if src.is_empty() {
            assert_eq!(n, 0);
            return;
        }
        assert!(n > 0 && n <= bound);
        let decoded = lz4_flex::block::decompress(&dst[..n], src.len()).unwrap();
        assert_eq!(decoded, src);
    }

    fn make_pseudo_random(len: usize, mut seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            out.push((seed >> 32) as u8);
        }
        out
    }

    fn make_json_otlp_payload(target_len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(target_len + 512);
        let mut idx = 0usize;
        while out.len() < target_len {
            let line = format!(
                "{{\"trace_id\":\"0123456789abcdef0123456789abcdef\",\"span_id\":\"{:016x}\",\"name\":\"llm.chat.completions\",\"model\":\"gpt-4o-mini\",\"input_tokens\":{},\"output_tokens\":{},\"status\":\"OK\",\"attributes\":{{\"gen_ai.system\":\"openai\",\"http.route\":\"/v1/chat/completions\",\"user.tier\":\"pro\"}}}}\n",
                idx,
                120 + (idx % 97),
                45 + (idx % 53),
            );
            out.extend_from_slice(line.as_bytes());
            idx += 1;
        }
        out.truncate(target_len);
        out
    }

    #[test]
    fn empty_and_tiny_inputs_roundtrip() {
        for len in 0..=32 {
            let zeros = vec![0u8; len];
            assert_roundtrips(&zeros, ACCEL_DEFAULT);

            let pattern: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(31)).collect();
            assert_roundtrips(&pattern, ACCEL_DEFAULT);
            assert_roundtrips(&pattern, 3);
        }
    }

    #[test]
    fn boundaries_around_64k_limit_roundtrip() {
        #[cfg(miri)]
        let boundary_lens: &[usize] = &[65_535, 65_547, 65_548];
        #[cfg(not(miri))]
        let boundary_lens: Vec<usize> = (65_530..=65_560).collect();

        for &len in &boundary_lens[..] {
            let data = make_json_otlp_payload(len);
            assert_roundtrips(&data, ACCEL_DEFAULT);
            assert_roundtrips(&data, 3);
        }
        #[cfg(not(miri))]
        for len in [128 * 1024, 256 * 1024] {
            let data = make_json_otlp_payload(len);
            assert_roundtrips(&data, ACCEL_DEFAULT);
            assert_roundtrips(&data, 3);
        }
    }

    #[test]
    fn u16_64k_followed_by_small_input_never_reads_stale_entries() {
        let large_u16_a = make_json_otlp_payload(65_536);
        let large_u16_b = make_json_otlp_payload(65_546);
        let small = b"small-payload-with-repeat-small-payload-with-repeat-tail".to_vec();

        assert_roundtrips(&large_u16_a, ACCEL_DEFAULT);
        assert_roundtrips(&small, ACCEL_DEFAULT);
        assert_roundtrips(&large_u16_b, ACCEL_DEFAULT);
        assert_roundtrips(&small, ACCEL_DEFAULT);
    }

    #[test]
    fn u16_dict_small_matches_cleared_table_output_deterministically() {
        let small = make_json_otlp_payload(768);
        let bound = max_compressed_size(small.len());

        let mut fresh_state = Lz4FastState::new();
        let start0 = fresh_state.prepare_u16(small.len());
        assert_eq!(start0, 0);
        let mut out_fresh = vec![0u8; bound];
        let n_fresh = compress_u16::<false, false>(
            &small,
            &mut out_fresh,
            &mut fresh_state.table_u16,
            start0,
            1,
        )
        .unwrap();

        // Prime state with a distinct prior <8 KiB call so the next call reuses the table with
        // DICT_SMALL = true (start_index > 0).
        let primer = make_pseudo_random(512, 0xCAFE_BABE_DEAD_BEEF);
        let mut primed_state = Lz4FastState::new();
        let primer_start = primed_state.prepare_u16(primer.len());
        assert_eq!(primer_start, 0);
        let mut out_primer = vec![0u8; max_compressed_size(primer.len())];
        compress_u16::<false, false>(
            &primer,
            &mut out_primer,
            &mut primed_state.table_u16,
            primer_start,
            1,
        )
        .unwrap();

        let start_small = primed_state.prepare_u16(small.len());
        assert_ne!(start_small, 0);
        let mut out_dict_small = vec![0u8; bound];
        let n_dict_small = compress_u16::<false, true>(
            &small,
            &mut out_dict_small,
            &mut primed_state.table_u16,
            start_small,
            1,
        )
        .unwrap();

        assert_eq!(n_fresh, n_dict_small);
        assert_eq!(&out_fresh[..n_fresh], &out_dict_small[..n_dict_small]);
        let decoded =
            lz4_flex::block::decompress(&out_dict_small[..n_dict_small], small.len()).unwrap();
        assert_eq!(decoded, small);
    }

    #[test]
    fn u32_exact_distance_max_and_resume_boundary() {
        // 1. Exact DISTANCE_MAX (65_535) match in byU32 search.
        let total = 70_000usize;
        let mut buf_exact = make_pseudo_random(total, 0x1111_2222_3333_4444);
        let pat_a = b"EXACT_DIST_MAX_MATCH_PATTERN_0123456789!";
        let pos0 = 200usize;
        let pos1 = pos0 + DISTANCE_MAX;
        buf_exact[pos0..pos0 + pat_a.len()].copy_from_slice(pat_a);
        // Reset skip-step right before pos1 via a local match so forward_ip reaches pos1 with step = 1.
        let pre_match = b"RESET_STEP_LOCAL_MATCH";
        buf_exact[pos1 - 64..pos1 - 64 + pre_match.len()].copy_from_slice(pre_match);
        buf_exact[pos1 - 32..pos1 - 32 + pre_match.len()].copy_from_slice(pre_match);
        buf_exact[pos1..pos1 + pat_a.len()].copy_from_slice(pat_a);

        let mut dst = vec![0u8; max_compressed_size(buf_exact.len())];
        let n = compress_fast(&buf_exact, &mut dst, ACCEL_DEFAULT).unwrap();
        let decoded = lz4_flex::block::decompress(&dst[..n], buf_exact.len()).unwrap();
        assert_eq!(decoded, buf_exact);

        // Verify a match at DISTANCE_MAX (offset = 0xFFFF) was actually emitted in the block.
        assert!(
            dst[..n]
                .windows(2)
                .any(|w| u16::from_le_bytes([w[0], w[1]]) == DISTANCE_MAX as u16)
        );

        // 2. Match at DISTANCE_MAX + 1 (65_536) in byU32 search must NOT match across >65_535.
        let mut buf_over = make_pseudo_random(total, 0x5555_6666_7777_8888);
        let pos1_over = pos0 + DISTANCE_MAX + 1;
        buf_over[pos0..pos0 + pat_a.len()].copy_from_slice(pat_a);
        buf_over[pos1_over - 64..pos1_over - 64 + pre_match.len()].copy_from_slice(pre_match);
        buf_over[pos1_over - 32..pos1_over - 32 + pre_match.len()].copy_from_slice(pre_match);
        buf_over[pos1_over..pos1_over + pat_a.len()].copy_from_slice(pat_a);

        let mut dst_over = vec![0u8; max_compressed_size(buf_over.len())];
        let n_over = compress_fast(&buf_over, &mut dst_over, ACCEL_DEFAULT).unwrap();
        let decoded_over =
            lz4_flex::block::decompress(&dst_over[..n_over], buf_over.len()).unwrap();
        assert_eq!(decoded_over, buf_over);
        // The second pat_a at pos1_over could not match pos0, so it remains as literals in output.
        assert!(dst_over[..n_over].windows(pat_a.len()).any(|w| w == pat_a));

        // 3. _resume at exact DISTANCE_MAX (65_535):
        // Trigger a local match ending right at ip = 66_000, while cand = ip - 65_535 was indexed
        // during the earlier scan and shares a 24-byte sequence starting at ip_target.
        let resume_total = 70_000usize;
        let mut buf_resume = make_pseudo_random(resume_total, 0x9999_AAAA_BBBB_CCCC);
        let ip_target = 66_000usize;
        let cand_pos = ip_target - DISTANCE_MAX;
        let pre_cand = b"PRE_CAND_STEP_RESET_";
        buf_resume[cand_pos - 48..cand_pos - 48 + pre_cand.len()].copy_from_slice(pre_cand);
        buf_resume[cand_pos - 24..cand_pos - 24 + pre_cand.len()].copy_from_slice(pre_cand);
        let pre_lead = b"PRE_LEAD_STEP_RESET_";
        buf_resume[ip_target - 90..ip_target - 90 + pre_lead.len()].copy_from_slice(pre_lead);
        buf_resume[ip_target - 50..ip_target - 50 + pre_lead.len()].copy_from_slice(pre_lead);
        let lead_match = b"LEAD_MATCH12";
        assert_eq!(lead_match.len(), 12);
        buf_resume[ip_target - 200 - lead_match.len()..ip_target - 200].copy_from_slice(lead_match);
        buf_resume[ip_target - lead_match.len()..ip_target].copy_from_slice(lead_match);
        let shared = b"RESUME_MATCH_65535_BYTES";
        buf_resume[cand_pos..cand_pos + shared.len()].copy_from_slice(shared);
        buf_resume[ip_target..ip_target + shared.len()].copy_from_slice(shared);
        if buf_resume[ip_target - 200] == shared[0] {
            buf_resume[ip_target - 200] ^= 0xFF;
        }
        if buf_resume[ip_target - 200 - lead_match.len() - 1]
            == buf_resume[ip_target - lead_match.len() - 1]
        {
            buf_resume[ip_target - 200 - lead_match.len() - 1] ^= 0xFF;
        }

        let mut dst_resume = vec![0u8; max_compressed_size(buf_resume.len())];
        let n_resume = compress_fast(&buf_resume, &mut dst_resume, ACCEL_DEFAULT).unwrap();
        let decoded_resume =
            lz4_flex::block::decompress(&dst_resume[..n_resume], buf_resume.len()).unwrap();
        assert_eq!(decoded_resume, buf_resume);
        assert!(
            dst_resume[..n_resume]
                .windows(2)
                .any(|w| u16::from_le_bytes([w[0], w[1]]) == DISTANCE_MAX as u16)
        );

        // 4. _resume at DISTANCE_MAX + 1 (65_536) must NOT match and still roundtrips.
        let mut buf_resume_over = make_pseudo_random(resume_total, 0x7777_8888_9999_AAAA);
        let cand_pos_over = ip_target - (DISTANCE_MAX + 1);
        buf_resume_over[cand_pos_over - 48..cand_pos_over - 48 + pre_cand.len()]
            .copy_from_slice(pre_cand);
        buf_resume_over[cand_pos_over - 24..cand_pos_over - 24 + pre_cand.len()]
            .copy_from_slice(pre_cand);
        buf_resume_over[ip_target - 90..ip_target - 90 + pre_lead.len()].copy_from_slice(pre_lead);
        buf_resume_over[ip_target - 50..ip_target - 50 + pre_lead.len()].copy_from_slice(pre_lead);
        buf_resume_over[ip_target - 200 - lead_match.len()..ip_target - 200]
            .copy_from_slice(lead_match);
        buf_resume_over[ip_target - lead_match.len()..ip_target].copy_from_slice(lead_match);
        let shared_over = b"RESUME_OVER_65536_DIST!!";
        buf_resume_over[cand_pos_over..cand_pos_over + shared_over.len()]
            .copy_from_slice(shared_over);
        buf_resume_over[ip_target..ip_target + shared_over.len()].copy_from_slice(shared_over);
        if buf_resume_over[ip_target - 200] == shared_over[0] {
            buf_resume_over[ip_target - 200] ^= 0xFF;
        }
        if buf_resume_over[ip_target - 200 - lead_match.len() - 1]
            == buf_resume_over[ip_target - lead_match.len() - 1]
        {
            buf_resume_over[ip_target - 200 - lead_match.len() - 1] ^= 0xFF;
        }

        let mut dst_resume_over = vec![0u8; max_compressed_size(buf_resume_over.len())];
        let n_resume_over =
            compress_fast(&buf_resume_over, &mut dst_resume_over, ACCEL_DEFAULT).unwrap();
        let decoded_resume_over =
            lz4_flex::block::decompress(&dst_resume_over[..n_resume_over], buf_resume_over.len())
                .unwrap();
        assert_eq!(decoded_resume_over, buf_resume_over);
        assert!(
            dst_resume_over[..n_resume_over]
                .windows(shared_over.len())
                .any(|w| w == shared_over)
        );
    }

    #[test]
    fn incompressible_random_and_highly_repetitive_roundtrip() {
        #[cfg(miri)]
        let (small_len, large_len, accels): (usize, usize, &[i32]) = (4_096, 4_096, &[1, 3]);
        #[cfg(not(miri))]
        let (small_len, large_len, accels): (usize, usize, &[i32]) =
            (8_192, 96_000, &[1, 3, 10, 0, -5, 100_000]);

        let random_small = make_pseudo_random(small_len, 0xDEAD_BEEF_1234_5678);
        let random_large = make_pseudo_random(large_len, 0x1234_5678_9ABC_DEF0);
        let repetitive_small = vec![0x41u8; small_len];
        #[cfg(miri)]
        let rep_large_len = 4_096;
        #[cfg(not(miri))]
        let rep_large_len = 128_000;
        let repetitive_large = vec![0x5Au8; rep_large_len];

        for &accel in accels {
            assert_roundtrips(&random_small, accel);
            assert_roundtrips(&random_large, accel);
            assert_roundtrips(&repetitive_small, accel);
            assert_roundtrips(&repetitive_large, accel);
        }
    }

    #[test]
    fn limited_output_buffer_returns_output_too_small() {
        let incompressible = make_pseudo_random(4096, 0xABCD_EF01_2345_6789);
        let mut empty_dst = [];
        assert_eq!(
            compress_fast(&incompressible, &mut empty_dst, ACCEL_DEFAULT),
            Err(Lz4CompressError::OutputTooSmall)
        );

        let mut tiny_dst = vec![0u8; 64];
        assert_eq!(
            compress_fast(&incompressible, &mut tiny_dst, ACCEL_DEFAULT),
            Err(Lz4CompressError::OutputTooSmall)
        );

        let large_incompressible = make_pseudo_random(80_000, 0x0F1E_2D3C_4B5A_6978);
        let mut short_dst = vec![0u8; 70_000];
        assert_eq!(
            compress_fast(&large_incompressible, &mut short_dst, ACCEL_DEFAULT),
            Err(Lz4CompressError::OutputTooSmall)
        );
    }

    #[test]
    fn limited_output_tight_sweep_and_post_error_reuse() {
        // 1. < MIN_LENGTH (8 B)
        let tiny = b"tiny-8by".to_vec();
        assert!(tiny.len() < MIN_LENGTH);

        // 2. u16 with DICT_SMALL = false (~12 KiB, >= CLEAR_TABLE_THRESHOLD)
        let u16_large = make_json_otlp_payload(12 * 1024);
        assert!(u16_large.len() >= CLEAR_TABLE_THRESHOLD && u16_large.len() < LZ4_64K_LIMIT);

        // 3. u16 with DICT_SMALL = true (~400 B after priming)
        let u16_small = make_json_otlp_payload(400);
        assert!(u16_small.len() >= MIN_LENGTH && u16_small.len() < CLEAR_TABLE_THRESHOLD);

        // 4. u32 (~75 KiB with _resume back-to-back matches)
        let mut u32_resume = make_json_otlp_payload(75 * 1024);
        assert!(u32_resume.len() >= LZ4_64K_LIMIT);
        let part_a = b"RESUME_CHUNK_A12";
        let part_b = b"RESUME_CHUNK_B34";
        let step_reset = b"LOCAL_RESET_";
        for (pos, chunk, salt) in [
            (10_000usize, part_a.as_slice(), b"SALT_A_012345678"),
            (12_000usize, part_b.as_slice(), b"SALT_B_987654321"),
        ] {
            u32_resume[pos - 64..pos - 64 + step_reset.len()].copy_from_slice(step_reset);
            u32_resume[pos - 32..pos - 32 + step_reset.len()].copy_from_slice(step_reset);
            u32_resume[pos - 16..pos].copy_from_slice(salt);
            u32_resume[pos..pos + chunk.len()].copy_from_slice(chunk);
        }
        let target_pos = 68_000usize;
        u32_resume[target_pos - 64..target_pos - 64 + step_reset.len()].copy_from_slice(step_reset);
        u32_resume[target_pos - 32..target_pos - 32 + step_reset.len()].copy_from_slice(step_reset);
        u32_resume[target_pos - 16..target_pos].copy_from_slice(b"SALT_T_ABCDEFGH1");
        u32_resume[target_pos..target_pos + part_a.len()].copy_from_slice(part_a);
        u32_resume[target_pos + part_a.len()..target_pos + part_a.len() + part_b.len()]
            .copy_from_slice(part_b);

        let check_sweep = |src: &[u8]| {
            let bound = max_compressed_size(src.len());
            let mut expected = vec![0u8; bound];
            let exact_len = compress_fast(src, &mut expected, ACCEL_DEFAULT).unwrap();
            assert!(exact_len >= 2 && exact_len <= bound);

            #[cfg(miri)]
            let tight_lens: &[usize] = &[0, exact_len - 1];
            #[cfg(not(miri))]
            let tight_lens: &[usize] = &[0, 1, exact_len / 2, exact_len - 1];

            for &tight_len in tight_lens {
                let mut tight_dst = vec![0u8; tight_len];
                assert_eq!(
                    compress_fast(src, &mut tight_dst, ACCEL_DEFAULT),
                    Err(Lz4CompressError::OutputTooSmall),
                    "expected OutputTooSmall for src_len={} tight_len={tight_len} exact_len={exact_len}",
                    src.len(),
                );

                // Immediately follow up with a full-buffer compress_fast reusing TLS state.
                let mut full_dst = vec![0u8; bound];
                let follow_len = compress_fast(src, &mut full_dst, ACCEL_DEFAULT).unwrap();
                assert_eq!(follow_len, exact_len);
                assert_eq!(&full_dst[..follow_len], &expected[..exact_len]);
                let decoded =
                    lz4_flex::block::decompress(&full_dst[..follow_len], src.len()).unwrap();
                assert_eq!(decoded, src);
            }
        };

        check_sweep(&tiny);
        check_sweep(&u16_large);
        // Prime TLS u16 state so the 400 B sweep runs with DICT_SMALL = true.
        let mut prime_dst = vec![0u8; max_compressed_size(u16_large.len())];
        compress_fast(&u16_large, &mut prime_dst, ACCEL_DEFAULT).unwrap();
        check_sweep(&u16_small);
        check_sweep(&u32_resume);
    }

    #[test]
    fn input_too_large_bound_is_zero() {
        assert!(max_compressed_size(MAX_INPUT_SIZE) > 0);
        assert_eq!(max_compressed_size(MAX_INPUT_SIZE + 1), 0);
        assert_eq!(max_compressed_size(usize::MAX), 0);
    }

    #[test]
    fn compress_fast_to_vec_appends_to_non_empty_and_preserves_prefix() {
        let prefix = b"HEADER_PREFIX_BYTES:".to_vec();
        let payload = make_json_otlp_payload(32_768);

        let mut out = prefix.clone();
        let written = compress_fast_to_vec(&payload, &mut out, 3).unwrap();
        assert_eq!(out.len(), prefix.len() + written);
        assert_eq!(&out[..prefix.len()], prefix.as_slice());

        let decoded = lz4_flex::block::decompress(&out[prefix.len()..], payload.len()).unwrap();
        assert_eq!(decoded, payload);

        let before_len = out.len();
        let empty_written = compress_fast_to_vec(&[], &mut out, ACCEL_DEFAULT).unwrap();
        assert_eq!(empty_written, 0);
        assert_eq!(out.len(), before_len);
    }

    #[test]
    fn fast_reset_across_many_calls_mixed_sizes_matches_decode() {
        #[cfg(miri)]
        const ITERS: usize = 6;
        #[cfg(not(miri))]
        const ITERS: usize = 500;

        let mut seed = 0x4242_4242_4242_4242u64;
        for i in 0..ITERS {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = match i % 3 {
                0 => ((seed >> 16) as usize % 1024).max(1),
                1 => 1024 + ((seed >> 16) as usize % (LZ4_64K_LIMIT - 1024)),
                _ => {
                    let tail = if cfg!(miri) { 1_024 } else { 65_536 };
                    LZ4_64K_LIMIT + ((seed >> 16) as usize % tail)
                }
            };
            let payload = if i % 2 == 0 {
                make_json_otlp_payload(len)
            } else {
                make_pseudo_random(len, seed)
            };
            assert_roundtrips(&payload, if i % 4 == 0 { 3 } else { ACCEL_DEFAULT });
        }
    }

    #[test]
    fn u32_repeated_calls_reset_table_and_are_deterministic() {
        let target_len = if cfg!(miri) { 4_096 } else { 80_000 };
        let primer_len = if cfg!(miri) { 3_072 } else { 70_000 };
        let target = make_json_otlp_payload(target_len);
        let bound = max_compressed_size(target.len());

        let mut fresh_state = Lz4FastState::new();
        assert!(!fresh_state.u32_dirty);
        fresh_state.prepare_u32();
        assert!(fresh_state.u32_dirty);
        let mut out_fresh = vec![0u8; bound];
        let n_fresh =
            compress_u32::<false>(&target, &mut out_fresh, &mut fresh_state.table_u32, 1).unwrap();

        let primer = make_pseudo_random(primer_len, 0xCAFE_BABE_DEAD_BEEF);
        let mut primed_state = Lz4FastState::new();
        primed_state.prepare_u32();
        let mut out_primer = vec![0u8; max_compressed_size(primer.len())];
        compress_u32::<false>(&primer, &mut out_primer, &mut primed_state.table_u32, 1).unwrap();
        assert!(primed_state.u32_dirty);

        primed_state.prepare_u32();
        let mut out_reused = vec![0u8; bound];
        let n_reused =
            compress_u32::<false>(&target, &mut out_reused, &mut primed_state.table_u32, 1)
                .unwrap();

        assert_eq!(n_fresh, n_reused);
        assert_eq!(&out_fresh[..n_fresh], &out_reused[..n_reused]);
        let decoded = lz4_flex::block::decompress(&out_reused[..n_reused], target.len()).unwrap();
        assert_eq!(decoded, target);
    }

    #[cfg(miri)]
    const PROPTEST_MAX_BYTES: usize = 4_096;
    #[cfg(not(miri))]
    const PROPTEST_MAX_BYTES: usize = 80_000;

    proptest! {
        #[test]
        fn proptest_roundtrip_against_lz4_flex(
            raw in prop::collection::vec(any::<u8>(), 0..=PROPTEST_MAX_BYTES),
            accel in prop_oneof![Just(1i32), Just(3), Just(10), Just(0), Just(-1), Just(100_000)],
            structured in any::<bool>(),
        ) {
            let src = if structured && raw.len() >= 16 {
                let unit_len = (raw[0] as usize % 32).max(4);
                raw[..unit_len.min(raw.len())]
                    .iter()
                    .copied()
                    .cycle()
                    .take(raw.len())
                    .collect::<Vec<u8>>()
            } else {
                raw
            };
            assert_roundtrips(&src, accel);
        }
    }
}
