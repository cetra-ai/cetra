//! Local L0 payload frame builder stored inline inside each Row Group.

use crate::FormatError;
use crate::format::{
    BLOB_DEDICATED_FRAME_BYTES, BLOB_MAX_CHUNK_BYTES, BLOB_SMALL_FRAME_TARGET_BYTES, ChunkLoc,
    Codec, Lz4FrameScratch, MAX_BATCH_DECODED_BYTES, MAX_FRAME_RAW_BYTES, MAX_ROW_PAYLOAD_BYTES,
    write_framed_pack_frame_with_scratch,
};
use crate::parallel::{MAX_PARALLEL_THREADS, parallel_map_in_order_static_with_init};
use crate::simd::trigram::TrigramBloom;

/// Target uncompressed bytes per L0 local payload `PF` frame (512 KiB).
const L0_PAYLOAD_FRAME_TARGET_BYTES: usize = 512 * 1024;
/// Minimum compression savings required for binary blob frames before falling back to `Codec::None`.
const BLOB_MIN_SAVINGS_PCT: u8 = 12;
/// Maximum total raw bytes queued in `LocalL0PayloadBuilder::pending_frames` before flushing (32 MiB).
const MAX_PENDING_RAW_BYTES: usize = 32 * 1024 * 1024;
/// Default per-frame trigram bloom size for `L0P2` (`512 KiB` frames).
const L0_FRAME_BLOOM_BYTES: usize = 8192;
/// Folded per-frame trigram bloom size for `L0P2` when all frames are `<= 64 KiB`.
const L0_SMALL_FRAME_BLOOM_BYTES: usize = 2048;
/// Raw frame threshold below which `L0P2` folds per-frame blooms from 8 KiB down to 2 KiB.
const L0_SMALL_FRAME_THRESHOLD_BYTES: usize = 64 * 1024;
/// Total raw payload threshold below which `L0P2` omits per-frame blooms (`frame_bloom_bytes = 0`).
const L0_TINY_FLUSH_THRESHOLD_BYTES: usize = 1024;
pub use crate::format::L0_LOCAL_PACK_IDX;
pub(crate) use crate::format::L0_PAYLOAD_DIR_MAGIC;

type PendingL0Frame = (Vec<u8>, Vec<(u32, u32)>, u8);

fn build_l0_frame_bloom(raw: &[u8]) -> TrigramBloom {
    let mut bloom = TrigramBloom::new(L0_FRAME_BLOOM_BYTES);
    if !raw.is_empty() {
        bloom.insert_bytes_ilike_folded(raw);
    }
    bloom
}

pub(super) struct LocalL0PayloadBuilder {
    codec: Codec,
    zstd_level: i32,
    write_threads: usize,
    frames: Vec<(u64, u32, u32, Vec<u8>, TrigramBloom)>, // (rel_frame_off, stored_len, raw_len, framed_bytes, bloom)
    frames_raw_bytes: usize,
    compressed_frames_bytes: usize,
    chunks: Vec<ChunkLoc>,
    cur_raw: Vec<u8>,
    pub(super) cur_chunks: Vec<(u32, u32)>, // (offset_in_frame, raw_len)
    cur_min_savings_pct: u8,
    pub(super) pending_frames: Vec<PendingL0Frame>,
    pending_chunk_count: usize,
    pending_frame_raw_bytes: usize,
    lz4_scratch: Lz4FrameScratch,
}

impl LocalL0PayloadBuilder {
    pub(super) fn new(codec: Codec, zstd_level: i32) -> Self {
        Self::new_with_threads(codec, zstd_level, 1)
    }

    pub(super) fn new_with_threads(codec: Codec, zstd_level: i32, write_threads: usize) -> Self {
        Self {
            codec,
            zstd_level,
            write_threads,
            frames: Vec::new(),
            frames_raw_bytes: 0,
            compressed_frames_bytes: 0,
            chunks: Vec::new(),
            cur_raw: Vec::new(),
            cur_chunks: Vec::new(),
            cur_min_savings_pct: 0,
            pending_frames: Vec::new(),
            pending_chunk_count: 0,
            pending_frame_raw_bytes: 0,
            lz4_scratch: Lz4FrameScratch::default(),
        }
    }

    pub(super) fn estimated_stored_bytes(&self) -> usize {
        if self.frames.is_empty() && self.pending_frames.is_empty() && self.cur_chunks.is_empty() {
            return 0;
        }
        let total_frames = self
            .frames
            .len()
            .saturating_add(self.pending_frames.len())
            .saturating_add(usize::from(!self.cur_chunks.is_empty()));
        let total_chunks = self
            .chunks
            .len()
            .saturating_add(self.pending_chunk_count)
            .saturating_add(self.cur_chunks.len());
        let total_raw = self
            .frames_raw_bytes
            .saturating_add(self.pending_frame_raw_bytes)
            .saturating_add(self.cur_raw.len());
        let bloom_est = if total_raw < L0_TINY_FLUSH_THRESHOLD_BYTES {
            0
        } else {
            total_frames.saturating_mul(L0_FRAME_BLOOM_BYTES)
        };
        16usize
            .saturating_add(total_frames.saturating_mul(16))
            .saturating_add(total_chunks.saturating_mul(12))
            .saturating_add(bloom_est)
            .saturating_add(self.compressed_frames_bytes)
            .saturating_add(self.pending_frame_raw_bytes)
            .saturating_add(self.cur_raw.len())
    }

    pub(super) fn add_chunk(&mut self, bytes: &[u8]) -> Result<u32, FormatError> {
        if bytes.len() > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "L0 payload chunk exceeds MAX_FRAME_RAW_BYTES",
            });
        }
        if self.cur_min_savings_pct != 0 && !self.cur_chunks.is_empty() {
            self.flush_frame()?;
        }
        self.cur_min_savings_pct = 0;
        if !self.cur_raw.is_empty()
            && self.cur_raw.len().saturating_add(bytes.len()) > L0_PAYLOAD_FRAME_TARGET_BYTES
        {
            self.flush_frame()?;
        }
        let cid =
            u32::try_from(self.chunks.len() + self.pending_chunk_count + self.cur_chunks.len())
                .map_err(|_| FormatError::BoundsExceeded {
                    reason: "L0 payload chunk_id overflows u32",
                })?;
        let off_in_frame =
            u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "L0 payload offset_in_frame overflows u32",
            })?;
        let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "L0 payload chunk raw_len overflows u32",
        })?;
        if self.cur_raw.is_empty() && self.cur_raw.capacity() < L0_PAYLOAD_FRAME_TARGET_BYTES {
            self.cur_raw
                .reserve(L0_PAYLOAD_FRAME_TARGET_BYTES.max(bytes.len()));
        }
        self.cur_raw.extend_from_slice(bytes);
        self.cur_chunks.push((off_in_frame, raw_len));

        if self.cur_raw.len() >= L0_PAYLOAD_FRAME_TARGET_BYTES {
            self.flush_frame()?;
        }
        Ok(cid)
    }

    pub(super) fn add_blob(&mut self, bytes: &[u8]) -> Result<Vec<u32>, FormatError> {
        let mut out = Vec::new();
        self.add_blob_into(bytes, &mut out)?;
        Ok(out)
    }

    pub(super) fn add_blob_into(
        &mut self,
        bytes: &[u8],
        out_cids: &mut Vec<u32>,
    ) -> Result<(), FormatError> {
        if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "blob payload exceeds MAX_ROW_PAYLOAD_BYTES",
            });
        }
        if bytes.len() < BLOB_DEDICATED_FRAME_BYTES {
            if self.cur_min_savings_pct != BLOB_MIN_SAVINGS_PCT && !self.cur_chunks.is_empty() {
                self.flush_frame()?;
            }
            self.cur_min_savings_pct = BLOB_MIN_SAVINGS_PCT;
            if !self.cur_raw.is_empty()
                && self.cur_raw.len().saturating_add(bytes.len()) > BLOB_SMALL_FRAME_TARGET_BYTES
            {
                self.flush_frame()?;
            }
            let cid =
                u32::try_from(self.chunks.len() + self.pending_chunk_count + self.cur_chunks.len())
                    .map_err(|_| FormatError::BoundsExceeded {
                        reason: "L0 payload chunk_id overflows u32",
                    })?;
            let off_in_frame =
                u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "L0 payload offset_in_frame overflows u32",
                })?;
            let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "L0 payload chunk raw_len overflows u32",
            })?;
            if self.cur_raw.is_empty() && self.cur_raw.capacity() < BLOB_SMALL_FRAME_TARGET_BYTES {
                self.cur_raw
                    .reserve(BLOB_SMALL_FRAME_TARGET_BYTES.max(bytes.len()));
            }
            self.cur_raw.extend_from_slice(bytes);
            self.cur_chunks.push((off_in_frame, raw_len));
            if self.cur_raw.len() >= BLOB_SMALL_FRAME_TARGET_BYTES {
                self.flush_frame()?;
            }
            out_cids.push(cid);
            return Ok(());
        }

        if !self.cur_chunks.is_empty() {
            self.flush_frame()?;
        }
        self.cur_min_savings_pct = BLOB_MIN_SAVINGS_PCT;
        for slice in bytes.chunks(BLOB_MAX_CHUNK_BYTES) {
            let cid =
                u32::try_from(self.chunks.len() + self.pending_chunk_count + self.cur_chunks.len())
                    .map_err(|_| FormatError::BoundsExceeded {
                        reason: "L0 payload chunk_id overflows u32",
                    })?;
            let raw_len = u32::try_from(slice.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "L0 payload chunk raw_len overflows u32",
            })?;
            self.cur_raw.extend_from_slice(slice);
            self.cur_chunks.push((0, raw_len));
            self.flush_frame()?;
            out_cids.push(cid);
        }
        Ok(())
    }

    pub(super) fn flush_frame(&mut self) -> Result<(), FormatError> {
        if self.cur_chunks.is_empty() {
            return Ok(());
        }
        let min_savings_pct = self.cur_min_savings_pct;
        if self.write_threads > 1 {
            let batch_cap = self
                .write_threads
                .saturating_mul(4)
                .clamp(1, MAX_PARALLEL_THREADS);
            if !self.pending_frames.is_empty()
                && (self.pending_frames.len() >= batch_cap
                    || self
                        .pending_frame_raw_bytes
                        .saturating_add(self.cur_raw.len())
                        > MAX_PENDING_RAW_BYTES)
            {
                self.flush_pending()?;
            }
            let raw = std::mem::take(&mut self.cur_raw);
            let frame_chunks = std::mem::take(&mut self.cur_chunks);
            self.pending_chunk_count = self.pending_chunk_count.saturating_add(frame_chunks.len());
            self.pending_frame_raw_bytes = self.pending_frame_raw_bytes.saturating_add(raw.len());
            self.pending_frames
                .push((raw, frame_chunks, min_savings_pct));
            if self.pending_frames.len() >= batch_cap
                || self.pending_frame_raw_bytes >= MAX_PENDING_RAW_BYTES
            {
                self.flush_pending()?;
            }
            return Ok(());
        }
        let mut framed = Vec::new();
        let codec = if self.cur_raw.len() < 1024 {
            Codec::Lz4
        } else {
            self.codec
        };
        let info = write_framed_pack_frame_with_scratch(
            &self.cur_raw,
            codec,
            0,
            self.zstd_level,
            min_savings_pct,
            &mut self.lz4_scratch,
            &mut framed,
        )?;
        let bloom = build_l0_frame_bloom(&self.cur_raw);
        let fid = u32::try_from(self.frames.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "L0 payload frame_id overflows u32",
        })?;
        for (off_in_frame, raw_len) in self.cur_chunks.drain(..) {
            self.chunks.push(ChunkLoc {
                frame_id: fid,
                offset_in_frame: off_in_frame,
                raw_len,
            });
        }
        self.frames_raw_bytes = self.frames_raw_bytes.saturating_add(info.raw_len as usize);
        self.compressed_frames_bytes = self.compressed_frames_bytes.saturating_add(framed.len());
        self.frames
            .push((0, info.stored_len, info.raw_len, framed, bloom));
        self.cur_raw.clear();
        Ok(())
    }

    pub(super) fn flush_pending(&mut self) -> Result<(), FormatError> {
        let batch = std::mem::take(&mut self.pending_frames);
        self.pending_chunk_count = 0;
        self.pending_frame_raw_bytes = 0;
        if batch.is_empty() {
            return Ok(());
        }
        let frame_codec = self.codec;
        let zstd_level = self.zstd_level;
        let encoded = parallel_map_in_order_static_with_init(
            batch,
            self.write_threads,
            || Ok(Lz4FrameScratch::default()),
            move |scratch, (raw, frame_chunks, min_savings_pct)| {
                let mut framed = Vec::new();
                let codec = if raw.len() < 1024 {
                    Codec::Lz4
                } else {
                    frame_codec
                };
                let info = write_framed_pack_frame_with_scratch(
                    &raw,
                    codec,
                    0,
                    zstd_level,
                    min_savings_pct,
                    scratch,
                    &mut framed,
                )?;
                let bloom = build_l0_frame_bloom(&raw);
                drop(raw);
                Ok((info.stored_len, info.raw_len, framed, frame_chunks, bloom))
            },
        )?;
        for (stored_len, raw_len, framed, frame_chunks, bloom) in encoded {
            let fid =
                u32::try_from(self.frames.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "L0 payload frame_id overflows u32",
                })?;
            for (off_in_frame, chunk_raw_len) in frame_chunks {
                self.chunks.push(ChunkLoc {
                    frame_id: fid,
                    offset_in_frame: off_in_frame,
                    raw_len: chunk_raw_len,
                });
            }
            self.frames_raw_bytes = self.frames_raw_bytes.saturating_add(raw_len as usize);
            self.compressed_frames_bytes =
                self.compressed_frames_bytes.saturating_add(framed.len());
            self.frames.push((0, stored_len, raw_len, framed, bloom));
        }
        Ok(())
    }

    pub(super) fn finalize(mut self) -> Result<FinalizedL0Payload, FormatError> {
        if !self.cur_chunks.is_empty() {
            self.flush_frame()?;
        }
        if !self.pending_frames.is_empty() {
            self.flush_pending()?;
        }
        if self.chunks.is_empty() {
            return Ok(FinalizedL0Payload {
                frames: Vec::new(),
                chunks: Vec::new(),
                frame_bloom_bytes: 0,
                dir_len: 0,
                header_len: 0,
                total_len: 0,
            });
        }

        let total_raw_bytes: u64 = self
            .frames
            .iter()
            .map(|(_, _, raw_len, _, _)| u64::from(*raw_len))
            .sum();
        let max_frame_raw_bytes: u32 = self
            .frames
            .iter()
            .map(|(_, _, raw_len, _, _)| *raw_len)
            .max()
            .unwrap_or(0);
        let frame_bloom_bytes: usize = if total_raw_bytes < L0_TINY_FLUSH_THRESHOLD_BYTES as u64 {
            0
        } else if (max_frame_raw_bytes as usize) <= L0_SMALL_FRAME_THRESHOLD_BYTES {
            L0_SMALL_FRAME_BLOOM_BYTES
        } else {
            L0_FRAME_BLOOM_BYTES
        };
        let blooms_len = self.frames.len().checked_mul(frame_bloom_bytes).ok_or(
            FormatError::BoundsExceeded {
                reason: "L0 payload frame blooms overflow",
            },
        )?;
        let dir_len_usize = 16usize
            .checked_add(self.frames.len().saturating_mul(16))
            .and_then(|n| n.checked_add(self.chunks.len().saturating_mul(12)))
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload directory size overflow",
            })?;
        let dir_len = u32::try_from(dir_len_usize).map_err(|_| FormatError::BoundsExceeded {
            reason: "L0 payload dir_len overflows u32",
        })?;
        let header_len =
            dir_len_usize
                .checked_add(blooms_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload directory size overflow",
                })?;
        let mut rel_off = header_len as u64;
        for (off, _, _, framed, _) in &mut self.frames {
            *off = rel_off;
            rel_off =
                rel_off
                    .checked_add(framed.len() as u64)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "L0 payload region size overflow",
                    })?;
        }
        let total_len = usize::try_from(rel_off).map_err(|_| FormatError::BoundsExceeded {
            reason: "L0 payload region overflows usize",
        })?;
        if total_len > MAX_BATCH_DECODED_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "row group l0_payload_len exceeds MAX_BATCH_DECODED_BYTES",
            });
        }
        let total_len_u32 = u32::try_from(total_len).map_err(|_| FormatError::BoundsExceeded {
            reason: "l0_payload_len overflows u32",
        })?;
        Ok(FinalizedL0Payload {
            frames: self.frames,
            chunks: self.chunks,
            frame_bloom_bytes,
            dir_len,
            header_len,
            total_len: total_len_u32,
        })
    }
}

pub(super) struct FinalizedL0Payload {
    frames: Vec<(u64, u32, u32, Vec<u8>, TrigramBloom)>,
    chunks: Vec<ChunkLoc>,
    frame_bloom_bytes: usize,
    dir_len: u32,
    header_len: usize,
    total_len: u32,
}

impl FinalizedL0Payload {
    #[inline]
    pub(super) fn total_len(&self) -> u32 {
        self.total_len
    }

    #[inline]
    pub(super) fn dir_len(&self) -> u32 {
        self.dir_len
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    pub(super) fn write_into<W: std::io::Write>(self, out: &mut W) -> Result<(), FormatError> {
        if self.total_len == 0 {
            return Ok(());
        }
        let mut header = Vec::with_capacity(self.header_len);
        header.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
        header.extend_from_slice(&(self.frames.len() as u32).to_le_bytes());
        header.extend_from_slice(&(self.chunks.len() as u32).to_le_bytes());
        header.extend_from_slice(&(self.frame_bloom_bytes as u32).to_le_bytes());
        for (off, stored_len, raw_len, _, _) in &self.frames {
            header.extend_from_slice(&off.to_le_bytes());
            header.extend_from_slice(&stored_len.to_le_bytes());
            header.extend_from_slice(&raw_len.to_le_bytes());
        }
        for c in &self.chunks {
            header.extend_from_slice(&c.encode());
        }
        if self.frame_bloom_bytes == L0_SMALL_FRAME_BLOOM_BYTES {
            for (_, _, _, _, bloom) in &self.frames {
                let folded = bloom.fold_half().fold_half();
                header.extend_from_slice(folded.as_bytes());
            }
        } else if self.frame_bloom_bytes == L0_FRAME_BLOOM_BYTES {
            for (_, _, _, _, bloom) in &self.frames {
                header.extend_from_slice(bloom.as_bytes());
            }
        }
        out.write_all(&header)?;
        for (_, _, _, framed, _) in self.frames {
            out.write_all(&framed)?;
        }
        Ok(())
    }
}
