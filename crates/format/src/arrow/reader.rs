//! Synchronous high-level Arrow readers: [`ArrowCetraReader`] over [`CetraReader`] and the
//! streaming [`ArrowCetraScanIter`] over [`CetraScanIter`].
//!
//! Every method converts the native [`crate::DecodedBatch`] output to a [`RecordBatch`] whose
//! schema restores the file's Arrow logical types (see [`super::resolve_file_arrow_schema`]).

use std::collections::HashMap;
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;

use super::decoded_batch_to_record_batch;
use super::schema::{resolve_file_arrow_schema, validate_and_project_arrow_schema};
use crate::error::FormatError;
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::RangeReader;
#[cfg(not(target_arch = "wasm32"))]
use crate::io::{DirPackResolver, FileReader};
use crate::reader::{
    CetraFileMeta, CetraReader, CetraScanIter, MapReadMode, PackResolver, ScanRequest,
};

/// Synchronous Arrow [`RecordBatch`] reader wrapping [`CetraReader`].
///
/// Its `Debug` output logs only counts and flags (never paths or payload bytes).
pub struct ArrowCetraReader {
    reader: Arc<CetraReader>,
    schema: SchemaRef,
}

impl fmt::Debug for ArrowCetraReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let meta = self.reader.meta();
        f.debug_struct("ArrowCetraReader")
            .field("row_count", &meta.row_count())
            .field("num_row_groups", &meta.num_row_groups())
            .field("num_columns", &self.schema.fields().len())
            .field(
                "has_arrow_schema_ipc",
                &meta.schema_meta.arrow_schema_ipc.is_some(),
            )
            .field("has_embedded_pack", &meta.has_embedded_pack())
            .finish()
    }
}

impl ArrowCetraReader {
    /// Opens a `.cetra` file from `reader`, resolving external `.ctpk` packs through `packs`.
    pub fn open(
        reader: Arc<dyn RangeReader>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::from_reader(Arc::new(CetraReader::open(reader, packs)?))
    }

    /// Opens a local `.cetra` file with a single tail read.
    ///
    /// Embedded `.ctpk` packs are read through the file itself. External `.ctpk` packs are
    /// resolved from the file's directory (`<uuid>.ctpk`, or `FLAG_HAS_PACK_PATHS` relative paths).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(path: impl AsRef<Path>) -> Result<Self, FormatError> {
        let path = path.as_ref();
        let file_reader: Arc<dyn RangeReader> = Arc::new(FileReader::open(path)?);
        let meta = CetraFileMeta::read_from(file_reader.as_ref(), None)?;
        let packs: Option<Arc<dyn PackResolver>> = if meta.has_embedded_pack() {
            None
        } else {
            Some(Arc::new(DirPackResolver::for_cetra_file(path, &meta)?))
        };
        let inner = CetraReader::open_with_meta(file_reader, meta, packs)?;
        Self::from_reader(Arc::new(inner))
    }

    /// Opens a `.cetra` file using pre-read [`CetraFileMeta`] (no extra reads).
    pub fn open_with_meta(
        reader: Arc<dyn RangeReader>,
        meta: CetraFileMeta,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::from_reader(Arc::new(CetraReader::open_with_meta(reader, meta, packs)?))
    }

    /// Opens a `.cetra` file reusing an externally cached [`CetraFileMeta`] (no extra reads).
    pub fn open_with_shared_meta(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::from_reader(Arc::new(CetraReader::open_with_shared_meta(
            reader, meta, packs,
        )?))
    }

    /// Wraps an already-opened [`CetraReader`] (for example one configured with `with_executor`),
    /// resolving and validating its Arrow [`SchemaRef`].
    pub fn from_reader(reader: Arc<CetraReader>) -> Result<Self, FormatError> {
        let schema = resolve_file_arrow_schema(reader.meta())?;
        Ok(Self { reader, schema })
    }

    /// The file's Arrow schema (restored from `arrow_schema_ipc`, or the canonical schema).
    pub fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The file's parsed metadata.
    pub fn meta(&self) -> &CetraFileMeta {
        self.reader.meta()
    }

    /// The wrapped native reader.
    pub fn inner(&self) -> &Arc<CetraReader> {
        &self.reader
    }

    /// Verifies every checksum in the file and its packs.
    pub fn verify_full(&self) -> Result<(), FormatError> {
        self.reader.verify_full()
    }

    /// Scans `req` and returns every matching batch as a [`RecordBatch`].
    pub fn scan(&self, req: &ScanRequest) -> Result<Vec<RecordBatch>, FormatError> {
        let target = validate_and_project_arrow_schema(
            &self.schema,
            req.projection.as_deref(),
            &req.field_paths,
        )?;
        self.reader
            .scan(req)?
            .into_iter()
            .map(|batch| decoded_batch_to_record_batch(batch, &target))
            .collect()
    }

    /// Hooked variant of [`Self::scan`] enforcing cooperative `cancel` and exact `budget` rollback
    /// (on error, `budget.size()` returns to its value before the call).
    pub fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        let before = budget.as_ref().map(|b| b.size());
        let mut iter = self.scan_iter(req)?;
        let mut out = Vec::new();
        loop {
            match iter.next_batch(cancel, budget.as_deref_mut()) {
                Ok(Some(batch)) => out.push(batch),
                Ok(None) => return Ok(out),
                Err(err) => {
                    shrink_to(budget, before);
                    return Err(err);
                }
            }
        }
    }

    /// Opens a streaming [`ArrowCetraScanIter`] for `req`.
    pub fn scan_iter(&self, req: ScanRequest) -> Result<ArrowCetraScanIter, FormatError> {
        let target_schema = validate_and_project_arrow_schema(
            &self.schema,
            req.projection.as_deref(),
            &req.field_paths,
        )?;
        let inner = self.reader.scan_iter(req)?;
        Ok(ArrowCetraScanIter {
            inner,
            target_schema,
            failed: false,
        })
    }

    /// Materializes the requested global `row_indices` (out-of-range indices are ignored),
    /// reading `req.projection`, `req.field_paths`, `req.map_projections` and `req.read_threads`.
    ///
    /// The wrapped reader's executor is used (see [`Self::from_reader`]); `req.executor` is not read.
    pub fn take_rows(
        &self,
        row_indices: &[u64],
        req: &ScanRequest,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        self.take_rows_with_hooks(row_indices, req, None, None)
    }

    /// Hooked variant of [`Self::take_rows`] enforcing cooperative `cancel` and `budget` rollback.
    pub fn take_rows_with_hooks(
        &self,
        row_indices: &[u64],
        req: &ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let target = validate_and_project_arrow_schema(
            &self.schema,
            req.projection.as_deref(),
            &req.field_paths,
        )?;
        let map_modes = self.map_projection_modes(&req.map_projections)?;
        let before = budget.as_ref().map(|b| b.size());
        // The native reader rolls `budget` back itself when it fails.
        let decoded = self.reader.take_rows_with_limits_and_map_proj(
            row_indices,
            req.projection.as_deref(),
            &Arc::new(map_modes),
            &req.field_paths,
            req.read_threads,
            cancel,
            budget.as_deref_mut(),
        )?;
        let converted: Result<Vec<RecordBatch>, FormatError> = decoded
            .into_iter()
            .map(|batch| decoded_batch_to_record_batch(batch, &target))
            .collect();
        match converted {
            Ok(batches) => Ok(batches),
            Err(err) => {
                shrink_to(budget, before);
                Err(err)
            }
        }
    }

    /// Validates `requested` map projections against the file schema and normalizes them exactly
    /// like the native scan path (`Full` is omitted, `Keys` is sorted and deduplicated).
    fn map_projection_modes(
        &self,
        requested: &HashMap<String, MapReadMode>,
    ) -> Result<HashMap<usize, MapReadMode>, FormatError> {
        let format = self.reader.meta().schema();
        let mut out = HashMap::with_capacity(requested.len());
        for (col_name, mode) in requested {
            let cidx = format
                .index_of(col_name)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "map_projections column not found in schema",
                })?;
            if !format.fields()[cidx].data_type.is_map_utf8() {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_projections specified for non-Map<Utf8, Utf8, nullable> column",
                });
            }
            match mode {
                MapReadMode::Full => {}
                MapReadMode::KeysOnly => {
                    out.insert(cidx, MapReadMode::KeysOnly);
                }
                MapReadMode::Keys(keys) => {
                    let mut deduped = keys.clone();
                    deduped.sort_unstable();
                    deduped.dedup();
                    out.insert(cidx, MapReadMode::Keys(deduped));
                }
            }
        }
        Ok(out)
    }
}

/// Streaming synchronous Arrow scan cursor wrapping [`CetraScanIter`].
///
/// After any error the cursor is sticky-failed: every later call returns
/// `FormatError::Corrupt`. Its `Debug` output logs only the column count and failure flag.
pub struct ArrowCetraScanIter {
    inner: CetraScanIter,
    target_schema: SchemaRef,
    failed: bool,
}

impl fmt::Debug for ArrowCetraScanIter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArrowCetraScanIter")
            .field("num_columns", &self.target_schema.fields().len())
            .field("failed", &self.failed)
            .finish()
    }
}

impl ArrowCetraScanIter {
    /// The Arrow schema of every batch this cursor yields.
    pub fn schema(&self) -> &SchemaRef {
        &self.target_schema
    }

    /// Returns the next [`RecordBatch`], or `Ok(None)` when the scan is exhausted.
    pub fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<RecordBatch>, FormatError> {
        self.check_not_failed()?;
        let before = budget.as_ref().map(|b| b.size());
        let outcome = match self.inner.next_batch(cancel, budget.as_deref_mut()) {
            Ok(Some(decoded)) => {
                decoded_batch_to_record_batch(decoded, &self.target_schema).map(Some)
            }
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        self.settle(outcome, budget, before)
    }

    /// Like [`Self::next_batch`], also returning the file-global row indices of the batch's rows.
    pub fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<(RecordBatch, Vec<u64>)>, FormatError> {
        self.check_not_failed()?;
        let before = budget.as_ref().map(|b| b.size());
        let outcome = match self
            .inner
            .next_batch_with_row_ids(cancel, budget.as_deref_mut())
        {
            Ok(Some((decoded, row_ids))) => {
                decoded_batch_to_record_batch(decoded, &self.target_schema)
                    .map(|batch| Some((batch, row_ids)))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        self.settle(outcome, budget, before)
    }

    fn check_not_failed(&self) -> Result<(), FormatError> {
        if self.failed {
            return Err(FormatError::Corrupt {
                reason: "arrow scan iter polled after failure",
            });
        }
        Ok(())
    }

    /// Marks the cursor failed and restores `budget` on error; passes successful steps through.
    fn settle<T>(
        &mut self,
        outcome: Result<T, FormatError>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
        before: Option<usize>,
    ) -> Result<T, FormatError> {
        outcome.inspect_err(|_| {
            self.failed = true;
            shrink_to(budget, before);
        })
    }
}

impl Iterator for ArrowCetraScanIter {
    type Item = Result<RecordBatch, FormatError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch(None, None).transpose()
    }
}

/// Shrinks `budget` back to `before` when it grew past that baseline.
fn shrink_to(budget: Option<&mut (dyn MemoryBudget + '_)>, before: Option<usize>) {
    if let (Some(budget), Some(before)) = (budget, before) {
        let now = budget.size();
        if now > before {
            budget.shrink(now - before);
        }
    }
}

#[cfg(all(test, feature = "write"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use arrow::compute::{cast, concat_batches, take_record_batch};
    use arrow_array::cast::AsArray;
    use arrow_array::types::Int64Type;
    use arrow_array::{
        Array, ArrayRef, Int64Array, IntervalMonthDayNanoArray, ListArray, MapArray, RecordBatch,
        StringArray, StringViewArray, StructArray, UInt32Array,
    };
    use arrow_buffer::{IntervalMonthDayNano, OffsetBuffer};
    use arrow_schema::{DataType, Field, Fields, IntervalUnit, Schema};

    use super::*;
    use crate::arrow::test_fixtures::all_types_batch;
    use crate::arrow::{
        arrow_schema_to_format, decode_arrow_schema_ipc, encode_arrow_schema_ipc,
        format_schema_to_arrow,
    };
    use crate::format::MAX_LOGICAL_COLUMNS;
    use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
    use crate::{
        AtomicCancelFlag, CetraWriter, EmbeddedPackOptions, FixedMemoryBudget,
        InMemoryPackResolver, PackMode, SliceReader, SubstringQuery, TopKSpec, WriteOptions,
        WriteProfile, format_pack_uuid, record_batch_to_decoded_batch,
    };

    #[derive(Clone, Copy)]
    enum TestPacks {
        Embedded,
        External,
        ExternalWithPaths,
    }

    struct WrittenFile {
        bytes: Vec<u8>,
        /// `(pack_id, pack bytes)` for the external modes.
        pack: Option<([u8; 16], Vec<u8>)>,
    }

    /// Writes `batches` (all of `schema`) with `ipc` as `arrow_schema_ipc`.
    fn write_file(
        schema: &Arc<Schema>,
        batches: &[RecordBatch],
        packs: TestPacks,
        ipc: Option<Vec<u8>>,
    ) -> WrittenFile {
        let format = Arc::new(arrow_schema_to_format(schema).unwrap());
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.row_group_size = 3;
        opts.mini_block_size = 64;
        opts.arrow_schema_ipc = ipc;
        let mut bytes = Vec::new();
        let pack = match packs {
            TestPacks::Embedded => {
                opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
                    pack_options: PackWriteOptions::default(),
                    spill_threshold_bytes: crate::DEFAULT_EMBEDDED_PACK_SPILL_BYTES,
                });
                let mut writer = CetraWriter::new(
                    std::io::Cursor::new(&mut bytes),
                    Arc::clone(&format),
                    opts,
                    None,
                )
                .unwrap();
                for batch in batches {
                    let decoded = record_batch_to_decoded_batch(batch, &format).unwrap();
                    writer.write_batch(&decoded).unwrap();
                }
                writer.finish().unwrap();
                None
            }
            TestPacks::External | TestPacks::ExternalWithPaths => {
                let pack_id = [0x22u8; 16];
                opts.pack_mode = PackMode::External;
                opts.pack_id = Some(pack_id);
                if matches!(packs, TestPacks::ExternalWithPaths) {
                    opts.pack_paths = vec!["packs/p0.ctpk".to_owned()];
                }
                let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
                {
                    let mut writer = CetraWriter::new(
                        std::io::Cursor::new(&mut bytes),
                        Arc::clone(&format),
                        opts,
                        Some(&mut pack_builder),
                    )
                    .unwrap();
                    for batch in batches {
                        let decoded = record_batch_to_decoded_batch(batch, &format).unwrap();
                        writer.write_batch(&decoded).unwrap();
                    }
                    writer.finish().unwrap();
                }
                let mut pack_bytes = Vec::new();
                pack_builder.finish(&mut pack_bytes).unwrap();
                Some((pack_id, pack_bytes))
            }
        };
        WrittenFile { bytes, pack }
    }

    /// Writes the `.cetra` file and its external pack (if any) under `dir`.
    fn materialize(dir: &Path, written: &WrittenFile, packs: TestPacks) -> PathBuf {
        let path = dir.join("data.cetra");
        std::fs::write(&path, &written.bytes).unwrap();
        if let Some((pack_id, pack_bytes)) = &written.pack {
            let rel = match packs {
                TestPacks::ExternalWithPaths => "packs/p0.ctpk".to_owned(),
                _ => format!("{}.ctpk", format_pack_uuid(*pack_id)),
            };
            let pack_path = dir.join(rel);
            std::fs::create_dir_all(pack_path.parent().unwrap()).unwrap();
            std::fs::write(pack_path, pack_bytes).unwrap();
        }
        path
    }

    fn all_types_three_times() -> (Arc<Schema>, Vec<RecordBatch>, RecordBatch) {
        let (schema, batch, _) = all_types_batch();
        let batches = vec![batch.clone(), batch.clone(), batch];
        let expected = canonical_batch(&schema, &concat_batches(&schema, &batches).unwrap());
        (schema, batches, expected)
    }

    /// Restates `batch` in the schema a file written with `schema` reads back as: the Arrow IPC
    /// round trip canonicalizes `Timestamp(u, Some(""))` to a naive timestamp.
    fn canonical_batch(schema: &Schema, batch: &RecordBatch) -> RecordBatch {
        let canonical =
            Arc::new(decode_arrow_schema_ipc(&encode_arrow_schema_ipc(schema).unwrap()).unwrap());
        let columns = batch
            .columns()
            .iter()
            .zip(canonical.fields())
            .map(|(col, field)| {
                if col.data_type() == field.data_type() {
                    Arc::clone(col)
                } else {
                    cast(col, field.data_type()).unwrap()
                }
            })
            .collect();
        RecordBatch::try_new(canonical, columns).unwrap()
    }

    fn encoded_ipc(schema: &Schema) -> Option<Vec<u8>> {
        Some(encode_arrow_schema_ipc(schema).unwrap())
    }

    /// Asserts that `got` holds the same rows and column values as `want`.
    fn assert_same_rows(got: &[RecordBatch], want: &RecordBatch) {
        let got_rows: usize = got.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(got_rows, want.num_rows());
        if got.is_empty() {
            return;
        }
        let merged = concat_batches(&got[0].schema(), got).unwrap();
        assert_eq!(merged.num_columns(), want.num_columns());
        for (g, w) in merged.columns().iter().zip(want.columns()) {
            assert_eq!(g.to_data(), w.to_data());
        }
    }

    fn col_index(schema: &Schema, name: &str) -> usize {
        schema.index_of(name).unwrap()
    }

    #[test]
    fn arrow_cetra_reader_open_scan_iter_take_rows_and_external_packs() {
        let (schema, batches, expected) = all_types_three_times();
        let total = expected.num_rows() as u64;
        for packs in [
            TestPacks::Embedded,
            TestPacks::External,
            TestPacks::ExternalWithPaths,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let written = write_file(&schema, &batches, packs, encoded_ipc(&schema));
            let path = materialize(dir.path(), &written, packs);

            let reader = ArrowCetraReader::open_file(&path).unwrap();
            assert_eq!(reader.schema().as_ref(), expected.schema().as_ref());
            assert_eq!(reader.meta().row_count(), total);
            reader.verify_full().unwrap();

            // Privacy-safe Debug: no path, no payload text.
            let dbg = format!("{reader:?}");
            assert!(dbg.contains("row_count"));
            assert!(!dbg.contains(dir.path().to_string_lossy().as_ref()));

            assert_same_rows(&reader.scan(&ScanRequest::default()).unwrap(), &expected);

            let mut budget = FixedMemoryBudget::new(usize::MAX);
            assert_same_rows(
                &reader
                    .scan_with_hooks(ScanRequest::default(), None, Some(&mut budget))
                    .unwrap(),
                &expected,
            );
            assert!(budget.size() > 0);

            let collected: Vec<RecordBatch> = reader
                .scan_iter(ScanRequest::default())
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_same_rows(&collected, &expected);

            let mut iter = reader.scan_iter(ScanRequest::default()).unwrap();
            assert!(format!("{iter:?}").contains("num_columns"));
            let mut ids = Vec::new();
            while let Some((_batch, row_ids)) = iter.next_batch_with_row_ids(None, None).unwrap() {
                ids.extend(row_ids);
            }
            assert_eq!(ids, (0..total).collect::<Vec<u64>>());

            // Out-of-range indices are ignored; rows 0, 2, 5 come back in file order.
            let taken = reader
                .take_rows(&[5, 0, 2, 2, 999], &ScanRequest::default())
                .unwrap();
            let want_taken =
                take_record_batch(&expected, &UInt32Array::from(vec![0u32, 2, 5])).unwrap();
            assert_same_rows(&taken, &want_taken);

            // External packs also open through the in-memory `open` path.
            if let Some((pack_id, pack_bytes)) = &written.pack
                && matches!(packs, TestPacks::External)
            {
                let mut packs_map = InMemoryPackResolver::new();
                packs_map
                    .insert_bytes(*pack_id, pack_bytes.clone())
                    .unwrap();
                let mem = ArrowCetraReader::open(
                    Arc::new(SliceReader::new(written.bytes.clone())),
                    Some(Arc::new(packs_map)),
                )
                .unwrap();
                assert_same_rows(&mem.scan(&ScanRequest::default()).unwrap(), &expected);
            }
        }
    }

    #[test]
    fn arrow_cetra_reader_projection_top_k_and_ilike() {
        let (schema, batches, expected) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();

        // Reordered projection keeps the restored fields.
        let reordered = reader
            .scan(&ScanRequest {
                projection: Some(vec![1, 0]),
                ..ScanRequest::default()
            })
            .unwrap();
        let want_schema = expected.schema().project(&[1, 0]).unwrap();
        assert_eq!(reordered[0].schema().as_ref(), &want_schema);

        // Duplicate indices repeat the column.
        let dup = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 0]),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(dup[0].num_columns(), 2);

        // Empty projection yields row-count-only batches.
        let empty = reader
            .scan(&ScanRequest {
                projection: Some(vec![]),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            empty.iter().map(RecordBatch::num_rows).sum::<usize>(),
            expected.num_rows()
        );

        // Top-K on i64 descending, limit 2.
        let i64_idx = col_index(&schema, "i64");
        let top = reader
            .scan(&ScanRequest {
                top_k: Some(TopKSpec {
                    col_idx: i64_idx,
                    descending: true,
                    limit: 2,
                }),
                ..ScanRequest::default()
            })
            .unwrap();
        let got_top = concat_batches(&top[0].schema(), &top).unwrap();
        assert_eq!(got_top.num_rows(), 2);
        let mut want_vals: Vec<i64> = expected
            .column(i64_idx)
            .as_primitive::<Int64Type>()
            .iter()
            .flatten()
            .collect();
        want_vals.sort_unstable_by(|a, b| b.cmp(a));
        let mut got_vals: Vec<i64> = got_top
            .column(i64_idx)
            .as_primitive::<Int64Type>()
            .iter()
            .flatten()
            .collect();
        got_vals.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(got_vals, want_vals[..2].to_vec());

        // ILIKE substring on a Utf8 column matches the same rows as a case-insensitive count.
        let utf8_idx = col_index(&schema, "utf8");
        let utf8 = expected.column(utf8_idx).as_string::<i32>();
        let needle = utf8
            .iter()
            .flatten()
            .find(|s| s.is_ascii() && !s.is_empty())
            .unwrap()
            .to_owned();
        let want_rows = utf8
            .iter()
            .flatten()
            .filter(|s| {
                s.to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
            })
            .count();
        let ilike = reader
            .scan(&ScanRequest {
                substrings: vec![vec![SubstringQuery::ilike("utf8", needle)]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            ilike.iter().map(RecordBatch::num_rows).sum::<usize>(),
            want_rows
        );

        // Cancellation is observed before any work.
        let flag = Arc::new(AtomicCancelFlag::new());
        flag.cancel();
        let cancel: Arc<dyn CancelFlag> = flag;
        assert!(matches!(
            reader.scan_with_hooks(ScanRequest::default(), Some(&cancel), None),
            Err(FormatError::Cancelled)
        ));
        assert!(matches!(
            reader.take_rows_with_hooks(&[0], &ScanRequest::default(), Some(&cancel), None),
            Err(FormatError::Cancelled)
        ));
    }

    #[test]
    fn arrow_cetra_reader_map_projections_and_field_paths() {
        // Map projections on the all-types fixture.
        let (schema, batches, expected) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();
        let map_idx = col_index(&schema, "map_utf8");

        let keys_only = reader
            .scan(&ScanRequest {
                projection: Some(vec![map_idx]),
                map_projections: HashMap::from([("map_utf8".to_owned(), MapReadMode::KeysOnly)]),
                ..ScanRequest::default()
            })
            .unwrap();
        let mut values_seen = 0usize;
        for batch in &keys_only {
            let map = batch.column(0).as_any().downcast_ref::<MapArray>().unwrap();
            let values = map.values().as_string::<i32>();
            assert!(values.iter().flatten().all(str::is_empty));
            values_seen += values.len();
        }
        assert!(values_seen > 0 || expected.num_rows() == 0);

        let keys = reader
            .scan(&ScanRequest {
                projection: Some(vec![map_idx]),
                map_projections: HashMap::from([(
                    "map_utf8".to_owned(),
                    MapReadMode::Keys(vec!["k1".to_owned(), "k1".to_owned()]),
                )]),
                ..ScanRequest::default()
            })
            .unwrap();
        for batch in &keys {
            let map = batch.column(0).as_any().downcast_ref::<MapArray>().unwrap();
            assert!(
                map.keys()
                    .as_string::<i32>()
                    .iter()
                    .flatten()
                    .all(|k| k == "k1")
            );
        }

        // Invalid map projections fail before any output.
        for bad in ["utf8", "no_such_column"] {
            let err = reader
                .take_rows(
                    &[0],
                    &ScanRequest {
                        map_projections: HashMap::from([(bad.to_owned(), MapReadMode::KeysOnly)]),
                        ..ScanRequest::default()
                    },
                )
                .unwrap_err();
            assert!(matches!(err, FormatError::SchemaMismatch { .. }));
        }

        // field_paths on a List<Struct<role, content>> column keeps only `role`, its
        // Utf8View type, and its field metadata.
        let (msg_schema, msg_batch) = messages_schema_and_batch();
        let msg_written = write_file(
            &msg_schema,
            std::slice::from_ref(&msg_batch),
            TestPacks::Embedded,
            encoded_ipc(&msg_schema),
        );
        let msg_dir = tempfile::tempdir().unwrap();
        let msg_path = materialize(msg_dir.path(), &msg_written, TestPacks::Embedded);
        let msg_reader = ArrowCetraReader::open_file(&msg_path).unwrap();
        let pruned = msg_reader
            .scan(&ScanRequest {
                projection: Some(vec![1]),
                field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
                ..ScanRequest::default()
            })
            .unwrap();
        let list = pruned[0]
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .unwrap();
        let st = list
            .values()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        assert_eq!(st.num_columns(), 1);
        assert_eq!(st.fields()[0].name(), "role");
        assert_eq!(st.fields()[0].data_type(), &DataType::Utf8View);
        assert_eq!(
            st.fields()[0].metadata().get("tag").map(String::as_str),
            Some("r")
        );
        let roles = st.column(0).as_string_view();
        assert_eq!(roles.value(0), "user");
        assert!(roles.is_null(4));

        // field_paths on a non-struct column fails before any I/O.
        let err = msg_reader
            .scan(&ScanRequest {
                field_paths: HashMap::from([("id".to_owned(), vec!["x".to_owned()])]),
                ..ScanRequest::default()
            })
            .unwrap_err();
        assert!(matches!(err, FormatError::SchemaMismatch { .. }));
    }

    /// Three rows of `id: Int64` and `messages: List<Struct<role: Utf8View (metadata), content: Utf8>>`.
    fn messages_schema_and_batch() -> (Arc<Schema>, RecordBatch) {
        let role_field = Field::new("role", DataType::Utf8View, true)
            .with_metadata(HashMap::from([("tag".to_owned(), "r".to_owned())]));
        let content_field = Field::new("content", DataType::Utf8, true);
        let struct_fields = Fields::from(vec![role_field, content_field]);
        let item = Arc::new(Field::new(
            "item",
            DataType::Struct(struct_fields.clone()),
            true,
        ));
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("messages", DataType::List(Arc::clone(&item)), true),
        ]));
        let roles = StringViewArray::from(vec![
            Some("user"),
            Some("assistant"),
            Some("tool"),
            Some("user"),
            None,
        ]);
        let contents = StringArray::from(vec![Some("hi"), None, Some("x"), Some("yo"), Some("z")]);
        let structs = StructArray::new(
            struct_fields,
            vec![Arc::new(roles) as ArrayRef, Arc::new(contents) as ArrayRef],
            None,
        );
        let list = ListArray::new(
            item,
            OffsetBuffer::new(vec![0i32, 2, 2, 5].into()),
            Arc::new(structs),
            None,
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])) as ArrayRef,
                Arc::new(list) as ArrayRef,
            ],
        )
        .unwrap();
        (schema, batch)
    }

    #[test]
    fn arrow_cetra_reader_synthesizes_schema_without_arrow_schema_ipc() {
        let (schema, batches, expected) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, None);
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();

        assert!(reader.meta().schema_meta.arrow_schema_ipc.is_none());
        let canonical = format_schema_to_arrow(reader.meta().schema());
        assert_eq!(reader.schema().as_ref(), &canonical);
        let got = reader.scan(&ScanRequest::default()).unwrap();
        assert_eq!(
            got.iter().map(RecordBatch::num_rows).sum::<usize>(),
            expected.num_rows()
        );
    }

    #[test]
    fn arrow_cetra_reader_rejects_corrupt_or_mismatched_arrow_schema_ipc() {
        let (schema, batches, _) = all_types_three_times();
        let other = Schema::new(vec![Field::new("other", DataType::Int64, true)]);
        let dir = tempfile::tempdir().unwrap();

        // Valid IPC bytes for a different schema.
        let mismatched = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&other));
        let path = materialize(dir.path(), &mismatched, TestPacks::Embedded);
        let err = ArrowCetraReader::open_file(&path).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "got {err:?}");

        // Tampered IPC bytes.
        let tampered = write_file(&schema, &batches, TestPacks::Embedded, Some(vec![0xAB; 24]));
        let path = materialize(dir.path(), &tampered, TestPacks::Embedded);
        assert!(ArrowCetraReader::open_file(&path).is_err());
    }

    #[test]
    fn arrow_cetra_reader_error_paths_roll_back_budget() {
        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();

        // Out-of-bounds projection.
        let err = reader
            .scan(&ScanRequest {
                projection: Some(vec![999]),
                ..ScanRequest::default()
            })
            .unwrap_err();
        assert!(matches!(err, FormatError::SchemaMismatch { .. }));

        // Over-wide projection is rejected with no budget growth.
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(128).unwrap();
        let err = reader
            .take_rows_with_hooks(
                &[0],
                &ScanRequest {
                    projection: Some(vec![0; MAX_LOGICAL_COLUMNS + 1]),
                    ..ScanRequest::default()
                },
                None,
                Some(&mut budget),
            )
            .unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
        assert_eq!(budget.size(), 128);

        // Memory exhaustion inside take_rows rolls back to the baseline.
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = reader
            .take_rows_with_hooks(&[0, 1, 2], &ScanRequest::default(), None, Some(&mut tight))
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);

        // Same for scan_with_hooks.
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = reader
            .scan_with_hooks(ScanRequest::default(), None, Some(&mut tight))
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);
    }

    #[test]
    fn arrow_cetra_scan_iter_sticky_failure_after_budget_error() {
        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();

        let mut iter = reader.scan_iter(ScanRequest::default()).unwrap();
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = iter
            .next_batch_with_row_ids(None, Some(&mut tight))
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);

        // Sticky: later polls fail without touching the reader.
        assert!(matches!(
            iter.next_batch(None, None),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            iter.next(),
            Some(Err(FormatError::Corrupt { .. }))
        ));
    }

    #[test]
    fn conversion_failure_rolls_back_budget_and_sticks() {
        // The file stores `1 month, 3 days` as MonthDayNano, but its arrow_schema_ipc declares
        // YearMonth. The IPC is compatible (every interval unit maps to PhysicalType::Interval),
        // so open succeeds; the conversion then fails because YearMonth cannot hold days.
        let stored = Arc::new(Schema::new(vec![Field::new(
            "iv",
            DataType::Interval(IntervalUnit::MonthDayNano),
            true,
        )]));
        let declared = Schema::new(vec![Field::new(
            "iv",
            DataType::Interval(IntervalUnit::YearMonth),
            true,
        )]);
        let batch = RecordBatch::try_new(
            Arc::clone(&stored),
            vec![Arc::new(IntervalMonthDayNanoArray::from(vec![Some(
                IntervalMonthDayNano::new(1, 3, 0),
            )])) as ArrayRef],
        )
        .unwrap();
        let written = write_file(
            &stored,
            std::slice::from_ref(&batch),
            TestPacks::Embedded,
            encoded_ipc(&declared),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = materialize(dir.path(), &written, TestPacks::Embedded);
        let reader = ArrowCetraReader::open_file(&path).unwrap();
        assert_eq!(
            reader.schema().field(0).data_type(),
            &DataType::Interval(IntervalUnit::YearMonth)
        );

        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(128).unwrap();

        let err = reader
            .scan_with_hooks(ScanRequest::default(), None, Some(&mut budget))
            .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        let err = reader
            .take_rows_with_hooks(&[0], &ScanRequest::default(), None, Some(&mut budget))
            .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        let mut iter = reader.scan_iter(ScanRequest::default()).unwrap();
        let err = iter.next_batch(None, Some(&mut budget)).unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        // Sticky: the next poll fails with Corrupt and leaves the budget alone.
        let err = iter.next_batch(None, Some(&mut budget)).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);
    }
}
