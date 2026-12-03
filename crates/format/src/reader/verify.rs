//! Whole-file and sibling `.ctpk` chunk pack integrity verification.

use std::borrow::Cow;

use crate::FormatError;
use crate::format::L0_LOCAL_PACK_IDX;
use crate::format::{COL_FLAG_IS_VARLEN_CHILD, Encoding, LocalityGroup, MAX_BATCH_DECODED_BYTES};
use crate::payload::pack::ChunkPackReader;
use crate::payload::{FLAT_REF_CHUNKS, decode_payload_refs_flat, parse_varlen_payload_refs_body};
use crate::types::FormatSchema;

use super::CetraReader;
use super::eval::decode_ancestor_chain_map;

impl CetraReader {
    /// Performs full whole-file integrity verification of `.cetra` and its optional sibling
    /// `.ctpk` pack under 1:1 pack ownership:
    ///
    /// - Validates `row_count == expected_rows`.
    /// - When `expected_schema` is `Some(expected)`, verifies schema-evolution compatibility
    ///   (every field in the file schema exists in `expected` with identical `data_type`, and
    ///   every non-nullable field in `expected` exists in the file schema).
    /// - Runs [`Self::verify_full`] (header, every data block CRC/decompress, every L0 payload
    ///   frame CRC, and every lazy index CRC).
    /// - When `pack` is `Some((expected_pack_id, pack_reader))`:
    ///   - Requires `meta.schema_meta.pack_ids == [expected_pack_id]`.
    ///   - Calls [`ChunkPackReader::verify_full`] (reads & checks `PackHeader` at offset 0,
    ///     verifies CRCs of all present optional trailer sections, decompresses & verifies CRC
    ///     and chunk bounds of every `.ctpk` frame).
    ///   - Validates that every external `PayloadRefRow::Chunks` entry in `.cetra` has
    ///     `pack_idx == 0` and `chunk_id < pack_reader.toc().chunks.len()`.
    /// - When `pack` is `None`:
    ///   - Requires `meta.schema_meta.pack_ids.is_empty()` and zero external
    ///     `PayloadRefRow::Chunks` entries (only inline or `L0_LOCAL_PACK_IDX`).
    pub fn verify_full_with_pack(
        &self,
        pack: Option<([u8; 16], &ChunkPackReader)>,
        expected_rows: u64,
        expected_schema: Option<&FormatSchema>,
    ) -> Result<(), FormatError> {
        if self.meta.postscript.row_count != expected_rows {
            return Err(FormatError::Corrupt {
                reason: "row_count mismatch during verify_full_with_pack",
            });
        }
        if let Some(expected) = expected_schema {
            let file_schema = &self.meta.schema_meta.schema;
            for f in file_schema.fields() {
                let Some(idx) = expected.index_of(&f.name) else {
                    return Err(FormatError::Corrupt {
                        reason: "schema mismatch against expected schema",
                    });
                };
                if expected.fields()[idx].data_type != f.data_type {
                    return Err(FormatError::Corrupt {
                        reason: "schema mismatch against expected schema",
                    });
                }
            }
            for ef in expected.fields() {
                if !ef.nullable && file_schema.index_of(&ef.name).is_none() {
                    return Err(FormatError::Corrupt {
                        reason: "schema mismatch against expected schema",
                    });
                }
            }
        }

        if self.meta.has_embedded_pack() {
            if pack.is_some() {
                return Err(FormatError::SchemaMismatch {
                    reason: "external pack provided for file with embedded pack",
                });
            }
            self.verify_full()?;
            return Ok(());
        }

        self.verify_full()?;

        let expected_pack_chunks = match pack {
            Some((expected_pack_id, pack_reader)) => {
                if self.meta.schema_meta.pack_ids.as_slice() != [expected_pack_id] {
                    return Err(FormatError::Corrupt {
                        reason: "cetra pack_ids mismatch during verify_full_with_pack",
                    });
                }
                pack_reader.verify_full(expected_pack_id)?;
                Some(pack_reader.toc().chunks.len())
            }
            None => {
                if !self.meta.schema_meta.pack_ids.is_empty() {
                    return Err(FormatError::Corrupt {
                        reason: "cetra has external pack_ids when no pack was provided",
                    });
                }
                None
            }
        };

        self.verify_payload_refs_against_pack(expected_pack_chunks)
    }

    pub(super) fn verify_payload_refs_against_pack(
        &self,
        expected_pack_chunks: Option<usize>,
    ) -> Result<(), FormatError> {
        // Validate every PayloadRefRow::Chunks reference across all ExternalPayload columns & RGs
        // (including shredded nested ExternalPayload leaf columns).
        let num_phys_cols = self.meta.col_dir.len();
        for cidx in 0..num_phys_cols {
            let cd = &self.meta.col_dir[cidx];
            if cd.locality_group != LocalityGroup::ExternalPayload {
                continue;
            }
            let is_varlen_child = (cd.col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0;
            let ancestor_headers = if is_varlen_child {
                self.meta
                    .ancestor_headers_for_pidx(cidx)
                    .map(|(hdrs, _)| hdrs)
                    .ok_or(FormatError::Corrupt {
                        reason: "missing ancestor headers for varlen ExternalPayload column",
                    })?
            } else {
                Vec::new()
            };
            for rg_idx in 0..self.meta.rg_dir.len() {
                let rg = &self.meta.rg_dir[rg_idx];
                let blks = self.meta.rg_blocks(cidx, rg_idx);
                for (mb_idx, blk) in blks.iter().enumerate() {
                    if blk.encoding == Encoding::ConstNull {
                        continue;
                    }
                    if blk.encoding != Encoding::PayloadRefs {
                        return Err(FormatError::Corrupt {
                            reason: "ExternalPayload block must use PayloadRefs or ConstNull encoding",
                        });
                    }
                    let raw = self.read_block_body(blk)?;
                    let (expected_items, body): (usize, &[u8]) = if is_varlen_child {
                        let mb_row_count =
                            self.meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize;
                        let anc = decode_ancestor_chain_map(
                            &self.meta,
                            rg_idx,
                            mb_idx,
                            mb_row_count,
                            &ancestor_headers,
                            &|hdr_blk| self.read_block_body(hdr_blk).map(Cow::Owned),
                        )?;
                        let (_hdr_nulls, inner) =
                            parse_varlen_payload_refs_body(&raw, anc.expected_item_count)?;
                        (anc.expected_item_count, inner)
                    } else {
                        (blk.row_count as usize, &raw)
                    };
                    let refs =
                        decode_payload_refs_flat(body, expected_items, MAX_BATCH_DECODED_BYTES)?;
                    for r in 0..refs.len() {
                        if refs.row_kind(r) != FLAT_REF_CHUNKS {
                            continue;
                        }
                        let (pidxs, cids) = refs.chunk_refs(r);
                        for (&pidx, &cid) in pidxs.iter().zip(cids.iter()) {
                            if pidx == L0_LOCAL_PACK_IDX {
                                if rg.l0_payload_len == 0 {
                                    return Err(FormatError::Corrupt {
                                        reason: "L0 payload ref in RG without l0_payload region",
                                    });
                                }
                                continue;
                            }
                            let Some(pack_chunks) = expected_pack_chunks else {
                                return Err(FormatError::Corrupt {
                                    reason: "external payload ref present when no pack was provided",
                                });
                            };
                            if pidx != 0 {
                                return Err(FormatError::Corrupt {
                                    reason: "external payload ref pack_idx != 0 during verify_full_with_pack",
                                });
                            }
                            if (cid as usize) >= pack_chunks {
                                return Err(FormatError::Corrupt {
                                    reason: "external payload ref chunk_id out of pack bounds",
                                });
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use crate::codec::WriteProfile;
    use crate::column::{
        DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, FixedBinaryBuffer, Utf8Buffer,
    };
    use crate::format::PACK_HEADER_LEN;
    use crate::io::SliceReader;
    use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
    use crate::reader::CetraReader;
    use crate::types::{FormatField, FormatSchema, PhysicalType};
    use crate::writer::{CetraWriter, test_spans_write_options};

    fn spans_test_schema() -> Arc<FormatSchema> {
        FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap()
    }

    fn build_l1_spans_with_pack(
        pack_id: [u8; 16],
        with_dict: bool,
        rows: usize,
    ) -> (Vec<u8>, Vec<u8>, u64) {
        let schema = spans_test_schema();
        let mut ts = Vec::with_capacity(rows);
        let mut tids: Vec<[u8; 16]> = Vec::with_capacity(rows);
        let mut inputs = Vec::with_capacity(rows);
        for i in 0..rows {
            ts.push(1_000_000 + i as i64 * 10);
            tids.push((i as u128 + 1).to_le_bytes());
            // Multi-chunk (> 8 KiB) varied prose so frames compress to >= 1024 B (emitting
            // TrigramSkipSection) and span multiple chunks (emitting EdgeTable).
            let mut s = String::with_capacity(12_000);
            let mut x = (i as u64)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(1);
            for w in 0..800 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let word = match x & 15 {
                    0 => "observability",
                    1 => "latency",
                    2 => "streaming",
                    3 => "checkpoint",
                    4 => "partition",
                    5 => "evaluator",
                    6 => "telemetry",
                    7 => "compaction",
                    8 => "trigram",
                    9 => "payload",
                    10 => "snapshot",
                    11 => "retention",
                    12 => "quarantine",
                    13 => "metadata",
                    14 => "container",
                    _ => "verifier",
                };
                if w % 25 == 0 {
                    s.push_str(&format!("{word}-{}-{w} ", x & 0xFFFF));
                } else {
                    s.push_str(word);
                    s.push(' ');
                }
            }
            inputs.push(s);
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
                        None,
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
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows,
        )
        .unwrap();

        let pack_opts = PackWriteOptions {
            target_frame_raw_bytes: 32 * 1024,
            enable_trigram_skip: true,
            emit_hash_table: true,
            ..PackWriteOptions::default()
        };
        let mut pb = if with_dict {
            ChunkPackBuilder::new_with_dict(pack_id, pack_opts)
        } else {
            ChunkPackBuilder::new(pack_id, pack_opts)
        };
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.mini_block_size = 32;
        opts.row_group_size = 64;

        let mut statam_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                Cursor::new(&mut statam_bytes),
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
        (statam_bytes, pack_bytes, rows as u64)
    }

    #[test]
    fn verify_full_with_pack_healthy_and_all_corruptions() {
        let pack_id = [0xABu8; 16];
        let (statam_bytes, pack_bytes, rows) = build_l1_spans_with_pack(pack_id, false, 100);

        let reader =
            CetraReader::open(Arc::new(SliceReader::new(statam_bytes.clone())), None).unwrap();
        let pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();

        // Ensure hash table, trigram section, and edge table are actually present so all checks run.
        let ps = pack_reader.postscript();
        assert!(ps.hash_table_off > 0);
        assert!(ps.trigram_len > 0);
        assert!(ps.edge_table_len > 0);

        let expected_schema = spans_test_schema();
        // 1. Healthy file + sibling pack passes (with exact schema and with schema evolution adding a nullable field).
        reader
            .verify_full_with_pack(Some((pack_id, &pack_reader)), rows, Some(&expected_schema))
            .unwrap();
        let evolved_schema = FormatSchema::try_new(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("added_nullable", PhysicalType::Utf8, true),
        ])
        .unwrap();
        reader
            .verify_full_with_pack(Some((pack_id, &pack_reader)), rows, Some(&evolved_schema))
            .unwrap();

        // 2. Wrong expected_rows fails.
        let err = reader
            .verify_full_with_pack(
                Some((pack_id, &pack_reader)),
                rows + 1,
                Some(&expected_schema),
            )
            .unwrap_err();
        assert!(err.is_corrupt());

        // 3. Incompatible expected_schema fails (wrong type, missing file field, or missing non-nullable expected field).
        let wrong_type_schema = FormatSchema::try_new(vec![
            FormatField::new("start_time", PhysicalType::Int64, false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let err = reader
            .verify_full_with_pack(
                Some((pack_id, &pack_reader)),
                rows,
                Some(&wrong_type_schema),
            )
            .unwrap_err();
        assert!(err.is_corrupt());

        let missing_required_schema = FormatSchema::try_new(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("required_new", PhysicalType::Int64, false),
        ])
        .unwrap();
        let err = reader
            .verify_full_with_pack(
                Some((pack_id, &pack_reader)),
                rows,
                Some(&missing_required_schema),
            )
            .unwrap_err();
        assert!(err.is_corrupt());

        let subset_schema = FormatSchema::try_new(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        ])
        .unwrap();
        let err = reader
            .verify_full_with_pack(Some((pack_id, &pack_reader)), rows, Some(&subset_schema))
            .unwrap_err();
        assert!(err.is_corrupt());

        // 4. pack = None when .cetra references pack_ids fails.
        let err = reader.verify_full_with_pack(None, rows, None).unwrap_err();
        assert!(err.is_corrupt());

        // 5. Wrong expected_pack_id fails.
        let err = reader
            .verify_full_with_pack(Some(([0xCDu8; 16], &pack_reader)), rows, None)
            .unwrap_err();
        assert!(err.is_corrupt());

        // 6. Corrupt PackHeader at offset 0 (pack_id byte flipped).
        {
            let mut bad_pack = pack_bytes.clone();
            bad_pack[16] ^= 0xFF;
            // Open with small tail hint so open() doesn't read header at 0; verify_full_with_pack MUST catch it!
            let bad_pr = ChunkPackReader::open_with_tail_hint(
                Arc::new(SliceReader::new(bad_pack)),
                Some(ps.toc_stored_len),
            )
            .unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 7. Corrupt ChunkHashTable CRC.
        {
            let mut bad_pack = pack_bytes.clone();
            bad_pack[ps.hash_table_off as usize] ^= 0x55;
            let bad_pr = ChunkPackReader::open(Arc::new(SliceReader::new(bad_pack))).unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 8. Corrupt TrigramSkipSection CRC.
        {
            let mut bad_pack = pack_bytes.clone();
            bad_pack[ps.trigram_off as usize + 12] ^= 0xAA;
            let bad_pr = ChunkPackReader::open(Arc::new(SliceReader::new(bad_pack))).unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 9. Corrupt EdgeTable CRC.
        {
            let mut bad_pack = pack_bytes.clone();
            bad_pack[ps.edge_table_off as usize + 16] ^= 0xFF;
            let bad_pr = ChunkPackReader::open(Arc::new(SliceReader::new(bad_pack))).unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 10. Corrupt .ctpk frame payload byte.
        {
            let mut bad_pack = pack_bytes;
            let f0 = &pack_reader.toc().frames[0];
            bad_pack[f0.offset as usize + 16] ^= 0x80;
            let bad_pr = ChunkPackReader::open(Arc::new(SliceReader::new(bad_pack))).unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 11. Out-of-bounds chunk_id: pack with same pack_id but fewer chunks than .cetra references.
        {
            let mut small_pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
            small_pb.intern_chunk(b"only-one-chunk-payload").unwrap();
            let mut small_pack_bytes = Vec::new();
            small_pb.finish(&mut small_pack_bytes).unwrap();
            let small_pr =
                ChunkPackReader::open(Arc::new(SliceReader::new(small_pack_bytes))).unwrap();
            assert!(small_pr.toc().chunks.len() < pack_reader.toc().chunks.len());
            let err = reader
                .verify_full_with_pack(Some((pack_id, &small_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 12. Corrupt .cetra header (opened via cached meta so open doesn't touch offset 0).
        {
            let mut bad_statam = statam_bytes;
            bad_statam[0] ^= 0xFF;
            let bad_r = CetraReader::open_with_shared_meta(
                Arc::new(SliceReader::new(bad_statam)),
                Arc::new(reader.meta().clone()),
                None,
            )
            .unwrap();
            let err = bad_r
                .verify_full_with_pack(Some((pack_id, &pack_reader)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }

        // 13. Healthy L0Fast file (no external pack) passes with pack = None.
        {
            let schema = spans_test_schema();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: vec![100, 200],
                                unit: crate::types::TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(
                                FixedBinaryBuffer::try_new(16, vec![[1u8; 16]; 2].into_flattened())
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(["short", &"L0_LARGE_".repeat(500)])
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
            let opts = test_spans_write_options(WriteProfile::L0Fast);
            let mut l0_bytes = Vec::new();
            {
                let mut w =
                    CetraWriter::new(Cursor::new(&mut l0_bytes), Arc::clone(&schema), opts, None)
                        .unwrap();
                w.write_batch(&batch).unwrap();
                w.finish().unwrap();
            }
            let l0_reader = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
            l0_reader
                .verify_full_with_pack(None, 2, Some(&schema))
                .unwrap();
        }
    }

    #[test]
    fn verify_full_with_pack_detects_corrupt_dict_section() {
        let pack_id = [0xDEu8; 16];
        // Need >= 2 MiB raw (~300 x 8.2 KiB = ~2.4 MiB) to trigger Zstd dictionary training.
        let (statam_bytes, pack_bytes, rows) = build_l1_spans_with_pack(pack_id, true, 300);
        let reader = CetraReader::open(Arc::new(SliceReader::new(statam_bytes)), None).unwrap();
        let pack_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        reader
            .verify_full_with_pack(Some((pack_id, &pack_reader)), rows, None)
            .unwrap();

        let ps = pack_reader.postscript();
        #[cfg(not(miri))]
        assert!(
            ps.dict_len > 0,
            "expected Zstd dict training on >= 2 MiB raw payload"
        );
        if ps.dict_len > 0 {
            let mut bad_pack = pack_bytes;
            let corrupt_off = (ps.dict_off as usize + 16).max(PACK_HEADER_LEN);
            bad_pack[corrupt_off] ^= 0xFF;
            let bad_pr = ChunkPackReader::open(Arc::new(SliceReader::new(bad_pack))).unwrap();
            let err = reader
                .verify_full_with_pack(Some((pack_id, &bad_pr)), rows, None)
                .unwrap_err();
            assert!(err.is_corrupt());
        }
    }
}
