//! Asynchronous high-level Arrow readers: [`AsyncArrowCetraReader`] over [`AsyncCetraReader`] and
//! the streaming [`AsyncArrowCetraScanStream`] over [`AsyncCetraScanStream`].
//!
//! The futures are `Send` on native targets and `!Send` on `wasm32`, like the drivers underneath.
//! Every method converts the native [`crate::DecodedBatch`] output to a [`RecordBatch`] whose
//! schema restores the file's Arrow logical types (see [`super::schema::resolve_file_arrow_schema`]).

use std::fmt;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
#[cfg(feature = "object_store")]
use object_store::ObjectStore;
#[cfg(feature = "object_store")]
use object_store::path::Path;

use super::decoded_batch_to_record_batch;
use super::schema::{resolve_file_arrow_schema, validate_and_project_arrow_schema};
use crate::async_io::{
    AsyncCetraReader, AsyncCetraScanStream, AsyncMemoryBudget, AsyncPackCache, AsyncPackResolver,
    AsyncRangeReader, BudgetRollbackGuard, StreamStepGuard,
};
use crate::error::FormatError;
use crate::hooks::CancelFlag;
#[cfg(feature = "object_store")]
use crate::object_store_io::{ObjectStorePackResolver, ObjectStoreRangeReader};
use crate::reader::{CetraFileMeta, ScanRequest};

/// Asynchronous Arrow [`RecordBatch`] reader wrapping [`AsyncCetraReader`]
/// (`Send + Sync` on native; `!Send` futures on `wasm32`).
///
/// Its `Debug` output logs only counts and flags (never paths, URLs or payload bytes).
pub struct AsyncArrowCetraReader {
    inner: AsyncCetraReader,
    schema: SchemaRef,
}

impl fmt::Debug for AsyncArrowCetraReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let meta = self.inner.meta();
        f.debug_struct("AsyncArrowCetraReader")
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

impl AsyncArrowCetraReader {
    /// Opens a `.cetra` object from `reader`, resolving external `.ctpk` packs through `packs`.
    pub async fn open(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::open_with_tail_hint(reader, packs, None).await
    }

    /// Like [`Self::open`], with an explicit tail hint in bytes.
    pub async fn open_with_tail_hint(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError> {
        let inner = AsyncCetraReader::open_with_tail_hint(reader, packs, tail_hint).await?;
        Self::from_reader(inner)
    }

    /// Like [`Self::open_with_tail_hint`], sharing an [`AsyncPackCache`] across readers.
    pub async fn open_with_pack_cache(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
        pack_cache: Arc<AsyncPackCache>,
    ) -> Result<Self, FormatError> {
        let inner =
            AsyncCetraReader::open_with_pack_cache(reader, packs, tail_hint, pack_cache).await?;
        Self::from_reader(inner)
    }

    /// Opens a `.cetra` object from any [`ObjectStore`] in 1 RTT via a suffix-range tail read
    /// (with automatic `HEAD` fallback when suffix range is unsupported) and attaches
    /// [`ObjectStorePackResolver::for_cetra_location`] for external `.ctpk` packs
    /// (embedded packs never reach the resolver).
    #[cfg(feature = "object_store")]
    pub async fn open_object_store(
        store: Arc<dyn ObjectStore>,
        location: Path,
        is_remote: bool,
    ) -> Result<Self, FormatError> {
        let resolver = Arc::new(ObjectStorePackResolver::for_cetra_location(
            Arc::clone(&store),
            &location,
            is_remote,
        ));
        let reader = Arc::new(ObjectStoreRangeReader::open(store, location, is_remote).await?);
        Self::open(reader, Some(resolver)).await
    }

    /// Zero-`head` variant of [`Self::open_object_store`] when `file_len` is already known.
    #[cfg(feature = "object_store")]
    pub async fn open_object_store_with_len(
        store: Arc<dyn ObjectStore>,
        location: Path,
        file_len: u64,
        is_remote: bool,
    ) -> Result<Self, FormatError> {
        let resolver = Arc::new(ObjectStorePackResolver::for_cetra_location(
            Arc::clone(&store),
            &location,
            is_remote,
        ));
        let reader = Arc::new(ObjectStoreRangeReader::with_len(
            store, location, file_len, is_remote,
        ));
        Self::open(reader, Some(resolver)).await
    }

    /// Wraps an already-opened [`AsyncCetraReader`], resolving and validating its Arrow [`SchemaRef`].
    pub fn from_reader(reader: AsyncCetraReader) -> Result<Self, FormatError> {
        let schema = resolve_file_arrow_schema(reader.meta())?;
        Ok(Self {
            inner: reader,
            schema,
        })
    }

    /// The file's Arrow schema (restored from `arrow_schema_ipc`, or the canonical schema).
    pub fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The file's parsed metadata.
    pub fn meta(&self) -> &Arc<CetraFileMeta> {
        self.inner.meta()
    }

    /// The wrapped native reader.
    pub fn inner(&self) -> &AsyncCetraReader {
        &self.inner
    }

    /// Scans `req` and returns every matching batch as a [`RecordBatch`].
    pub async fn scan(&self, req: ScanRequest) -> Result<Vec<RecordBatch>, FormatError> {
        self.scan_with_hooks(req, None, None).await
    }

    /// Hooked variant of [`Self::scan`] enforcing cooperative `cancel` and exact `budget` rollback.
    /// On success the budget keeps the charge of the returned batches; on error `budget.size()`
    /// returns to its value before the call.
    pub async fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        let mut guard = BudgetRollbackGuard::new(budget);
        let mut stream = self.scan_stream(req)?;
        let mut out = Vec::new();
        loop {
            match stream.next_batch(cancel, guard.budget()).await {
                Ok(Some(batch)) => out.push(batch),
                Ok(None) => {
                    guard.disarm();
                    return Ok(out);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Opens a streaming [`AsyncArrowCetraScanStream`] for `req`.
    pub fn scan_stream(&self, req: ScanRequest) -> Result<AsyncArrowCetraScanStream, FormatError> {
        let target_schema = validate_and_project_arrow_schema(
            &self.schema,
            req.projection.as_deref(),
            &req.field_paths,
        )?;
        let inner = self.inner.scan_stream(req)?;
        Ok(AsyncArrowCetraScanStream {
            inner,
            target_schema,
            failed: false,
        })
    }

    /// Materializes the rows at the file-global `row_ids` (out-of-range IDs are ignored) under the
    /// projection, field paths and map projections in `req`.
    pub async fn take_rows(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        self.take_rows_with_hooks(row_ids, req, None, None).await
    }

    /// Hooked variant of [`Self::take_rows`] enforcing cooperative `cancel` and `budget` rollback.
    /// On success the budget keeps the charge of the returned batches; on error `budget.size()`
    /// returns to its value before the call.
    pub async fn take_rows_with_hooks(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<RecordBatch>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let target = validate_and_project_arrow_schema(
            &self.schema,
            req.projection.as_deref(),
            &req.field_paths,
        )?;
        let mut guard = BudgetRollbackGuard::new(budget);
        let decoded = self
            .inner
            .take_rows_with_hooks(row_ids, req, cancel, guard.budget())
            .await?;
        let converted: Result<Vec<RecordBatch>, FormatError> = decoded
            .into_iter()
            .map(|batch| decoded_batch_to_record_batch(batch, &target))
            .collect();
        match converted {
            Ok(batches) => {
                guard.disarm();
                Ok(batches)
            }
            Err(err) => Err(err),
        }
    }
}

/// Streaming asynchronous Arrow scan cursor wrapping [`AsyncCetraScanStream`].
///
/// After any error the cursor is sticky-failed: every later call returns
/// `FormatError::Corrupt`. Its `Debug` output logs only the column count and failure flag.
pub struct AsyncArrowCetraScanStream {
    inner: AsyncCetraScanStream,
    target_schema: SchemaRef,
    failed: bool,
}

impl fmt::Debug for AsyncArrowCetraScanStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncArrowCetraScanStream")
            .field("num_columns", &self.target_schema.fields().len())
            .field("failed", &self.failed)
            .finish()
    }
}

impl AsyncArrowCetraScanStream {
    /// The Arrow schema of every batch this stream yields.
    pub fn schema(&self) -> &SchemaRef {
        &self.target_schema
    }

    /// Returns the next [`RecordBatch`], or `Ok(None)` when the scan is exhausted.
    pub async fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<RecordBatch>, FormatError> {
        Ok(self
            .next_batch_with_row_ids(cancel, budget)
            .await?
            .map(|(batch, _)| batch))
    }

    /// Like [`Self::next_batch`], also returning the file-global row indices of the batch's rows.
    pub async fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<(RecordBatch, Vec<u64>)>, FormatError> {
        if self.failed {
            return Err(FormatError::Corrupt {
                reason: "async arrow scan stream polled after failure",
            });
        }
        let mut guard = StreamStepGuard::new(&mut self.failed, budget);
        let outcome = match self
            .inner
            .next_batch_with_row_ids(cancel, guard.budget())
            .await
        {
            Ok(Some((decoded, row_ids))) => {
                decoded_batch_to_record_batch(decoded, &self.target_schema)
                    .map(|batch| Some((batch, row_ids)))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        };
        match outcome {
            Ok(next) => {
                guard.disarm();
                Ok(next)
            }
            Err(err) => {
                guard.poison();
                Err(err)
            }
        }
    }
}

#[cfg(all(test, feature = "write"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use arrow::compute::{cast, concat_batches, take_record_batch};
    use arrow_array::cast::AsArray;
    use arrow_array::types::Int64Type;
    use arrow_array::{
        Array, ArrayRef, BinaryArray, Int64Array, IntervalMonthDayNanoArray, ListArray, MapArray,
        RecordBatch, StringArray, StringViewArray, StructArray, UInt32Array,
    };
    use arrow_buffer::{IntervalMonthDayNano, OffsetBuffer};
    use arrow_schema::{DataType, Field, Fields, IntervalUnit, Schema};

    use super::*;
    use crate::arrow::test_fixtures::all_types_batch;
    use crate::arrow::{
        ArrowCetraReader, arrow_schema_to_format, decode_arrow_schema_ipc, encode_arrow_schema_ipc,
        format_schema_to_arrow,
    };
    use crate::async_io::{AsyncInMemoryPackResolver, AsyncSliceReader};
    use crate::format::MAX_LOGICAL_COLUMNS;
    #[cfg(feature = "object_store")]
    use crate::format_pack_uuid;
    use crate::hooks::MemoryBudget;
    use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
    use crate::reader::{
        InMemoryPackResolver, MapReadMode, PackResolver, SubstringQuery, TopKSpec,
    };
    use crate::{
        AtomicCancelFlag, CetraWriter, EmbeddedPackOptions, FixedMemoryBudget, PackMode,
        SliceReader, WriteOptions, WriteProfile, record_batch_to_decoded_batch,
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
        write_file_with_payload(schema, batches, packs, ipc, &[])
    }

    /// Like [`write_file`], also promoting the `payload` columns to `ExternalPayload` chunks.
    fn write_file_with_payload(
        schema: &Arc<Schema>,
        batches: &[RecordBatch],
        packs: TestPacks,
        ipc: Option<Vec<u8>>,
        payload: &[&str],
    ) -> WrittenFile {
        let format = Arc::new(arrow_schema_to_format(schema).unwrap());
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.row_group_size = 3;
        opts.mini_block_size = 64;
        opts.arrow_schema_ipc = ipc;
        opts.payload_cols = payload.iter().map(|name| (*name).to_owned()).collect();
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
                let pack_id = [0x33u8; 16];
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

    /// The pack's path relative to the `.cetra` object's directory (the object-store test).
    #[cfg(feature = "object_store")]
    fn pack_rel_path(packs: TestPacks, pack_id: [u8; 16]) -> String {
        match packs {
            TestPacks::ExternalWithPaths => "packs/p0.ctpk".to_owned(),
            _ => format!("{}.ctpk", format_pack_uuid(pack_id)),
        }
    }

    fn async_packs(written: &WrittenFile) -> Option<Arc<dyn AsyncPackResolver>> {
        written.pack.as_ref().map(|(pack_id, bytes)| {
            let mut resolver = AsyncInMemoryPackResolver::new();
            resolver.insert_bytes(*pack_id, bytes.clone());
            Arc::new(resolver) as Arc<dyn AsyncPackResolver>
        })
    }

    fn sync_packs(written: &WrittenFile) -> Option<Arc<dyn PackResolver>> {
        written.pack.as_ref().map(|(pack_id, bytes)| {
            let mut resolver = InMemoryPackResolver::new();
            resolver.insert_bytes(*pack_id, bytes.clone()).unwrap();
            Arc::new(resolver) as Arc<dyn PackResolver>
        })
    }

    /// Opens `written` in memory with the async reader, using `tail_hint` when given.
    async fn try_open_async(
        written: &WrittenFile,
        tail_hint: Option<u32>,
    ) -> Result<AsyncArrowCetraReader, FormatError> {
        let reader: Arc<dyn AsyncRangeReader> =
            Arc::new(AsyncSliceReader::new(written.bytes.clone()));
        AsyncArrowCetraReader::open_with_tail_hint(reader, async_packs(written), tail_hint).await
    }

    async fn open_async(written: &WrittenFile) -> AsyncArrowCetraReader {
        try_open_async(written, None).await.unwrap()
    }

    /// The sync reader over the same bytes, used as the parity reference.
    fn open_sync(written: &WrittenFile) -> ArrowCetraReader {
        ArrowCetraReader::open(
            Arc::new(SliceReader::new(written.bytes.clone())),
            sync_packs(written),
        )
        .unwrap()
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

    /// The non-null keys of every row of a `Map<Utf8, Utf8>` array, in row order (`None` for a null row).
    fn map_rows_keys(array: &dyn Array) -> Vec<Option<Vec<String>>> {
        let map = array.as_any().downcast_ref::<MapArray>().unwrap();
        let offsets = map.value_offsets();
        let keys = map.keys().as_string::<i32>();
        (0..map.len())
            .map(|row| {
                if map.is_null(row) {
                    return None;
                }
                let range = offsets[row] as usize..offsets[row + 1] as usize;
                Some(
                    range
                        .filter(|&i| keys.is_valid(i))
                        .map(|i| keys.value(i).to_owned())
                        .collect(),
                )
            })
            .collect()
    }

    /// Nine rows of `id: Int64`, `text: Utf8` and `blob: Binary` in three batches. The `text` and
    /// `blob` values are long and vary by row, so the payload tests can promote them.
    fn payload_schema_and_batches() -> (Arc<Schema>, Vec<RecordBatch>) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, true),
            Field::new("blob", DataType::Binary, true),
        ]));
        let batches = (0..3usize)
            .map(|b| {
                let rows: Vec<usize> = (b * 3..b * 3 + 3).collect();
                let ids = Int64Array::from(rows.iter().map(|&i| i as i64).collect::<Vec<_>>());
                let texts: Vec<Option<String>> = rows
                    .iter()
                    .map(|&i| {
                        (i != 4)
                            .then(|| format!("row-{i:03} {}", "lorem ipsum ".repeat(30 + 7 * i)))
                    })
                    .collect();
                let blobs: Vec<Option<Vec<u8>>> = rows
                    .iter()
                    .map(|&i| (i != 5).then(|| vec![i as u8; 200 + 13 * i]))
                    .collect();
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(ids) as ArrayRef,
                        Arc::new(StringArray::from_iter(texts.iter().map(Option::as_deref)))
                            as ArrayRef,
                        Arc::new(BinaryArray::from_iter(blobs.iter().map(Option::as_deref)))
                            as ArrayRef,
                    ],
                )
                .unwrap()
            })
            .collect();
        (schema, batches)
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

    /// Compile-time bounds: `Send + Sync` reader, `Send` stream and `Send` futures on native.
    #[cfg(not(target_arch = "wasm32"))]
    fn assert_send_sync<T: Send + Sync>() {}
    #[cfg(not(target_arch = "wasm32"))]
    fn assert_send_type<T: Send>() {}
    #[cfg(not(target_arch = "wasm32"))]
    fn assert_send<T: Send>(_: &T) {}

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn async_arrow_reader_futures_and_types_are_send() {
        assert_send_sync::<AsyncArrowCetraReader>();
        assert_send_type::<AsyncArrowCetraScanStream>();

        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::External, encoded_ipc(&schema));
        let reader_bytes: Arc<dyn AsyncRangeReader> =
            Arc::new(AsyncSliceReader::new(written.bytes.clone()));

        let open = AsyncArrowCetraReader::open(Arc::clone(&reader_bytes), async_packs(&written));
        assert_send(&open);
        drop(open);
        let open_hint = AsyncArrowCetraReader::open_with_tail_hint(
            Arc::clone(&reader_bytes),
            async_packs(&written),
            Some(64),
        );
        assert_send(&open_hint);
        drop(open_hint);

        let reader = open_async(&written).await;
        let scan = reader.scan(ScanRequest::default());
        assert_send(&scan);
        drop(scan);
        let take = reader.take_rows(&[0], ScanRequest::default());
        assert_send(&take);
        drop(take);

        let mut budget = FixedMemoryBudget::new(usize::MAX);
        let hooks = reader.scan_with_hooks(ScanRequest::default(), None, Some(&mut budget));
        assert_send(&hooks);
        drop(hooks);
        let take_hooks =
            reader.take_rows_with_hooks(&[0], ScanRequest::default(), None, Some(&mut budget));
        assert_send(&take_hooks);
        drop(take_hooks);

        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        let next = stream.next_batch(None, None);
        assert_send(&next);
        drop(next);
        let next_ids = stream.next_batch_with_row_ids(None, Some(&mut budget));
        assert_send(&next_ids);
        drop(next_ids);

        #[cfg(feature = "object_store")]
        {
            let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
            let by_store = AsyncArrowCetraReader::open_object_store(
                Arc::clone(&store),
                Path::from("x.cetra"),
                false,
            );
            assert_send(&by_store);
            drop(by_store);
            let by_len = AsyncArrowCetraReader::open_object_store_with_len(
                store,
                Path::from("x.cetra"),
                0,
                false,
            );
            assert_send(&by_len);
            drop(by_len);
        }
    }

    #[tokio::test]
    async fn async_arrow_reader_matches_sync_reader_on_every_layout() {
        let (schema, batches, expected) = all_types_three_times();
        let total = expected.num_rows() as u64;
        let layouts = [
            (TestPacks::Embedded, encoded_ipc(&schema)),
            (TestPacks::External, encoded_ipc(&schema)),
            (TestPacks::ExternalWithPaths, encoded_ipc(&schema)),
            // Cetra-native: no arrow_schema_ipc, so the canonical schema is synthesized.
            (TestPacks::Embedded, None),
        ];
        for (packs, ipc) in layouts {
            let has_ipc = ipc.is_some();
            let written = write_file(&schema, &batches, packs, ipc);
            let sync = open_sync(&written);
            let sync_rows = sync.scan(&ScanRequest::default()).unwrap();
            // The reference is the sync reader's output. With `arrow_schema_ipc` that restores the
            // fixture's own types; the Cetra-native canonical schema maps some of them differently
            // (for example `Decimal32` becomes `Decimal128`), so the fixture is no reference there.
            let reference = concat_batches(&sync_rows[0].schema(), &sync_rows).unwrap();
            if has_ipc {
                assert_same_rows(&sync_rows, &expected);
            }
            let reader = open_async(&written).await;
            // A tiny tail hint forces the second tail read on open.
            let hinted = try_open_async(&written, Some(64)).await.unwrap();

            for r in [&reader, &hinted] {
                assert_eq!(r.schema().as_ref(), sync.schema().as_ref());
                assert_eq!(r.meta().row_count(), total);
            }

            // Privacy-safe Debug: counts and flags only.
            let dbg = format!("{reader:?}");
            assert!(dbg.contains("row_count"));
            assert!(!dbg.contains("packs"));

            assert_same_rows(
                &reader.scan(ScanRequest::default()).await.unwrap(),
                &reference,
            );
            assert_same_rows(
                &hinted.scan(ScanRequest::default()).await.unwrap(),
                &reference,
            );

            let mut budget = FixedMemoryBudget::new(usize::MAX);
            assert_same_rows(
                &reader
                    .scan_with_hooks(ScanRequest::default(), None, Some(&mut budget))
                    .await
                    .unwrap(),
                &reference,
            );
            assert!(budget.size() > 0);

            // Out-of-range IDs are ignored; rows 0, 2, 5 come back in file order.
            let want_taken =
                take_record_batch(&reference, &UInt32Array::from(vec![0u32, 2, 5])).unwrap();
            assert_same_rows(
                &reader
                    .take_rows(&[5, 0, 2, 2, 999], ScanRequest::default())
                    .await
                    .unwrap(),
                &want_taken,
            );
            assert_same_rows(
                &sync
                    .take_rows(&[5, 0, 2, 2, 999], &ScanRequest::default())
                    .unwrap(),
                &want_taken,
            );
            let mut take_budget = FixedMemoryBudget::new(usize::MAX);
            assert_same_rows(
                &reader
                    .take_rows_with_hooks(
                        &[5, 0, 2, 2, 999],
                        ScanRequest::default(),
                        None,
                        Some(&mut take_budget),
                    )
                    .await
                    .unwrap(),
                &want_taken,
            );
            assert!(take_budget.size() > 0);
        }
    }

    #[tokio::test]
    async fn async_arrow_reader_scan_stream_yields_row_ids_and_stays_done() {
        let (schema, batches, expected) = all_types_three_times();
        let total = expected.num_rows() as u64;
        let written = write_file(&schema, &batches, TestPacks::External, encoded_ipc(&schema));
        let reader = open_async(&written).await;

        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        assert!(format!("{stream:?}").contains("num_columns"));
        let mut ids = Vec::new();
        while let Some((_batch, row_ids)) =
            stream.next_batch_with_row_ids(None, None).await.unwrap()
        {
            ids.extend(row_ids);
        }
        assert_eq!(ids, (0..total).collect::<Vec<u64>>());

        // Exhausted streams keep returning `Ok(None)`, even once cancelled.
        let flag = Arc::new(AtomicCancelFlag::new());
        flag.cancel();
        let cancel: Arc<dyn CancelFlag> = flag;
        assert!(
            stream
                .next_batch(Some(&cancel), None)
                .await
                .unwrap()
                .is_none()
        );

        // `next_batch` alone yields the same rows.
        let mut plain = reader.scan_stream(ScanRequest::default()).unwrap();
        let mut got = Vec::new();
        while let Some(batch) = plain.next_batch(None, None).await.unwrap() {
            got.push(batch);
        }
        assert_same_rows(&got, &expected);
    }

    #[tokio::test]
    async fn async_arrow_reader_projection_top_k_ilike_and_cancel() {
        let (schema, batches, expected) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let reader = open_async(&written).await;

        // Reordered projection keeps the restored fields.
        let reordered = reader
            .scan(ScanRequest {
                projection: Some(vec![1, 0]),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        let want_schema = expected.schema().project(&[1, 0]).unwrap();
        assert_eq!(reordered[0].schema().as_ref(), &want_schema);

        // Duplicate indices repeat the column.
        let dup = reader
            .scan(ScanRequest {
                projection: Some(vec![0, 0]),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(dup[0].num_columns(), 2);

        // Empty projection yields row-count-only batches.
        let empty = reader
            .scan(ScanRequest {
                projection: Some(vec![]),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(
            empty.iter().map(RecordBatch::num_rows).sum::<usize>(),
            expected.num_rows()
        );

        // Top-K on i64 descending, limit 2.
        let i64_idx = col_index(&schema, "i64");
        let top = reader
            .scan(ScanRequest {
                top_k: Some(TopKSpec {
                    col_idx: i64_idx,
                    descending: true,
                    limit: 2,
                }),
                ..ScanRequest::default()
            })
            .await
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
            .scan(ScanRequest {
                substrings: vec![vec![SubstringQuery::ilike("utf8", needle)]],
                ..ScanRequest::default()
            })
            .await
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
            reader
                .scan_with_hooks(ScanRequest::default(), Some(&cancel), None)
                .await,
            Err(FormatError::Cancelled)
        ));
        assert!(matches!(
            reader
                .take_rows_with_hooks(&[0], ScanRequest::default(), Some(&cancel), None)
                .await,
            Err(FormatError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn async_arrow_reader_map_projections_and_field_paths() {
        // Map projections on the all-types fixture.
        let (schema, batches, expected) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let reader = open_async(&written).await;
        let map_idx = col_index(&schema, "map_utf8");

        let keys_only = reader
            .scan(ScanRequest {
                projection: Some(vec![map_idx]),
                map_projections: HashMap::from([("map_utf8".to_owned(), MapReadMode::KeysOnly)]),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        // KeysOnly keeps every row and its keys, with empty values.
        let want_rows = map_rows_keys(expected.column(map_idx).as_ref());
        let got_rows: Vec<Option<Vec<String>>> = keys_only
            .iter()
            .flat_map(|batch| map_rows_keys(batch.column(0).as_ref()))
            .collect();
        assert_eq!(got_rows.len(), expected.num_rows());
        assert_eq!(got_rows, want_rows);
        let mut key_set = std::collections::BTreeSet::new();
        for batch in &keys_only {
            let map = batch.column(0).as_any().downcast_ref::<MapArray>().unwrap();
            let values = map.values().as_string::<i32>();
            assert!(
                values.iter().all(|v| v == Some("")),
                "KeysOnly values must be empty"
            );
            key_set.extend(
                map.keys()
                    .as_string::<i32>()
                    .iter()
                    .flatten()
                    .map(str::to_owned),
            );
        }
        assert_eq!(key_set.into_iter().collect::<Vec<_>>(), ["k1", "k2", "k3"]);

        // Keys(["k1"]) keeps only the "k1" entry of each row; the other rows keep their nulls.
        let keys = reader
            .scan(ScanRequest {
                projection: Some(vec![map_idx]),
                map_projections: HashMap::from([(
                    "map_utf8".to_owned(),
                    MapReadMode::Keys(vec!["k1".to_owned(), "k1".to_owned()]),
                )]),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        let want_k1: Vec<Option<Vec<String>>> = want_rows
            .iter()
            .map(|row| {
                row.as_ref()
                    .map(|ks| ks.iter().filter(|k| *k == "k1").cloned().collect())
            })
            .collect();
        let got_k1: Vec<Option<Vec<String>>> = keys
            .iter()
            .flat_map(|batch| map_rows_keys(batch.column(0).as_ref()))
            .collect();
        assert_eq!(got_k1, want_k1);
        assert!(
            got_k1.iter().flatten().any(|ks| ks == &["k1".to_owned()]),
            "the fixture has k1 rows, and they must keep k1"
        );

        // Invalid map projections fail before any output.
        for bad in ["utf8", "no_such_column"] {
            let err = reader
                .take_rows(
                    &[0],
                    ScanRequest {
                        map_projections: HashMap::from([(bad.to_owned(), MapReadMode::KeysOnly)]),
                        ..ScanRequest::default()
                    },
                )
                .await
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
        let msg_reader = open_async(&msg_written).await;
        let pruned = msg_reader
            .scan(ScanRequest {
                projection: Some(vec![1]),
                field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
                ..ScanRequest::default()
            })
            .await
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
            .scan(ScanRequest {
                field_paths: HashMap::from([("id".to_owned(), vec!["x".to_owned()])]),
                ..ScanRequest::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::SchemaMismatch { .. }));
    }

    #[tokio::test]
    async fn async_arrow_reader_synthesizes_schema_and_rejects_bad_arrow_schema_ipc() {
        let (schema, batches, expected) = all_types_three_times();

        // No arrow_schema_ipc: the canonical schema is synthesized.
        let written = write_file(&schema, &batches, TestPacks::Embedded, None);
        let reader = open_async(&written).await;
        assert!(reader.meta().schema_meta.arrow_schema_ipc.is_none());
        let canonical = format_schema_to_arrow(reader.meta().schema());
        assert_eq!(reader.schema().as_ref(), &canonical);
        assert_eq!(
            reader
                .scan(ScanRequest::default())
                .await
                .unwrap()
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            expected.num_rows()
        );

        // Valid IPC bytes for a different schema fail closed.
        let other = Schema::new(vec![Field::new("other", DataType::Int64, true)]);
        let mismatched = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&other));
        let err = try_open_async(&mismatched, None).await.unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "got {err:?}");

        // Tampered IPC bytes fail too.
        let tampered = write_file(&schema, &batches, TestPacks::Embedded, Some(vec![0xAB; 24]));
        let err = try_open_async(&tampered, None).await.unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn async_arrow_reader_payload_columns_read_through_every_pack_layout() {
        let (schema, batches) = payload_schema_and_batches();
        let expected = concat_batches(&schema, &batches).unwrap();
        let needle = "row-007";
        for packs in [
            TestPacks::Embedded,
            TestPacks::External,
            TestPacks::ExternalWithPaths,
        ] {
            let written = write_file_with_payload(
                &schema,
                &batches,
                packs,
                encoded_ipc(&schema),
                &["text", "blob"],
            );
            if let Some((_, pack_bytes)) = &written.pack {
                assert!(!pack_bytes.is_empty());
            }
            // In-memory resolver (`open_async` registers the external pack under its id).
            let reader = open_async(&written).await;
            assert_same_rows(
                &reader.scan(ScanRequest::default()).await.unwrap(),
                &expected,
            );
            let taken = reader
                .take_rows(&[8, 1, 4, 99], ScanRequest::default())
                .await
                .unwrap();
            let want_taken =
                take_record_batch(&expected, &UInt32Array::from(vec![1u32, 4, 8])).unwrap();
            assert_same_rows(&taken, &want_taken);
            let ilike = reader
                .scan(ScanRequest {
                    substrings: vec![vec![SubstringQuery::ilike("text", needle)]],
                    ..ScanRequest::default()
                })
                .await
                .unwrap();
            assert_same_rows(
                &ilike,
                &take_record_batch(&expected, &UInt32Array::from(vec![7u32])).unwrap(),
            );
        }
    }

    #[tokio::test]
    async fn async_arrow_reader_missing_external_pack_fails_the_scan() {
        let (schema, batches) = payload_schema_and_batches();
        let written = write_file_with_payload(
            &schema,
            &batches,
            TestPacks::External,
            encoded_ipc(&schema),
            &["text", "blob"],
        );
        // The resolver has no entry for the pack's id.
        let empty: Arc<dyn AsyncPackResolver> = Arc::new(AsyncInMemoryPackResolver::new());
        let reader = AsyncArrowCetraReader::open(
            Arc::new(AsyncSliceReader::new(written.bytes.clone())),
            Some(empty),
        )
        .await
        .unwrap();
        let err = reader.scan(ScanRequest::default()).await.unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn async_arrow_reader_later_batch_failure_rolls_back_the_whole_scan() {
        // The 3-row-group file: batch 1 succeeds and charges the budget, batch 2 does not fit.
        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let reader = open_async(&written).await;

        // Charge of the first batch, measured with an unlimited budget.
        let mut probe = FixedMemoryBudget::new(usize::MAX);
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        stream
            .next_batch(None, Some(&mut probe))
            .await
            .unwrap()
            .unwrap();
        let first = probe.size();
        assert!(first > 0);

        let mut tight = FixedMemoryBudget::new(128 + first);
        tight.try_grow(128).unwrap();
        let err = reader
            .scan_with_hooks(ScanRequest::default(), None, Some(&mut tight))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded), "{err:?}");
        assert_eq!(tight.size(), 128);

        // scan_stream: cancel after batch 1. The cancelled call leaves the budget as it was, and the
        // stream is then sticky-failed.
        let flag = Arc::new(AtomicCancelFlag::new());
        let cancel: Arc<dyn CancelFlag> = Arc::clone(&flag) as Arc<dyn CancelFlag>;
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        assert!(
            stream
                .next_batch(Some(&cancel), Some(&mut budget))
                .await
                .unwrap()
                .is_some()
        );
        let after_first = budget.size();
        assert!(after_first > 0);
        flag.cancel();
        let err = stream
            .next_batch(Some(&cancel), Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled), "{err:?}");
        assert_eq!(budget.size(), after_first);
        assert!(matches!(
            stream.next_batch(None, None).await,
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(feature = "object_store")]
    #[tokio::test]
    async fn async_arrow_reader_payload_via_object_store_and_missing_pack() {
        use object_store::memory::InMemory;
        use object_store::{ObjectStoreExt, PutPayload};

        let (schema, batches) = payload_schema_and_batches();
        let expected = concat_batches(&schema, &batches).unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

        for (packs, prefix) in [
            (TestPacks::External, "external"),
            (TestPacks::ExternalWithPaths, "with-paths"),
        ] {
            let written = write_file_with_payload(
                &schema,
                &batches,
                packs,
                encoded_ipc(&schema),
                &["text", "blob"],
            );
            let cetra_path = Path::from(format!("{prefix}/data.cetra"));
            store
                .put(&cetra_path, PutPayload::from(written.bytes.clone()))
                .await
                .unwrap();
            let (pack_id, pack_bytes) = written.pack.as_ref().unwrap();
            let pack_path = Path::from(format!("{prefix}/{}", pack_rel_path(packs, *pack_id)));
            store
                .put(&pack_path, PutPayload::from(pack_bytes.clone()))
                .await
                .unwrap();

            let by_head = AsyncArrowCetraReader::open_object_store(
                Arc::clone(&store),
                cetra_path.clone(),
                false,
            )
            .await
            .unwrap();
            assert_same_rows(
                &by_head.scan(ScanRequest::default()).await.unwrap(),
                &expected,
            );
            let by_len = AsyncArrowCetraReader::open_object_store_with_len(
                Arc::clone(&store),
                cetra_path,
                written.bytes.len() as u64,
                false,
            )
            .await
            .unwrap();
            assert_same_rows(
                &by_len.scan(ScanRequest::default()).await.unwrap(),
                &expected,
            );
        }

        // The object is in the store, its external pack is not.
        let written = write_file_with_payload(
            &schema,
            &batches,
            TestPacks::External,
            encoded_ipc(&schema),
            &["text", "blob"],
        );
        store
            .put(
                &Path::from("missing-pack/data.cetra"),
                PutPayload::from(written.bytes),
            )
            .await
            .unwrap();
        let reader = AsyncArrowCetraReader::open_object_store(
            Arc::clone(&store),
            Path::from("missing-pack/data.cetra"),
            false,
        )
        .await
        .unwrap();
        let err = reader.scan(ScanRequest::default()).await.unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn async_arrow_reader_error_paths_roll_back_budget() {
        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let reader = open_async(&written).await;

        // Out-of-bounds projection.
        let err = reader
            .scan(ScanRequest {
                projection: Some(vec![999]),
                ..ScanRequest::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::SchemaMismatch { .. }));

        // Over-wide projection is rejected with no budget growth.
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(128).unwrap();
        let err = reader
            .take_rows_with_hooks(
                &[0],
                ScanRequest {
                    projection: Some(vec![0; MAX_LOGICAL_COLUMNS + 1]),
                    ..ScanRequest::default()
                },
                None,
                Some(&mut budget),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
        assert_eq!(budget.size(), 128);

        // Memory exhaustion inside take_rows rolls back to the baseline.
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = reader
            .take_rows_with_hooks(&[0, 1, 2], ScanRequest::default(), None, Some(&mut tight))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);

        // Same for scan_with_hooks.
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = reader
            .scan_with_hooks(ScanRequest::default(), None, Some(&mut tight))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);

        // A stream failing on its budget rolls back and sticks.
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        let mut tight = FixedMemoryBudget::new(128 + 1);
        tight.try_grow(128).unwrap();
        let err = stream
            .next_batch_with_row_ids(None, Some(&mut tight))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded));
        assert_eq!(tight.size(), 128);
        assert!(matches!(
            stream.next_batch(None, None).await,
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            stream.next_batch_with_row_ids(None, None).await,
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[tokio::test]
    async fn async_arrow_reader_conversion_failure_rolls_back_budget_and_sticks() {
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
        let reader = open_async(&written).await;
        assert_eq!(
            reader.schema().field(0).data_type(),
            &DataType::Interval(IntervalUnit::YearMonth)
        );

        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(128).unwrap();

        let err = reader
            .scan_with_hooks(ScanRequest::default(), None, Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        let err = reader
            .take_rows_with_hooks(&[0], ScanRequest::default(), None, Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        let err = stream
            .next_batch(None, Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Overflow { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);

        // Sticky: the next poll fails with Corrupt and leaves the budget alone.
        let err = stream
            .next_batch(None, Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        assert_eq!(budget.size(), 128);
    }

    #[cfg(feature = "object_store")]
    #[tokio::test]
    async fn async_arrow_reader_open_object_store_embedded_and_external() {
        use object_store::memory::InMemory;
        use object_store::{ObjectStoreExt, PutPayload};

        let (schema, batches, expected) = all_types_three_times();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

        for (packs, prefix) in [
            (TestPacks::Embedded, "embedded"),
            (TestPacks::External, "external"),
            (TestPacks::ExternalWithPaths, "with-paths"),
        ] {
            let written = write_file(&schema, &batches, packs, encoded_ipc(&schema));
            let cetra_path = Path::from(format!("{prefix}/data.cetra"));
            store
                .put(&cetra_path, PutPayload::from(written.bytes.clone()))
                .await
                .unwrap();
            if let Some((pack_id, pack_bytes)) = &written.pack {
                let pack_path = Path::from(format!("{prefix}/{}", pack_rel_path(packs, *pack_id)));
                store
                    .put(&pack_path, PutPayload::from(pack_bytes.clone()))
                    .await
                    .unwrap();
            }

            let by_head = AsyncArrowCetraReader::open_object_store(
                Arc::clone(&store),
                cetra_path.clone(),
                false,
            )
            .await
            .unwrap();
            assert_same_rows(
                &by_head.scan(ScanRequest::default()).await.unwrap(),
                &expected,
            );

            let file_len = written.bytes.len() as u64;
            let by_len = AsyncArrowCetraReader::open_object_store_with_len(
                Arc::clone(&store),
                cetra_path,
                file_len,
                false,
            )
            .await
            .unwrap();
            assert_eq!(by_len.meta().row_count(), expected.num_rows() as u64);
            assert_same_rows(
                &by_len.scan(ScanRequest::default()).await.unwrap(),
                &expected,
            );
        }

        // Tampered arrow_schema_ipc fails closed.
        let tampered = write_file(&schema, &batches, TestPacks::Embedded, Some(vec![0xAB; 24]));
        store
            .put(
                &Path::from("tampered.cetra"),
                PutPayload::from(tampered.bytes),
            )
            .await
            .unwrap();
        let err = AsyncArrowCetraReader::open_object_store(
            Arc::clone(&store),
            Path::from("tampered.cetra"),
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");

        // A missing object is reported by the store adapter as `Corrupt`.
        let err =
            AsyncArrowCetraReader::open_object_store(store, Path::from("missing.cetra"), false)
                .await
                .unwrap_err();
        assert!(
            matches!(
                err,
                FormatError::Corrupt {
                    reason: "object not found"
                }
            ),
            "{err:?}"
        );
    }

    /// Serves reads from `inner`, and never completes the read whose index is `stall_at` or later,
    /// so a driver stops in the middle of a call and can be dropped there.
    struct StallingReader {
        inner: AsyncSliceReader,
        reads: std::sync::atomic::AtomicUsize,
        stall_at: usize,
    }

    impl AsyncRangeReader for StallingReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(
            &self,
            range: std::ops::Range<u64>,
        ) -> crate::async_io::BoxFuture<'_, Result<bytes::Bytes, FormatError>> {
            let index = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if index >= self.stall_at {
                return Box::pin(std::future::pending::<Result<bytes::Bytes, FormatError>>());
            }
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    /// Opens `written` through a [`StallingReader`] that stalls at read `stall_at`, and returns the
    /// reader with the stalling reader's counters.
    async fn open_stalling(
        written: &WrittenFile,
        stall_at: usize,
    ) -> (AsyncArrowCetraReader, Arc<StallingReader>) {
        let stalling = Arc::new(StallingReader {
            inner: AsyncSliceReader::new(written.bytes.clone()),
            reads: std::sync::atomic::AtomicUsize::new(0),
            stall_at,
        });
        let reader: Arc<dyn AsyncRangeReader> = Arc::clone(&stalling) as Arc<dyn AsyncRangeReader>;
        let reader = AsyncArrowCetraReader::open(reader, async_packs(written))
            .await
            .unwrap();
        (reader, stalling)
    }

    /// Polls `fut` once and returns `Some` when it completes. The in-memory readers never yield,
    /// so a call that is not done by then is stalled, and it is dropped here.
    async fn complete_or_drop<F: Future>(fut: F) -> Option<F::Output> {
        let mut fut = std::pin::pin!(fut);
        std::future::poll_fn(move |cx| match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => std::task::Poll::Ready(Some(out)),
            std::task::Poll::Pending => std::task::Poll::Ready(None),
        })
        .await
    }

    /// Reports cancellation from its `after`-th poll on, so a call can be cancelled partway through.
    struct CancelAfter {
        polls: std::sync::atomic::AtomicUsize,
        after: usize,
    }

    impl CancelFlag for CancelAfter {
        fn is_cancelled(&self) -> bool {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= self.after
        }
    }

    /// A [`FixedMemoryBudget`] that also remembers the largest size it reached, so a test can tell
    /// whether a call had reserved anything before it failed or was dropped.
    struct PeakBudget {
        inner: FixedMemoryBudget,
        peak: usize,
    }

    impl PeakBudget {
        fn new(limit: usize) -> Self {
            Self {
                inner: FixedMemoryBudget::new(limit),
                peak: 0,
            }
        }

        fn peak(&self) -> usize {
            self.peak
        }
    }

    impl MemoryBudget for PeakBudget {
        fn try_grow(&mut self, delta: usize) -> Result<(), FormatError> {
            self.inner.try_grow(delta)?;
            self.peak = self.peak.max(self.inner.size());
            Ok(())
        }

        fn shrink(&mut self, delta: usize) {
            self.inner.shrink(delta);
        }

        fn size(&self) -> usize {
            self.inner.size()
        }
    }

    /// Stalls each scan, take and top-k step at every one of its reads in turn. Dropping a call
    /// there leaves the caller's budget at the size it had before the call.
    #[tokio::test]
    async fn dropped_arrow_async_calls_roll_their_budget_back_at_every_read() {
        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let i64_idx = col_index(&schema, "i64");
        let topk = ScanRequest {
            top_k: Some(TopKSpec {
                col_idx: i64_idx,
                descending: true,
                limit: 5,
            }),
            ..ScanRequest::default()
        };
        let ids = [0u64, 1, 4, 5];

        // Scan: count the reads of `open` and of a complete scan.
        let (probe, counter) = open_stalling(&written, usize::MAX).await;
        let opened = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        probe.scan(ScanRequest::default()).await.unwrap();
        let total = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert!(total > opened + 1, "the scan must read");
        for stall_at in opened..total {
            let (reader, _) = open_stalling(&written, stall_at).await;
            let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            assert!(
                complete_or_drop(reader.scan_with_hooks(
                    ScanRequest::default(),
                    None,
                    Some(&mut budget)
                ))
                .await
                .is_none(),
                "read {stall_at} must stall the scan"
            );
            assert_eq!(budget.size(), 7, "a scan dropped at read {stall_at} leaks");
        }

        // Take: the same sweep over `take_rows_with_hooks`.
        let (probe, counter) = open_stalling(&written, usize::MAX).await;
        let opened = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        probe.take_rows(&ids, ScanRequest::default()).await.unwrap();
        let total = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert!(total > opened, "the take must read");
        for stall_at in opened..total {
            let (reader, _) = open_stalling(&written, stall_at).await;
            let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            assert!(
                complete_or_drop(reader.take_rows_with_hooks(
                    &ids,
                    ScanRequest::default(),
                    None,
                    Some(&mut budget)
                ))
                .await
                .is_none(),
                "read {stall_at} must stall the take"
            );
            assert_eq!(budget.size(), 7, "a take dropped at read {stall_at} leaks");
        }

        // Cancelled after a row group of the take reserved: the Arrow take rolls back as well.
        let (reader, _) = open_stalling(&written, usize::MAX).await;
        let mut grew_before_a_cancel = false;
        for after in 0..256 {
            let cancel: Arc<dyn CancelFlag> = Arc::new(CancelAfter {
                polls: std::sync::atomic::AtomicUsize::new(0),
                after,
            });
            let mut budget = PeakBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            match reader
                .take_rows_with_hooks(
                    &ids,
                    ScanRequest::default(),
                    Some(&cancel),
                    Some(&mut budget),
                )
                .await
            {
                Ok(_) => {
                    assert!(budget.size() > 7, "a completed take keeps its reservation");
                    break;
                }
                Err(err) => {
                    assert!(matches!(err, FormatError::Cancelled), "{err:?}");
                    grew_before_a_cancel |= budget.peak() > 7;
                    assert_eq!(
                        budget.size(),
                        7,
                        "a take cancelled after {after} polls leaks"
                    );
                }
            }
        }
        assert!(
            grew_before_a_cancel,
            "no cancel point came after a row group reserved memory"
        );

        // Top-k stream: the same sweep over one `next_batch_with_row_ids` step.
        let (probe, counter) = open_stalling(&written, usize::MAX).await;
        let opened = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        let mut stream = probe.scan_stream(topk.clone()).unwrap();
        let mut probe_budget = FixedMemoryBudget::new(usize::MAX / 2);
        assert!(
            stream
                .next_batch_with_row_ids(None, Some(&mut probe_budget))
                .await
                .unwrap()
                .is_some()
        );
        let total = counter.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert!(total > opened, "the top-k step must read");
        for stall_at in opened..total {
            let (reader, _) = open_stalling(&written, stall_at).await;
            let mut stream = reader.scan_stream(topk.clone()).unwrap();
            let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            assert!(
                complete_or_drop(stream.next_batch_with_row_ids(None, Some(&mut budget)))
                    .await
                    .is_none(),
                "read {stall_at} must stall the top-k step"
            );
            assert_eq!(
                budget.size(),
                7,
                "a top-k step dropped at read {stall_at} leaks"
            );
        }
    }

    /// A top-k step dropped before it reserved anything leaves the Arrow stream usable: the budget
    /// does not move, and the same stream resumes with the batch a fresh stream yields first.
    #[tokio::test]
    async fn dropped_arrow_top_k_step_that_reserved_nothing_leaves_the_stream_usable() {
        use std::sync::atomic::Ordering;

        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let topk = ScanRequest {
            top_k: Some(TopKSpec {
                col_idx: col_index(&schema, "i64"),
                descending: true,
                limit: 5,
            }),
            ..ScanRequest::default()
        };
        let (expected, expected_ids) = open_async(&written)
            .await
            .scan_stream(topk.clone())
            .unwrap()
            .next_batch_with_row_ids(None, None)
            .await
            .unwrap()
            .unwrap();

        let switch = Arc::new(SwitchReader {
            inner: AsyncSliceReader::new(written.bytes.clone()),
            stalled: std::sync::atomic::AtomicBool::new(false),
        });
        let reader = AsyncArrowCetraReader::open(switch.clone(), async_packs(&written))
            .await
            .unwrap();
        let mut stream = reader.scan_stream(topk).unwrap();
        switch.stalled.store(true, Ordering::SeqCst);
        let mut budget = PeakBudget::new(usize::MAX / 2);
        budget.try_grow(7).unwrap();
        assert!(
            complete_or_drop(stream.next_batch_with_row_ids(None, Some(&mut budget)))
                .await
                .is_none()
        );
        assert_eq!(
            budget.peak(),
            7,
            "a step that reserved nothing never grew the budget"
        );
        assert_eq!(budget.size(), 7);

        switch.stalled.store(false, Ordering::SeqCst);
        let (batch, row_ids) = stream
            .next_batch_with_row_ids(None, Some(&mut budget))
            .await
            .unwrap()
            .expect("the resumed stream yields its first batch");
        assert_eq!(batch, expected);
        assert_eq!(row_ids, expected_ids);
        assert!(budget.size() > 7);
    }

    /// Serves reads from `inner` while `stalled` is `false`; while it is `true` every read stays
    /// pending, so a call can be dropped there and resumed after the flag is cleared.
    struct SwitchReader {
        inner: AsyncSliceReader,
        stalled: std::sync::atomic::AtomicBool,
    }

    impl AsyncRangeReader for SwitchReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(
            &self,
            range: std::ops::Range<u64>,
        ) -> crate::async_io::BoxFuture<'_, Result<bytes::Bytes, FormatError>> {
            if self.stalled.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(std::future::pending::<Result<bytes::Bytes, FormatError>>());
            }
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    /// A stream step dropped before it reserved anything must not poison the Arrow stream: the
    /// budget is unchanged, and the same stream resumes with the batch it would have yielded.
    #[tokio::test]
    async fn dropped_arrow_step_that_reserved_nothing_leaves_the_stream_usable() {
        use std::sync::atomic::Ordering;

        let (schema, batches, _) = all_types_three_times();
        let written = write_file(&schema, &batches, TestPacks::Embedded, encoded_ipc(&schema));
        let expected = open_async(&written)
            .await
            .scan_stream(ScanRequest::default())
            .unwrap()
            .next_batch(None, None)
            .await
            .unwrap()
            .unwrap();

        let switch = Arc::new(SwitchReader {
            inner: AsyncSliceReader::new(written.bytes.clone()),
            stalled: std::sync::atomic::AtomicBool::new(false),
        });
        let reader = AsyncArrowCetraReader::open(switch.clone(), async_packs(&written))
            .await
            .unwrap();
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        switch.stalled.store(true, Ordering::SeqCst);
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        budget.try_grow(7).unwrap();
        assert!(
            complete_or_drop(stream.next_batch_with_row_ids(None, Some(&mut budget)))
                .await
                .is_none()
        );
        assert_eq!(
            budget.size(),
            7,
            "a step that reserved nothing leaves the budget alone"
        );

        switch.stalled.store(false, Ordering::SeqCst);
        let (batch, _) = stream
            .next_batch_with_row_ids(None, Some(&mut budget))
            .await
            .unwrap()
            .expect("the resumed stream yields its first batch");
        assert_eq!(batch.num_rows(), expected.num_rows());
        assert_eq!(batch, expected);
        assert!(budget.size() > 7);
    }
}
