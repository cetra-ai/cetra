//! Native Statam `ScanSource` with metadata caching, SBBF/zone-map/trigram/shredded-map
//! pushdown, CNF OR substring pushdown, 3VL `FilterExpr` per-file exact-pushed vs residual
//! splitting, RG partitioning with `WorkerPoolExecutor`, zero-I/O `COUNT(*)`, direct `take_rows`,
//! mini-block streaming, inline tombstones, cooperative cancellation, exact memory reservation
//! accounting, and corrupt-file `Suspects` reporting.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use cetra_column::{
    Batch, CancelToken, Column, ColumnError, DataType, Field, FlatColumn, FlatData, Reservation,
    ScalarValue, Schema, Selection,
};
use cetra_core::schema::traces;
use cetra_format::codec::dict::FileDict;
use cetra_format::format::BLOCK_FLAG_HAS_NAN;
use cetra_format::simd::bloom::BloomIndex;
use cetra_format::{
    BlockEntry, CetraFileMeta, CetraReader, CetraScanIter, ChunkPackReader, CoalesceMode,
    ExternalPackHint, FilterExpr, FormatError, IdLookup, LocalityGroup, MapReadMode, PackResolver,
    PackToc, Predicate, RangeReader, ScanRequest, SubstringQuery, TaskExecutor, TimeRange,
    ZonePred, ZoneValue, cetra_bloom_hash, pack_open_tail_hint, zone_map_may_match,
};
use cetra_query::exec::source::collect_expr_map_projections;
use cetra_query::exec::{
    ExecContext, IdLookupHint, MapProjection, PartitionStream, ScanSource, ScanSpec,
};
use cetra_query::{BinaryOp, EvalContext, Expr, QueryError, ScalarFn, UnaryOp, covered_predicate};
use chrono::NaiveDate;

use crate::catalog::{FileId, FileMeta, FileTable, PackMeta};
use crate::deletion::{PendingDeletion, applicable};
use crate::format_io::io::open_range_reader;
use crate::format_io::time_column;
use crate::objects::StorageIo;
use crate::unwind::guard_sync;
use crate::verify::Suspects;

use super::metadata_cache::MetadataCache;
use super::{
    DAY_NS, WorkerPoolExecutor, apply_tombstones_and_filters, day_of_ns, reconcile_res,
    rollback_res, to_tombstone_specs, tombstone_table,
};

/// Return type of [`CetraSource::open_with_row_coords`].
pub(crate) type PartitionStreamsWithSchema = (Vec<Box<dyn PartitionStream>>, Arc<Schema>);

/// Virtual column name appended by [`CetraSource::open_with_row_coords`] carrying the
/// 0-based `u32` file ordinal (as `I64`) into `CetraSource::files`.
pub(crate) const ROW_COORD_FILE_COL: &str = "__cetra_file_ord";
/// Virtual column name appended by [`CetraSource::open_with_row_coords`] carrying the
/// 0-based file-global `u64` row index (as `I64`).
pub(crate) const ROW_COORD_ROW_COL: &str = "__cetra_row_idx";

/// Minimum uncached file byte size before `open_partitions` eagerly reads Hot Tail metadata
/// to split Row Groups across worker partitions (`16 MiB`).
const RG_SPLIT_OPEN_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum rows emitted per 0-column batch on the zero-I/O `COUNT(*)` fast path.
const ZERO_IO_COUNT_MAX_CHUNK: usize = 65_536;
/// Matches `cetra_format::parallel::MAX_PARALLEL_THREADS` (which is `pub(crate)` in `cetra-format`).
const MAX_QUERY_READ_THREADS: usize = 32;

/// Native Statam [`ScanSource`].
#[derive(Clone)]
pub(crate) struct CetraSource {
    io: StorageIo,
    table: FileTable,
    schema: Arc<Schema>,
    files: Vec<Arc<FileMeta>>,
    deletions: Arc<[Arc<PendingDeletion>]>,
    metadata_cache: Arc<MetadataCache>,
    suspects: Suspects,
    runtime: tokio::runtime::Handle,
    /// When `true`, files whose mini-blocks exceed `exec_ctx.batch_size` are read in
    /// `exec_ctx.batch_size` row windows via `take_rows` (used by k-way compaction merge so
    /// many concurrent input streams stay within `compaction.max_memory`).
    chunk_to_batch_size: bool,
}

impl fmt::Debug for CetraSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CetraSource")
            .field("table", &self.table.as_str())
            .field("files", &self.files.len())
            .field("deletions", &self.deletions.len())
            .field("schema_len", &self.schema.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct FileWork {
    file_ordinal: u32,
    file: Arc<FileMeta>,
    rg_indices: Option<Vec<usize>>,
}

struct PrunedFile {
    file_ordinal: u32,
    file: Arc<FileMeta>,
    cached: Option<(Arc<CetraFileMeta>, Vec<usize>)>,
}

impl CetraSource {
    /// Creates a [`CetraSource`] over `files` backed by `io`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        io: StorageIo,
        table: FileTable,
        schema: Arc<Schema>,
        files: Vec<Arc<FileMeta>>,
        deletions: Arc<[Arc<PendingDeletion>]>,
        metadata_cache: Arc<MetadataCache>,
        suspects: Suspects,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            io,
            table,
            schema,
            files,
            deletions,
            metadata_cache,
            suspects,
            runtime,
            chunk_to_batch_size: false,
        }
    }

    /// Bounds per-batch decoded rows to `exec_ctx.batch_size` when a file's mini-blocks
    /// are larger than `exec_ctx.batch_size` (used by compaction's k-way merge).
    pub(crate) fn with_chunk_to_batch_size(mut self) -> Self {
        self.chunk_to_batch_size = true;
        self
    }

    fn prune_files_indexed(
        &self,
        spec: &ScanSpec,
    ) -> Result<Vec<(u32, Arc<FileMeta>)>, QueryError> {
        let min_ns = spec.time_range.min_ns;
        let max_ns = spec.time_range.max_ns;
        if let (Some(lo), Some(hi)) = (min_ns, max_ns)
            && lo > hi
        {
            return Ok(Vec::new());
        }
        if spec.id_lookups.iter().any(id_lookup_is_empty) {
            return Ok(Vec::new());
        }

        let (day_start, day_end) = file_day_bounds(self.table, min_ns, max_ns);

        // `around_ns` applies ONLY to `Spans`/`Traces` when `spec.id_lookups` contains a
        // `trace_id` `Fixed16` lookup and `time_range` is open (D154).
        let has_trace_lookup = spec.id_lookups.iter().any(|h| {
            matches!(
                h,
                IdLookupHint::Fixed16 { column, .. } if column == traces::TRACE_ID
            )
        });
        let around_window = if self.table != FileTable::Scores
            && has_trace_lookup
            && min_ns.is_none()
            && max_ns.is_none()
        {
            spec.time_range
                .around_ns
                .map(|t| (t.saturating_sub(DAY_NS), t.saturating_add(DAY_NS)))
        } else {
            None
        };

        let mut kept = Vec::new();
        for (idx, file) in self.files.iter().enumerate() {
            if file.rows == 0 {
                continue;
            }
            if file.day < day_start || file.day > day_end {
                continue;
            }
            if !file_overlaps(file, min_ns, max_ns) {
                continue;
            }
            if let Some((lo, hi)) = around_window
                && !file_overlaps(file, Some(lo), Some(hi))
            {
                continue;
            }
            let ord = u32::try_from(idx).map_err(|_| QueryError::TooLarge)?;
            kept.push((ord, Arc::clone(file)));
        }
        Ok(kept)
    }

    #[cfg(test)]
    fn prune_files(&self, spec: &ScanSpec) -> Vec<Arc<FileMeta>> {
        self.prune_files_indexed(spec)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, f)| f)
            .collect()
    }

    /// Prunes files against `spec` using file-level metadata (day bounds, time range, `around_ns`,
    /// and empty `id_lookups`), returning `(file_ordinal, file_meta)` pairs in `self.files` order.
    pub(crate) fn prune_files_for_spec(
        &self,
        spec: &ScanSpec,
    ) -> Result<Vec<(u32, Arc<FileMeta>)>, QueryError> {
        self.prune_files_indexed(spec)
    }

    fn row_coord_schema(&self, spec: &ScanSpec) -> Result<Arc<Schema>, QueryError> {
        let base_schema = self.projected_schema(spec)?;
        let mut fields = base_schema.fields().to_vec();
        fields.push(Field::new(ROW_COORD_FILE_COL, DataType::I64, false));
        fields.push(Field::new(ROW_COORD_ROW_COL, DataType::I64, false));
        Schema::try_new_arc(fields).map_err(Into::into)
    }

    /// Opens partition streams emitting the projected columns from `spec` PLUS two trailing
    /// `I64` coordinate columns ([`ROW_COORD_FILE_COL`], [`ROW_COORD_ROW_COL`]) suitable for
    /// a subsequent [`Self::take_rows`] Phase-2 fetch.
    pub(crate) fn open_with_row_coords(
        &self,
        spec: &ScanSpec,
        ctx: &ExecContext,
    ) -> Result<PartitionStreamsWithSchema, QueryError> {
        let coord_schema = self.row_coord_schema(spec)?;
        let streams = self.open_partitions_inner(spec, ctx, Arc::clone(&coord_schema), true)?;
        Ok((streams, coord_schema))
    }

    /// Opens partition streams for a pre-pruned subset of `kept_files` (each preserving its
    /// original `file_ordinal` into `self.files`), emitting the projected columns from `spec`
    /// PLUS [`ROW_COORD_FILE_COL`] and [`ROW_COORD_ROW_COL`] for a subsequent [`Self::take_rows`].
    pub(crate) fn open_with_row_coords_for_files(
        &self,
        spec: &ScanSpec,
        kept_files: Vec<(u32, Arc<FileMeta>)>,
        ctx: &ExecContext,
    ) -> Result<PartitionStreamsWithSchema, QueryError> {
        let coord_schema = self.row_coord_schema(spec)?;
        let streams = self.open_partitions_for_kept_files(
            spec,
            kept_files,
            ctx,
            Arc::clone(&coord_schema),
            true,
        )?;
        Ok((streams, coord_schema))
    }

    /// Opens partition streams for a pre-pruned subset of `kept_files` using the exact
    /// projected schema of `spec` (without row-coordinate columns).
    pub(crate) fn open_partitions_for_files(
        &self,
        spec: &ScanSpec,
        kept_files: Vec<(u32, Arc<FileMeta>)>,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let out_schema = self.projected_schema(spec)?;
        self.open_partitions_for_kept_files(spec, kept_files, ctx, out_schema, false)
    }

    /// Directly materializes the requested `(file_ordinal, row_idx)` coordinates with
    /// `projection` using [`CetraReader::take_rows_with_limits`], respecting cancellation,
    /// `Reservation` accounting, schema evolution, metadata caching, and corrupt-file reporting.
    ///
    /// Duplicate `(file_ordinal, row_idx)` coordinates are deduplicated and rows are returned in
    /// ascending `(file_ordinal, row_idx)` order (not input `coords` order); callers needing a
    /// specific order must re-sort the returned batches.
    pub(crate) fn take_rows(
        &self,
        coords: &[(u32, u64)],
        projection: &[usize],
        ctx: &ExecContext,
        res: &mut Reservation,
    ) -> Result<Vec<Batch>, QueryError> {
        for &idx in projection {
            if idx >= self.schema.len() {
                return Err(ColumnError::InvalidBatch {
                    reason: "projection index out of bounds",
                }
                .into());
            }
        }
        let out_schema = Arc::new(self.schema.project(projection)?);
        if coords.is_empty() {
            return Ok(Vec::new());
        }
        if ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }

        let mut by_file: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for &(file_ord, row_idx) in coords {
            if (file_ord as usize) >= self.files.len() {
                return Err(QueryError::internal("take_rows file ordinal out of bounds"));
            }
            by_file.entry(file_ord).or_default().push(row_idx);
        }

        let touched_files: Vec<Arc<FileMeta>> = by_file
            .keys()
            .map(|&ord| Arc::clone(&self.files[ord as usize]))
            .collect();
        self.suspects.record(&touched_files);

        let res_before = res.size();
        let out_batches = run_off_current_thread(&self.io, &self.runtime, || {
            self.take_rows_inner(&by_file, projection, &out_schema, ctx, res, res_before)
        })
        .inspect_err(|_| rollback_res(Some(res), res_before))?;

        let total_bytes: usize = out_batches
            .iter()
            .map(Batch::memory_bytes)
            .fold(0usize, usize::saturating_add);
        reconcile_res(Some(res), res_before, total_bytes)?;
        Ok(out_batches)
    }

    fn take_rows_inner(
        &self,
        by_file: &BTreeMap<u32, Vec<u64>>,
        projection: &[usize],
        out_schema: &Arc<Schema>,
        ctx: &ExecContext,
        res: &mut Reservation,
        res_before: usize,
    ) -> Result<Vec<Batch>, QueryError> {
        let (read_threads, executor) =
            make_query_executor(ctx, ctx.target_partitions.clamp(1, MAX_QUERY_READ_THREADS));

        if by_file.len() <= 1 || read_threads <= 1 {
            let mut out_batches: Vec<Batch> = Vec::new();
            for (&file_ord, row_ids) in by_file {
                let batches = self
                    .take_rows_one_file(
                        file_ord,
                        row_ids,
                        projection,
                        out_schema,
                        ctx,
                        read_threads,
                        executor.clone(),
                        res,
                    )
                    .inspect_err(|_| rollback_res(Some(res), res_before))?;
                out_batches.extend(batches);
            }
            return Ok(out_batches);
        }

        let file_jobs: Vec<(u32, &[u64])> =
            by_file.iter().map(|(&o, r)| (o, r.as_slice())).collect();
        let workers = file_jobs.len().min(read_threads);
        let per_file_threads = (read_threads / workers).max(1);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        type TakeFileSlot = std::sync::Mutex<Option<Result<(Vec<Batch>, Reservation), QueryError>>>;
        let slots: Vec<TakeFileSlot> = (0..file_jobs.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        let failed = std::sync::atomic::AtomicBool::new(false);
        let mut first_err: Option<QueryError> = None;

        std::thread::scope(|s| {
            let mut handles: Vec<std::thread::ScopedJoinHandle<'_, ()>> =
                Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(s.spawn(|| {
                    loop {
                        if failed.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= file_jobs.len() {
                            break;
                        }
                        let result = if ctx.eval.cancel.is_cancelled() {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                            Err(QueryError::Cancelled)
                        } else if failed.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        } else {
                            let (file_ord, row_ids) = file_jobs[idx];
                            let mut file_res = ctx.pool.register("statam_take_file", false);
                            self.take_rows_one_file(
                                file_ord,
                                row_ids,
                                projection,
                                out_schema,
                                ctx,
                                per_file_threads,
                                executor.clone(),
                                &mut file_res,
                            )
                            .map(|batches| (batches, file_res))
                        };
                        if result.is_err() {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if let Ok(mut guard) = slots[idx].lock() {
                            *guard = Some(result);
                        }
                    }
                }));
            }
            for handle in handles {
                if handle.join().is_err() {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    if first_err.is_none() {
                        first_err = Some(QueryError::internal("statam take_rows worker panicked"));
                    }
                }
            }
        });

        let mut out_batches: Vec<Batch> = Vec::new();
        let mut missing_slot = false;
        for slot in slots {
            let entry = match slot.into_inner() {
                Ok(entry) => entry,
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(QueryError::internal("statam take_rows worker panicked"));
                    }
                    continue;
                }
            };
            match entry {
                Some(Ok((batches, file_res))) => {
                    if first_err.is_none() && !missing_slot {
                        out_batches.extend(batches);
                    }
                    drop(file_res);
                }
                Some(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                None => {
                    if first_err.is_none() {
                        missing_slot = true;
                    }
                }
            }
        }
        if first_err.is_none() && missing_slot {
            first_err = Some(QueryError::internal("missing statam take_rows slot"));
        }
        if let Some(err) = first_err {
            drop(out_batches);
            rollback_res(Some(res), res_before);
            return Err(err);
        }

        Ok(out_batches)
    }

    #[allow(clippy::too_many_arguments)]
    fn take_rows_one_file(
        &self,
        file_ord: u32,
        row_ids: &[u64],
        projection: &[usize],
        out_schema: &Arc<Schema>,
        ctx: &ExecContext,
        read_threads: usize,
        executor: Option<Arc<dyn TaskExecutor>>,
        res: &mut Reservation,
    ) -> Result<Vec<Batch>, QueryError> {
        if ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let file = &self.files[file_ord as usize];
        let rr = open_range_reader(
            &self.io,
            &file.path,
            file.size,
            self.runtime.clone(),
            ctx.eval.cancel.clone(),
        )
        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;

        let (meta, tail) = if let Some(cached) = self.metadata_cache.get_cetra(file.id) {
            (cached, None)
        } else {
            let (loaded, tail_start, tail) = guard_sync(|| {
                CetraFileMeta::read_from_with_hint_and_tail(rr.as_ref(), Some(file.footer_size))
            })
            .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
            let meta = Arc::new(loaded);
            self.metadata_cache.insert_cetra(file.id, Arc::clone(&meta));
            (meta, Some((tail_start, tail)))
        };
        let _refresh_guard = ActiveWeightsGuard {
            cache: &self.metadata_cache,
            file_id: file.id,
            pack_id: file.pack.as_ref().map(|p| p.id),
            armed: true,
        };

        let file_schema = &meta.schema_meta.schema;
        let full_to_file =
            validate_file_schema(&self.schema, file_schema, &self.suspects, file.id)?;
        let mut file_proj = Vec::with_capacity(projection.len());
        let mut slots = Vec::with_capacity(projection.len());
        let mut has_missing_col = false;
        let mut all_nullable_match = true;
        for &full_idx in projection {
            match full_to_file[full_idx] {
                Some(file_idx) => {
                    let file_pos = file_proj.len();
                    file_proj.push(file_idx);
                    all_nullable_match &= self.schema.fields()[full_idx].nullable
                        == file_schema.fields()[file_idx].nullable;
                    slots.push(ScanColSlot::FromFile(file_pos));
                }
                None => {
                    has_missing_col = true;
                    slots.push(ScanColSlot::FillNull(
                        self.schema.fields()[full_idx].data_type.clone(),
                    ));
                }
            }
        }
        let file_batch_schema = build_file_batch_schema(
            &self.schema,
            file_schema,
            &full_to_file,
            projection,
            out_schema,
            has_missing_col,
            all_nullable_match,
        )?;

        let packs: Option<Arc<dyn PackResolver>> = file.pack.as_ref().map(|pack| {
            Arc::new(SingleFilePackResolver {
                pack: pack.clone(),
                pack_hint: meta.pack_hint(pack.id).cloned(),
                io: self.io.clone(),
                metadata_cache: Arc::clone(&self.metadata_cache),
                runtime: self.runtime.clone(),
                cancel: ctx.eval.cancel.clone(),
            }) as Arc<dyn PackResolver>
        });

        let mut reader = guard_sync(|| {
            CetraReader::open_with_shared_meta_and_tail(rr, Arc::clone(&meta), packs, tail)
        })
        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
        if let Some(exec) = executor {
            reader = reader.with_executor(exec);
        }

        let cancel_flag: Arc<dyn cetra_format::CancelFlag> = Arc::new(
            crate::format_io::convert::CancelTokenAdapter(ctx.eval.cancel.clone()),
        );
        let mut budget = crate::format_io::convert::ReservationAdapter(res);
        let batches = guard_sync(|| {
            reader.take_rows_with_limits(
                row_ids,
                Some(&file_proj),
                read_threads,
                Some(&cancel_flag),
                Some(&mut budget),
            )
        })
        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
        drop(reader);

        let mut out_batches: Vec<Batch> = Vec::new();
        let mut dict_cache = crate::format_io::convert::FormatDictCache::default();
        if has_missing_col {
            let fill_layout = ScanBatchFill {
                schema: Arc::clone(out_schema),
                slots,
            };
            for fmt_batch in batches {
                if fmt_batch.is_empty() {
                    continue;
                }
                let batch = crate::format_io::convert::from_format_batch_with_schema(
                    fmt_batch,
                    Arc::clone(&file_batch_schema),
                    Some(&mut dict_cache),
                )
                .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                let filled = fill_missing_columns(&batch, &fill_layout)?;
                out_batches.push(filled);
            }
        } else {
            for fmt_batch in batches {
                if !fmt_batch.is_empty() {
                    let batch = crate::format_io::convert::from_format_batch_with_schema(
                        fmt_batch,
                        Arc::clone(&file_batch_schema),
                        Some(&mut dict_cache),
                    )
                    .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                    out_batches.push(batch);
                }
            }
        }

        Ok(out_batches)
    }

    fn open_partitions_inner(
        &self,
        spec: &ScanSpec,
        ctx: &ExecContext,
        projected_schema: Arc<Schema>,
        emit_row_coords: bool,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        if spec.limit == Some(0) {
            return Ok(Vec::new());
        }
        let kept_files = self.prune_files_indexed(spec)?;
        self.open_partitions_for_kept_files(
            spec,
            kept_files,
            ctx,
            projected_schema,
            emit_row_coords,
        )
    }

    fn open_partitions_for_kept_files(
        &self,
        spec: &ScanSpec,
        kept_files: Vec<(u32, Arc<FileMeta>)>,
        ctx: &ExecContext,
        projected_schema: Arc<Schema>,
        emit_row_coords: bool,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        if spec.limit == Some(0) || kept_files.is_empty() {
            return Ok(Vec::new());
        }
        for (file_ord, file) in &kept_files {
            if (*file_ord as usize) >= self.files.len()
                || self.files[*file_ord as usize].id != file.id
            {
                return Err(QueryError::internal(
                    "kept_files entry does not match source file_ordinal",
                ));
            }
        }
        let kept_metas: Vec<Arc<FileMeta>> =
            kept_files.iter().map(|(_, f)| Arc::clone(f)).collect();
        self.suspects.record(&kept_metas);

        let plan = Arc::new(CompiledScanSpec::compile(
            self.table,
            &self.schema,
            projected_schema,
            spec,
            emit_row_coords,
        )?);

        let mut surviving_files: Vec<PrunedFile> = Vec::with_capacity(kept_files.len());
        for (file_ordinal, file) in kept_files {
            if ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            // Never touch metadata_cache for files qualifying for Zero-I/O COUNT(*).
            if can_zero_io_count(
                &file,
                None,
                &self.deletions,
                self.table,
                &self.schema,
                &plan,
            ) {
                surviving_files.push(PrunedFile {
                    file_ordinal,
                    file,
                    cached: None,
                });
                continue;
            }
            if let Some(meta) = self.metadata_cache.get_cetra(file.id) {
                // Validate file schema BEFORE RG pre-pruning so corrupt files fail loudly
                // and report suspects instead of silently pruning to 0 RGs.
                validate_file_schema(
                    &self.schema,
                    &meta.schema_meta.schema,
                    &self.suspects,
                    file.id,
                )?;
                if meta.rg_dir.is_empty() {
                    continue;
                }
                let rgs = pre_prune_rgs_in_memory(&meta, self.table, &self.schema, &plan)
                    .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                if rgs.is_empty() {
                    continue;
                }
                surviving_files.push(PrunedFile {
                    file_ordinal,
                    file,
                    cached: Some((meta, rgs)),
                });
            } else {
                surviving_files.push(PrunedFile {
                    file_ordinal,
                    file,
                    cached: None,
                });
            }
        }
        if surviving_files.is_empty() {
            return Ok(Vec::new());
        }

        let target = ctx.target_partitions.max(1);
        let allow_rg_split = surviving_files.len() < target
            && !(spec.limit.is_some() && plan.eligible_sort_desc)
            && !self.chunk_to_batch_size;

        let groups: Vec<Vec<FileWork>> = if allow_rg_split {
            self.build_rg_partitioned_groups(surviving_files, &plan, ctx, target)?
        } else {
            distribute_file_work(
                surviving_files
                    .into_iter()
                    .map(|pf| FileWork {
                        file_ordinal: pf.file_ordinal,
                        file: pf.file,
                        rg_indices: None,
                    })
                    .collect(),
                target,
            )
        };

        if groups.is_empty() {
            return Ok(Vec::new());
        }

        // M3.5.3 / Opt 5: When fewer streams than `target` are produced (e.g. 1-RG heavy decode,
        // 1-RG `.ctpk` search, or wave-1 opening 1-2 files), give each stream `target / groups.len()`
        // threads via `WorkerPoolExecutor` (`run_helping`).
        let (read_threads, executor) = if !self.chunk_to_batch_size && groups.len() < target {
            let per_group = (target / groups.len()).clamp(1, MAX_QUERY_READ_THREADS);
            make_query_executor(ctx, per_group)
        } else {
            (1, None)
        };

        let streams = groups
            .into_iter()
            .map(|files| {
                Box::new(StatamPartitionStream {
                    io: self.io.clone(),
                    table: self.table,
                    schema: Arc::clone(&self.schema),
                    files: files.into(),
                    deletions: Arc::clone(&self.deletions),
                    metadata_cache: Arc::clone(&self.metadata_cache),
                    suspects: self.suspects.clone(),
                    runtime: self.runtime.clone(),
                    plan: Arc::clone(&plan),
                    remaining: plan.stream_limit,
                    eval: ctx.eval.clone(),
                    batch_size: ctx.batch_size.max(1),
                    chunk_to_batch_size: self.chunk_to_batch_size,
                    read_threads,
                    executor: executor.clone(),
                    active_file: None,
                }) as Box<dyn PartitionStream>
            })
            .collect();
        Ok(streams)
    }

    /// Splits multi-RG files across `target` partitions using strictly in-memory metadata
    /// (cached `CetraFileMeta`, or eagerly opening Hot Tails only when `total_bytes >= 16 MiB`
    /// and the file does not qualify for Zero-I/O `COUNT(*)`).
    fn build_rg_partitioned_groups(
        &self,
        surviving_files: Vec<PrunedFile>,
        plan: &CompiledScanSpec,
        ctx: &ExecContext,
        target: usize,
    ) -> Result<Vec<Vec<FileWork>>, QueryError> {
        let mut buckets: Vec<Vec<FileWork>> = (0..target).map(|_| Vec::new()).collect();
        let mut rr_cursor: usize = 0;

        for PrunedFile {
            file_ordinal,
            file,
            cached,
        } in surviving_files
        {
            if ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            let (meta, surviving_rgs) = if let Some((meta, surviving_rgs)) = cached {
                (meta, surviving_rgs)
            } else {
                // Never open uncached metadata for a file that qualifies for Zero-I/O COUNT(*).
                if can_zero_io_count(&file, None, &self.deletions, self.table, &self.schema, plan) {
                    buckets[rr_cursor % target].push(FileWork {
                        file_ordinal,
                        file,
                        rg_indices: None,
                    });
                    rr_cursor += 1;
                    continue;
                }

                let meta_opt = if let Some(cached_meta) = self.metadata_cache.get_cetra(file.id) {
                    Some(cached_meta)
                } else if file.total_bytes() >= RG_SPLIT_OPEN_THRESHOLD_BYTES {
                    let loaded = run_off_current_thread(&self.io, &self.runtime, || {
                        let rr = open_range_reader(
                            &self.io,
                            &file.path,
                            file.size,
                            self.runtime.clone(),
                            ctx.eval.cancel.clone(),
                        )
                        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                        guard_sync(|| {
                            CetraFileMeta::read_from_with_hint(rr.as_ref(), Some(file.footer_size))
                        })
                        .map_err(|e| map_statam_err(&self.suspects, file.id, e))
                    })?;
                    let meta = Arc::new(loaded);
                    self.metadata_cache.insert_cetra(file.id, Arc::clone(&meta));
                    Some(meta)
                } else {
                    None
                };

                let Some(meta) = meta_opt else {
                    buckets[rr_cursor % target].push(FileWork {
                        file_ordinal,
                        file,
                        rg_indices: None,
                    });
                    rr_cursor += 1;
                    continue;
                };

                // Validate file schema BEFORE RG pre-pruning so corrupt files missing a required
                // non-nullable column or with a DataType mismatch fail loudly and report suspects
                // instead of silently pruning to 0 RGs.
                validate_file_schema(
                    &self.schema,
                    &meta.schema_meta.schema,
                    &self.suspects,
                    file.id,
                )?;

                if meta.rg_dir.is_empty() {
                    continue;
                }

                // Strictly in-memory RG pre-pruning (NEVER fetches Lazy blooms or Lazy dicts).
                let surviving_rgs = pre_prune_rgs_in_memory(&meta, self.table, &self.schema, plan)
                    .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;

                if surviving_rgs.is_empty() {
                    continue;
                }
                (meta, surviving_rgs)
            };

            if meta.rg_dir.len() == 1 {
                buckets[rr_cursor % target].push(FileWork {
                    file_ordinal,
                    file,
                    rg_indices: None,
                });
                rr_cursor += 1;
            } else if surviving_rgs.len() == 1 {
                buckets[rr_cursor % target].push(FileWork {
                    file_ordinal,
                    file,
                    rg_indices: Some(surviving_rgs),
                });
                rr_cursor += 1;
            } else {
                let mut per_bucket: Vec<Vec<usize>> = (0..target).map(|_| Vec::new()).collect();
                for rg_idx in surviving_rgs {
                    per_bucket[rr_cursor % target].push(rg_idx);
                    rr_cursor += 1;
                }
                for (b_idx, rgs) in per_bucket.into_iter().enumerate() {
                    if !rgs.is_empty() {
                        buckets[b_idx].push(FileWork {
                            file_ordinal,
                            file: Arc::clone(&file),
                            rg_indices: Some(rgs),
                        });
                    }
                }
            }
        }

        Ok(buckets.into_iter().filter(|b| !b.is_empty()).collect())
    }
}

/// Runs synchronous `ObjectStore`-backed Statam I/O outside a `CurrentThread` Tokio runtime
/// context (such as `tokio::task::spawn_blocking` on a `CurrentThread` runtime), where calling
/// `Handle::block_on` directly would deadlock/error. On local FS, `MultiThread` runtimes, or
/// non-Tokio threads (`WorkerPool`), runs `f` inline with zero thread-spawn overhead.
fn run_off_current_thread<T, F>(
    io: &StorageIo,
    runtime: &tokio::runtime::Handle,
    f: F,
) -> Result<T, QueryError>
where
    T: Send,
    F: FnOnce() -> Result<T, QueryError> + Send,
{
    if io.local_root().is_some()
        || runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread
        || tokio::runtime::Handle::try_current().is_err()
    {
        return f();
    }
    std::thread::scope(|scope| {
        let handle = scope.spawn(f);
        match handle.join() {
            Ok(res) => res,
            Err(_) => Err(QueryError::internal("off-thread statam worker panicked")),
        }
    })
}

fn build_file_batch_schema(
    table_schema: &Schema,
    file_schema: &cetra_format::FormatSchema,
    full_to_file: &[Option<usize>],
    indices: &[usize],
    projected_schema: &Arc<Schema>,
    has_missing_col: bool,
    all_nullable_match: bool,
) -> Result<Arc<Schema>, QueryError> {
    if !has_missing_col && all_nullable_match {
        return Ok(Arc::clone(projected_schema));
    }
    let fields = indices
        .iter()
        .filter_map(|&full_idx| {
            full_to_file[full_idx].map(|file_idx| {
                let table_field = &table_schema.fields()[full_idx];
                Field::new(
                    table_field.name.clone(),
                    table_field.data_type.clone(),
                    file_schema.fields()[file_idx].nullable,
                )
            })
        })
        .collect();
    Ok(Schema::try_new_arc(fields)?)
}

/// Validates `file_schema` against the target table `schema` (spec 03 §3 schema evolution):
/// missing nullable columns map to `None` (`Const(Null)`); missing non-nullable columns or
/// `DataType` mismatches report `file_id` as corrupt and return [`QueryError::CorruptData`].
fn validate_file_schema(
    schema: &Schema,
    file_schema: &cetra_format::FormatSchema,
    suspects: &Suspects,
    file_id: FileId,
) -> Result<Vec<Option<usize>>, QueryError> {
    let mut full_to_file: Vec<Option<usize>> = Vec::with_capacity(schema.len());
    for field in schema.fields() {
        match file_schema.index_of(&field.name) {
            Some(file_idx) => {
                if !crate::format_io::convert::physical_type_matches_data_type(
                    &file_schema.fields()[file_idx].data_type,
                    &field.data_type,
                ) {
                    suspects.report_corrupt(file_id);
                    return Err(QueryError::CorruptData(
                        "column type mismatch in cetra file".to_owned(),
                    ));
                }
                full_to_file.push(Some(file_idx));
            }
            None => {
                if !field.nullable {
                    suspects.report_corrupt(file_id);
                    return Err(QueryError::CorruptData(
                        "missing non-nullable column in cetra file".to_owned(),
                    ));
                }
                full_to_file.push(None);
            }
        }
    }
    Ok(full_to_file)
}

fn make_query_executor(
    ctx: &ExecContext,
    max_threads: usize,
) -> (usize, Option<Arc<dyn TaskExecutor>>) {
    let threads = max_threads
        .min(ctx.target_partitions)
        .min(ctx.workers.num_workers())
        .clamp(1, MAX_QUERY_READ_THREADS);
    if threads > 1 && ctx.workers.num_workers() > 1 {
        let exec: Arc<dyn TaskExecutor> = Arc::new(WorkerPoolExecutor::new(
            Arc::clone(&ctx.workers),
            ctx.eval.cancel.clone(),
            threads,
        ));
        (threads, Some(exec))
    } else {
        (1, None)
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_statam_err(suspects: &Suspects, file_id: FileId, err: FormatError) -> QueryError {
    if err.is_corrupt() {
        suspects.report_corrupt(file_id);
        return QueryError::CorruptData("corrupt cetra file".to_owned());
    }
    if err.is_store_error() {
        return QueryError::StorageIo("storage read error".to_owned());
    }
    match err {
        FormatError::Cancelled => QueryError::Cancelled,
        FormatError::MemoryExceeded => QueryError::TooLarge,
        FormatError::InvalidBatch { reason } => {
            QueryError::Column(ColumnError::InvalidBatch { reason })
        }
        FormatError::Overflow { reason } => QueryError::Column(ColumnError::Overflow { reason }),
        _ => QueryError::internal("cetra read failed"),
    }
}

/// Cached Statam file metadata paired with an optional already-opened `RangeReader` and
/// cold-open tail suffix `(tail_start, tail)` on cache miss.
pub(super) type LoadedStatamMeta = (
    Arc<CetraFileMeta>,
    Option<Arc<dyn RangeReader>>,
    Option<(u64, Bytes)>,
);

/// Loads Statam footer metadata from `metadata_cache`, opening a `RangeReader` only on a cache
/// miss and returning it so callers can reuse the reader without a second open.
pub(super) fn load_cached_statam_meta(
    io: &StorageIo,
    file: &FileMeta,
    metadata_cache: &MetadataCache,
    suspects: &Suspects,
    runtime: &tokio::runtime::Handle,
    cancel: &CancelToken,
) -> Result<LoadedStatamMeta, QueryError> {
    if let Some(cached) = metadata_cache.get_cetra(file.id) {
        return Ok((cached, None, None));
    }
    let rr = open_range_reader(io, &file.path, file.size, runtime.clone(), cancel.clone())
        .map_err(|e| map_statam_err(suspects, file.id, e))?;
    let (loaded, tail_start, tail) = guard_sync(|| {
        CetraFileMeta::read_from_with_hint_and_tail(rr.as_ref(), Some(file.footer_size))
    })
    .map_err(|e| map_statam_err(suspects, file.id, e))?;
    let meta = Arc::new(loaded);
    metadata_cache.insert_cetra(file.id, Arc::clone(&meta));
    Ok((meta, Some(rr), Some((tail_start, tail))))
}

impl ScanSource for CetraSource {
    fn schema(&self) -> Arc<Schema> {
        Arc::clone(&self.schema)
    }

    fn projected_schema(&self, spec: &ScanSpec) -> Result<Arc<Schema>, QueryError> {
        match &spec.projection {
            Some(indices) => Ok(Arc::new(self.schema.project(indices)?)),
            None => Ok(Arc::clone(&self.schema)),
        }
    }

    fn open_partitions(
        &self,
        spec: &ScanSpec,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let projected_schema = self.projected_schema(spec)?;
        self.open_partitions_inner(spec, ctx, projected_schema, false)
    }

    fn explain_summary(&self, spec: &ScanSpec) -> String {
        format!(
            "CetraSource(table={}, files={}, filters={}, deletions={})",
            self.table.as_str(),
            self.files.len(),
            spec.filters.len(),
            self.deletions.len()
        )
    }
}

fn id_lookup_is_empty(hint: &IdLookupHint) -> bool {
    match hint {
        IdLookupHint::Fixed16 { values, .. } => values.is_empty(),
        IdLookupHint::Fixed8 { values, .. } => values.is_empty(),
        IdLookupHint::Utf8 { values, .. } => values.is_empty(),
    }
}

fn file_day_bounds(
    table: FileTable,
    min_ns: Option<i64>,
    max_ns: Option<i64>,
) -> (NaiveDate, NaiveDate) {
    let start = min_ns.and_then(day_of_ns).unwrap_or(NaiveDate::MIN);
    let end = max_ns.and_then(day_of_ns).unwrap_or(NaiveDate::MAX);
    if start > end {
        return (NaiveDate::MIN, NaiveDate::MAX);
    }
    match table {
        FileTable::Spans | FileTable::Traces => (
            start.pred_opt().unwrap_or(NaiveDate::MIN),
            end.succ_opt().unwrap_or(NaiveDate::MAX),
        ),
        FileTable::Scores => (start, end),
    }
}

fn file_overlaps(file: &FileMeta, min_ns: Option<i64>, max_ns: Option<i64>) -> bool {
    if let Some(min) = min_ns
        && file.max_time < min
    {
        return false;
    }
    if let Some(max) = max_ns
        && file.min_time > max
    {
        return false;
    }
    true
}

fn distribute_file_work(mut files: Vec<FileWork>, target: usize) -> Vec<Vec<FileWork>> {
    let slots = target.max(1).min(files.len().max(1));
    files.sort_by(|left, right| {
        right
            .file
            .total_bytes()
            .cmp(&left.file.total_bytes())
            .then_with(|| left.file.path.cmp(&right.file.path))
    });
    let mut groups: Vec<(u64, Vec<FileWork>)> = (0..slots).map(|_| (0, Vec::new())).collect();
    for work in files {
        let mut best = 0;
        for (idx, (sz, _)) in groups.iter().enumerate().skip(1) {
            if *sz < groups[best].0 {
                best = idx;
            }
        }
        groups[best].0 = groups[best].0.saturating_add(work.file.total_bytes());
        groups[best].1.push(work);
    }
    groups
        .into_iter()
        .filter(|(_, g)| !g.is_empty())
        .map(|(_, g)| g)
        .collect()
}

/// Precompiled table-level scan plan shared by all partitions of a scan.
struct CompiledScanSpec {
    projection: Option<Vec<usize>>,
    projected_schema: Arc<Schema>,
    output_cols: BTreeSet<usize>,
    /// Original filters (used if compaction `TakeRows` fallback runs without Statam pushdown).
    raw_filters: Vec<Expr>,
    /// Top-level `AND`-flattened conjuncts for per-file `exact_pushed` vs `residual` classification.
    flat_filters: Vec<Expr>,
    /// Output-only map projections (projected `MapUtf8` columns; absent means `Full`).
    output_map_projections: BTreeMap<String, MapProjection>,
    time_range: TimeRange,
    id_lookups: Vec<IdLookup>,
    /// Pushdown-safe CNF substring clauses from `spec.substrings` (every disjunct targets `Utf8`
    /// and every `case_insensitive` needle has a sound prefilter substring).
    substrings: Vec<Vec<SubstringQuery>>,
    /// True when `spec.substrings` had any clause skipped (e.g. non-Utf8 or no sound prefilter
    /// substring of `>= 2` bytes).
    has_unpushed_substrings: bool,
    /// True only when the query's sort hint matches the single-key descending
    /// time-column fast path on `Traces` / `Scores` (Plan B4).
    eligible_sort_desc: bool,
    has_sort_hints: bool,
    limit: Option<usize>,
    /// Stream-level row cap enforced only when `sort_hints` is empty (unordered limit).
    stream_limit: Option<usize>,
    /// True when opened via [`CetraSource::open_with_row_coords`].
    emit_row_coords: bool,
}

/// Returns `true` iff every Unicode Simple Case Folding peer of `c` (under `regex (?i)`)
/// maps to the exact same output under `cetra_format`'s context-free Unicode lowercasing
/// (`char::to_lowercase()` with Greek Final Sigma `U+03C2` -> `U+03C3` and Church Slavonic
/// `U+1C80..=U+1C88` -> lowercase Cyrillic peers).
///
/// The excluded 41 codepoints are the exhaustive set across `regex-syntax 0.8.12`
/// `CASE_FOLDING_SIMPLE` (Unicode 16.0.0) and `rustc 1.99.1` (Unicode 17.0.0) where `regex (?i)`
/// matches a peer that `cetra_format`'s `UnicodeIlike` does not fold identically (e.g. `s`/`S`/`ſ`,
/// `µ`/`Μ`/`μ`, Greek alternates `ϐ`/`ϑ`/`ϕ`/`ϖ`/`ϰ`/`ϱ`/`ϵ`, `Ṡ`/`ṡ`/`ẛ`, `ﬅ`/`ﬆ`).
#[inline]
fn is_unicode_ilike_pushdown_safe_char(c: char) -> bool {
    !matches!(
        c,
        'S' | 's'
            | '\u{00B5}'
            | '\u{017F}'
            | '\u{0345}'
            | '\u{0390}'
            | '\u{0392}'
            | '\u{0395}'
            | '\u{0398}'
            | '\u{0399}'
            | '\u{039A}'
            | '\u{039C}'
            | '\u{03A0}'
            | '\u{03A1}'
            | '\u{03A6}'
            | '\u{03B0}'
            | '\u{03B2}'
            | '\u{03B5}'
            | '\u{03B8}'
            | '\u{03B9}'
            | '\u{03BA}'
            | '\u{03BC}'
            | '\u{03C0}'
            | '\u{03C1}'
            | '\u{03C6}'
            | '\u{03D0}'
            | '\u{03D1}'
            | '\u{03D5}'
            | '\u{03D6}'
            | '\u{03F0}'
            | '\u{03F1}'
            | '\u{03F4}'
            | '\u{03F5}'
            | '\u{1E60}'
            | '\u{1E61}'
            | '\u{1E9B}'
            | '\u{1FBE}'
            | '\u{1FD3}'
            | '\u{1FE3}'
            | '\u{FB05}'
            | '\u{FB06}'
    )
}

/// Returns `true` iff `c` has identical bidirectional equivalence under both `regex (?i)`
/// (`CASE_FOLDING_SIMPLE`) and `cetra_format`'s `UnicodeIlike` lowercasing:
/// - Excludes `U+0130` `'İ'` and `U+0307` `'\u{0307}'` so `'İ'.to_lowercase()` -> `"i\u{0307}"`
///   never causes false positives.
/// - Excludes the 56 Unicode 17.0 codepoints whose `char::to_lowercase()` / `to_uppercase()` pairs
///   are present in `rustc 1.99.1` (Unicode 17.0) but absent from `regex-syntax 0.8.12`
///   `CASE_FOLDING_SIMPLE` (Unicode 16.0): `U+A7CE..=U+A7CF`, `U+A7D2..=U+A7D5`,
///   `U+16EA0..=U+16EB8`, `U+16EBB..=U+16ED3`.
#[inline]
fn is_unicode_ilike_exact_parity_char(c: char) -> bool {
    is_unicode_ilike_pushdown_safe_char(c)
        && !matches!(
            c,
            '\u{0130}'
                | '\u{0307}'
                | '\u{A7CE}'
                | '\u{A7CF}'
                | '\u{A7D2}'..='\u{A7D5}'
                | '\u{16EA0}'..='\u{16EB8}'
                | '\u{16EBB}'..='\u{16ED3}'
        )
}

/// Returns `true` iff `cetra_format` substring `ILIKE` evaluation of `%needle%` has 100%
/// bidirectional parity with `cetra_query`'s `regex (?i)` evaluator (zero false negatives AND zero
/// false positives), allowing `CetraSource` to drop the `residual_full` re-check.
fn is_unicode_ilike_exact_parity_needle(needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if needle.is_ascii() {
        return true;
    }
    // Trailing `'i'`/`'I'` in a non-ASCII needle would match a haystack containing `'İ'` (`U+0130`)
    // under `UnicodeIlike` (`"İ".to_lowercase() == "i\u{0307}"`), whereas `regex (?i)` does not.
    !needle.ends_with(['i', 'I']) && needle.chars().all(is_unicode_ilike_exact_parity_char)
}

/// Extracts the best sound prefilter needle for a `case_insensitive` `SubstringHint` so
/// `cetra_format` can prune frames/rows with zero false negatives against `cetra_query`'s
/// `regex (?i)` residual evaluation:
/// - Pure ASCII needles are returned verbatim (`cetra_format`'s `AsciiIlike` folds both `K` and `ſ`).
/// - Non-ASCII needles where every char satisfies [`is_unicode_ilike_pushdown_safe_char`] are
///   returned verbatim (e.g. `"programación"`, `"人工智能"`, `"不存在的测试查询词九七"`, `"über"`).
/// - Non-ASCII needles containing an excluded char (e.g. `'s'` in `"français"`) return their
///   longest contiguous safe substring (preferring a substring of `>= 3` bytes, or any non-empty
///   safe substring of `>= 2` bytes; e.g. `"françai"` for `"français"`). Returns `None` if no safe
///   substring of `>= 2` bytes exists.
fn sound_ilike_prefilter_needle(needle: &str) -> Option<&str> {
    if needle.is_empty() {
        return None;
    }
    if needle.is_ascii() || needle.chars().all(is_unicode_ilike_pushdown_safe_char) {
        return Some(needle);
    }
    let has_ascii_trigram = |s: &str| s.as_bytes().split(|&b| b >= 0x80).any(|r| r.len() >= 3);
    let mut best: Option<&str> = None;
    for cand in needle.split(|c| !is_unicode_ilike_pushdown_safe_char(c)) {
        if cand.len() < 2 {
            continue;
        }
        best = match best {
            None => Some(cand),
            Some(prev) => {
                if cand.len() > prev.len()
                    || (cand.len() == prev.len()
                        && !has_ascii_trigram(prev)
                        && has_ascii_trigram(cand))
                {
                    Some(cand)
                } else {
                    Some(prev)
                }
            }
        };
    }
    best
}

impl CompiledScanSpec {
    fn compile(
        table: FileTable,
        schema: &Arc<Schema>,
        projected_schema: Arc<Schema>,
        spec: &ScanSpec,
        emit_row_coords: bool,
    ) -> Result<Self, QueryError> {
        let mut output_cols = BTreeSet::new();
        match &spec.projection {
            Some(indices) => {
                for &idx in indices {
                    if idx >= schema.len() {
                        return Err(ColumnError::InvalidBatch {
                            reason: "projection index out of bounds",
                        }
                        .into());
                    }
                    output_cols.insert(idx);
                }
            }
            None => {
                for idx in 0..schema.len() {
                    output_cols.insert(idx);
                }
            }
        }

        let mut flat_filters = Vec::with_capacity(spec.filters.len());
        for filter in &spec.filters {
            flatten_top_and(filter, &mut flat_filters);
        }

        // Output-only map projections: any projected `MapUtf8` column absent from
        // `spec.map_projections` defaults to `Full`. Per-file residual + tombstone
        // map projections are merged later in `open_next_file`.
        let mut output_map_projections: BTreeMap<String, MapProjection> = BTreeMap::new();
        for &cidx in &output_cols {
            let field = &schema.fields()[cidx];
            if field.data_type == DataType::MapUtf8 {
                let proj = spec
                    .map_projections
                    .get(&field.name)
                    .cloned()
                    .unwrap_or(MapProjection::Full);
                output_map_projections.insert(field.name.clone(), proj);
            }
        }

        // Time range hint.
        let time_range = TimeRange::new(
            time_column(table),
            spec.time_range.min_ns,
            spec.time_range.max_ns,
        );

        // ID lookups (schema-validated; ExternalPayload columns filtered per-file).
        let mut id_lookups = Vec::with_capacity(spec.id_lookups.len());
        for hint in &spec.id_lookups {
            let (column, values): (&str, Vec<Vec<u8>>) = match hint {
                IdLookupHint::Fixed16 { column, values } => {
                    (column, values.iter().map(|v| v.to_vec()).collect())
                }
                IdLookupHint::Fixed8 { column, values } => {
                    (column, values.iter().map(|v| v.to_vec()).collect())
                }
                IdLookupHint::Utf8 { column, values } => (
                    column,
                    values.iter().map(|s| s.as_bytes().to_vec()).collect(),
                ),
            };
            if let Some(cidx) = schema.index_of(column)
                && is_supported_id_lookup_type(&schema.fields()[cidx].data_type)
            {
                id_lookups.push(IdLookup::in_list(column.to_owned(), values));
            }
        }

        // Forward ALL CNF `spec.substrings` clauses whose disjuncts all target `DataType::Utf8`
        // columns and yield a sound Statam prefilter needle (for `case_insensitive`, non-ASCII
        // `ILIKE` pushes the full needle or its longest safe substring via
        // `sound_ilike_prefilter_needle`; `extract_exact_substring_clause` drops residual for
        // exact-parity needles via `is_unicode_ilike_exact_parity_needle` and keeps anomaly
        // needles in `residual` so `regex (?i)` verifies exact semantics with zero false negatives).
        let mut substrings = Vec::new();
        let mut has_unpushed_substrings = false;
        for clause in &spec.substrings {
            if clause.is_empty() {
                substrings.push(Vec::new());
                continue;
            }
            let mut translated = Vec::with_capacity(clause.len());
            let mut clause_ok = true;
            for hint in clause {
                let valid_col = schema
                    .index_of(&hint.column)
                    .is_some_and(|cidx| schema.fields()[cidx].data_type == DataType::Utf8);
                if !valid_col || hint.needle.is_empty() {
                    clause_ok = false;
                    break;
                }
                let pushed_needle: Option<&str> = if hint.case_insensitive {
                    sound_ilike_prefilter_needle(&hint.needle)
                } else {
                    Some(hint.needle.as_str())
                };
                let Some(pushed) = pushed_needle else {
                    clause_ok = false;
                    break;
                };
                translated.push(SubstringQuery {
                    column: hint.column.clone(),
                    needle: pushed.as_bytes().to_vec(),
                    case_insensitive: hint.case_insensitive,
                });
            }
            if clause_ok {
                substrings.push(translated);
            } else {
                has_unpushed_substrings = true;
            }
        }

        // B4: `sort_desc_hint` eligibility (exact single-key descending time column on Traces/Scores).
        let eligible_sort_desc = matches!(table, FileTable::Traces | FileTable::Scores)
            && spec.sort_hints.len() == 1
            && spec.sort_hints[0].descending
            && spec.sort_hints[0].column == time_column(table);
        let has_sort_hints = !spec.sort_hints.is_empty();
        // Enforce a stream-level cap only when there are no sort hints (unordered LIMIT)
        // so ordered scans with residual filters/tombstones never drop qualifying top rows.
        let stream_limit = if !has_sort_hints { spec.limit } else { None };

        Ok(Self {
            projection: spec.projection.clone(),
            projected_schema,
            output_cols,
            raw_filters: spec.filters.clone(),
            flat_filters,
            output_map_projections,
            time_range,
            id_lookups,
            substrings,
            has_unpushed_substrings,
            eligible_sort_desc,
            has_sort_hints,
            limit: spec.limit,
            stream_limit,
            emit_row_coords,
        })
    }
}

fn flatten_top_and(expr: &Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => {
            flatten_top_and(left, out);
            flatten_top_and(right, out);
        }
        other => out.push(other.clone()),
    }
}

fn flatten_or<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
            ..
        } => {
            flatten_or(left, out);
            flatten_or(right, out);
        }
        other => out.push(other),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LikeToken {
    Literal(String),
    AnySeq,
    AnyChar,
}

/// Escape-aware `LIKE` pattern tokenizer matching `crates/query/src/fn_string.rs:285-318`.
fn tokenize_like_pattern(pattern: &str, escape: Option<char>) -> Vec<LikeToken> {
    let mut tokens: Vec<LikeToken> = Vec::new();
    let mut chars = pattern.chars();
    let mut lit_buf = String::new();

    let flush_lit = |buf: &mut String, out: &mut Vec<LikeToken>| {
        if !buf.is_empty() {
            out.push(LikeToken::Literal(std::mem::take(buf)));
        }
    };

    while let Some(ch) = chars.next() {
        if escape == Some(ch) {
            if let Some(escaped) = chars.next() {
                lit_buf.push(escaped);
            } else {
                lit_buf.push(ch);
            }
        } else if ch == '%' {
            flush_lit(&mut lit_buf, &mut tokens);
            if !matches!(tokens.last(), Some(LikeToken::AnySeq)) {
                tokens.push(LikeToken::AnySeq);
            }
        } else if ch == '_' {
            flush_lit(&mut lit_buf, &mut tokens);
            tokens.push(LikeToken::AnyChar);
        } else {
            lit_buf.push(ch);
        }
    }
    flush_lit(&mut lit_buf, &mut tokens);
    tokens
}

fn is_supported_id_lookup_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::FixedBytes16 | DataType::FixedBytes8 | DataType::Utf8 | DataType::Binary
    )
}

fn scalar_to_zone_value(sv: &ScalarValue, col_dt: &DataType) -> Option<ZoneValue> {
    match (sv, col_dt) {
        (ScalarValue::Bool(b), DataType::Bool) => Some(ZoneValue::Bool(*b)),
        (ScalarValue::I64(v), DataType::I64) => Some(ZoneValue::I64(*v)),
        (ScalarValue::F64(f), DataType::F64) if !f.is_nan() => Some(ZoneValue::F64(*f)),
        (
            ScalarValue::Decimal128 {
                value,
                precision,
                scale,
            },
            DataType::Decimal128 {
                precision: cp,
                scale: cs,
            },
        ) if precision == cp && scale == cs => Some(ZoneValue::Decimal128(*value)),
        (ScalarValue::TimestampNs { value, .. }, DataType::TimestampNs { .. }) => {
            Some(ZoneValue::TimestampNs(*value))
        }
        (ScalarValue::Date(d), DataType::Date) => Some(ZoneValue::Date(*d)),
        (ScalarValue::Utf8(s), DataType::Utf8) => Some(ZoneValue::Bytes(s.as_bytes().to_vec())),
        (ScalarValue::Binary(b), DataType::Binary) => Some(ZoneValue::Bytes(b.clone())),
        (ScalarValue::FixedBytes8(b), DataType::FixedBytes8) => Some(ZoneValue::Bytes(b.to_vec())),
        (ScalarValue::FixedBytes16(b), DataType::FixedBytes16) => {
            Some(ZoneValue::Bytes(b.to_vec()))
        }
        _ => None,
    }
}

fn flip_cmp(op: BinaryOp) -> Option<BinaryOp> {
    match op {
        BinaryOp::Eq => Some(BinaryOp::Eq),
        BinaryOp::NotEq => Some(BinaryOp::NotEq),
        BinaryOp::Lt => Some(BinaryOp::Gt),
        BinaryOp::LtEq => Some(BinaryOp::GtEq),
        BinaryOp::Gt => Some(BinaryOp::Lt),
        BinaryOp::GtEq => Some(BinaryOp::LtEq),
        BinaryOp::IsDistinctFrom => Some(BinaryOp::IsDistinctFrom),
        BinaryOp::IsNotDistinctFrom => Some(BinaryOp::IsNotDistinctFrom),
        _ => None,
    }
}

fn cmp_to_zone_pred(op: BinaryOp, val: ZoneValue) -> Option<ZonePred> {
    match op {
        BinaryOp::Eq => Some(ZonePred::Eq(val)),
        BinaryOp::NotEq => Some(ZonePred::Ne(val)),
        BinaryOp::Lt => Some(ZonePred::Lt(val)),
        BinaryOp::LtEq => Some(ZonePred::Le(val)),
        BinaryOp::Gt => Some(ZonePred::Gt(val)),
        BinaryOp::GtEq => Some(ZonePred::Ge(val)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum PredTarget<'a> {
    Col { name: &'a str, dt: &'a DataType },
    MapKey { name: &'a str, key: &'a str },
}

impl<'a> PredTarget<'a> {
    fn col_name(&self) -> &'a str {
        match self {
            Self::Col { name, .. } | Self::MapKey { name, .. } => name,
        }
    }

    fn is_utf8_or_map_key(&self) -> bool {
        match self {
            Self::Col { dt, .. } => **dt == DataType::Utf8,
            Self::MapKey { .. } => true,
        }
    }
}

fn extract_target<'a>(expr: &'a Expr, schema: &'a Schema) -> Option<PredTarget<'a>> {
    match expr {
        Expr::Column { index, .. } => {
            let field = schema.fields().get(*index)?;
            Some(PredTarget::Col {
                name: field.name.as_str(),
                dt: &field.data_type,
            })
        }
        Expr::MapIndex { map, key } => {
            let Expr::Column { index, .. } = map.as_ref() else {
                return None;
            };
            let Expr::Literal(ScalarValue::Utf8(k)) = key.as_ref() else {
                return None;
            };
            let field = schema.fields().get(*index)?;
            if field.data_type != DataType::MapUtf8 {
                return None;
            }
            Some(PredTarget::MapKey {
                name: field.name.as_str(),
                key: k.as_str(),
            })
        }
        _ => None,
    }
}

fn make_target_pred(target: PredTarget<'_>, pred: ZonePred) -> Predicate {
    match target {
        PredTarget::Col { name, .. } => Predicate::new(name.to_owned(), pred),
        PredTarget::MapKey { name, key } => {
            Predicate::map_key(name.to_owned(), key.to_owned(), pred)
        }
    }
}

fn target_value(target: &PredTarget<'_>, sv: &ScalarValue) -> Option<ZoneValue> {
    match target {
        PredTarget::Col { dt, .. } => scalar_to_zone_value(sv, dt),
        PredTarget::MapKey { .. } => scalar_to_zone_value(sv, &DataType::Utf8),
    }
}

/// Checks if a top-level filter conjunct is a pure OR-of-substrings (`LIKE`/`ILIKE '%needle%'`
/// or `contains(col, needle)`) with exact Statam parity (ASCII or exact-parity Unicode `ILIKE`).
fn extract_exact_substring_clause(expr: &Expr, schema: &Schema) -> Option<Vec<SubstringQuery>> {
    let mut disjuncts = Vec::new();
    flatten_or(expr, &mut disjuncts);
    if disjuncts.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(disjuncts.len());
    for d in disjuncts {
        match d {
            Expr::Like {
                expr: col_expr,
                pattern,
                escape,
                case_insensitive,
                negated: false,
            } => {
                let Expr::Column { index, .. } = col_expr.as_ref() else {
                    return None;
                };
                let field = schema.fields().get(*index)?;
                if field.data_type != DataType::Utf8 {
                    return None;
                }
                let Expr::Literal(ScalarValue::Utf8(pat)) = pattern.as_ref() else {
                    return None;
                };
                let tokens = tokenize_like_pattern(pat, *escape);
                let [
                    LikeToken::AnySeq,
                    LikeToken::Literal(needle),
                    LikeToken::AnySeq,
                ] = tokens.as_slice()
                else {
                    return None;
                };
                if needle.is_empty() {
                    return None;
                }
                if *case_insensitive && !is_unicode_ilike_exact_parity_needle(needle) {
                    return None;
                }
                out.push(SubstringQuery {
                    column: field.name.clone(),
                    needle: needle.as_bytes().to_vec(),
                    case_insensitive: *case_insensitive,
                });
            }
            Expr::Call {
                func: ScalarFn::Contains,
                args,
                ..
            } if args.len() == 2 => {
                let Expr::Column { index, .. } = &args[0] else {
                    return None;
                };
                let field = schema.fields().get(*index)?;
                if field.data_type != DataType::Utf8 {
                    return None;
                }
                let Expr::Literal(ScalarValue::Utf8(needle)) = &args[1] else {
                    return None;
                };
                if needle.is_empty() {
                    return None;
                }
                out.push(SubstringQuery {
                    column: field.name.clone(),
                    needle: needle.as_bytes().to_vec(),
                    case_insensitive: false,
                });
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Checks whether a leaf predicate on `target` is accepted and exact for this file's `col_dir`.
fn target_allows_pred_in_file(
    target: &PredTarget<'_>,
    pred: &ZonePred,
    file_schema: &cetra_format::FormatSchema,
    meta: &CetraFileMeta,
) -> bool {
    let Some(cidx) = file_schema.index_of(target.col_name()) else {
        return false;
    };
    let Some(cd) = meta.col_dir.get(cidx) else {
        return false;
    };
    if cd.locality_group == LocalityGroup::ExternalPayload {
        return matches!(pred, ZonePred::IsNull | ZonePred::IsNotNull);
    }
    true
}

/// Translates `expr` into a 100%-exact SQL-3VL [`FilterExpr`] for this opened file.
///
/// Returns `None` for any expression touching a missing schema-evolution column, ANY value
/// predicate touching `LocalityGroup::ExternalPayload`, nullable-list `IN`/`NOT IN`,
/// nullable-bound `BETWEEN`/`NOT BETWEEN`, `NaN` F64 literals, non-ASCII `ILIKE`, casts,
/// arithmetic, cross-column comparisons, regex, or UDFs (keeping them in per-file `residual`).
fn translate_exact_filter_expr(
    expr: &Expr,
    schema: &Schema,
    file_schema: &cetra_format::FormatSchema,
    meta: &CetraFileMeta,
) -> Option<FilterExpr> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => {
            let l = translate_exact_filter_expr(left, schema, file_schema, meta)?;
            let r = translate_exact_filter_expr(right, schema, file_schema, meta)?;
            let mut children = Vec::new();
            match l {
                FilterExpr::And(cs) => children.extend(cs),
                other => children.push(other),
            }
            match r {
                FilterExpr::And(cs) => children.extend(cs),
                other => children.push(other),
            }
            Some(FilterExpr::And(children))
        }
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
            ..
        } => {
            let l = translate_exact_filter_expr(left, schema, file_schema, meta)?;
            let r = translate_exact_filter_expr(right, schema, file_schema, meta)?;
            let mut children = Vec::new();
            match l {
                FilterExpr::Or(cs) => children.extend(cs),
                other => children.push(other),
            }
            match r {
                FilterExpr::Or(cs) => children.extend(cs),
                other => children.push(other),
            }
            Some(FilterExpr::Or(children))
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr: inner,
            ..
        } => {
            let child = translate_exact_filter_expr(inner, schema, file_schema, meta)?;
            Some(FilterExpr::Not(Box::new(child)))
        }
        Expr::Unary {
            op: UnaryOp::IsNull,
            expr: inner,
            ..
        } => {
            let target = extract_target(inner, schema)?;
            if !target_allows_pred_in_file(&target, &ZonePred::IsNull, file_schema, meta) {
                return None;
            }
            Some(FilterExpr::Pred(make_target_pred(target, ZonePred::IsNull)))
        }
        Expr::Unary {
            op: UnaryOp::IsNotNull,
            expr: inner,
            ..
        } => {
            let target = extract_target(inner, schema)?;
            if !target_allows_pred_in_file(&target, &ZonePred::IsNotNull, file_schema, meta) {
                return None;
            }
            Some(FilterExpr::Pred(make_target_pred(
                target,
                ZonePred::IsNotNull,
            )))
        }
        Expr::Binary {
            left, op, right, ..
        } => {
            let (target, cmp_op, sv) = if let (Some(t), Expr::Literal(sv)) =
                (extract_target(left, schema), right.as_ref())
            {
                (t, *op, sv)
            } else if let (Expr::Literal(sv), Some(t)) =
                (left.as_ref(), extract_target(right, schema))
            {
                let flipped = flip_cmp(*op)?;
                (t, flipped, sv)
            } else {
                return None;
            };

            match cmp_op {
                BinaryOp::IsDistinctFrom => {
                    if sv.is_null() {
                        if !target_allows_pred_in_file(
                            &target,
                            &ZonePred::IsNotNull,
                            file_schema,
                            meta,
                        ) {
                            return None;
                        }
                        return Some(FilterExpr::Pred(make_target_pred(
                            target,
                            ZonePred::IsNotNull,
                        )));
                    }
                    let val = target_value(&target, sv)?;
                    let ne_pred = ZonePred::Ne(val);
                    if !target_allows_pred_in_file(&target, &ne_pred, file_schema, meta) {
                        return None;
                    }
                    Some(FilterExpr::Or(vec![
                        FilterExpr::Pred(make_target_pred(target, ZonePred::IsNull)),
                        FilterExpr::Pred(make_target_pred(target, ne_pred)),
                    ]))
                }
                BinaryOp::IsNotDistinctFrom => {
                    if sv.is_null() {
                        if !target_allows_pred_in_file(
                            &target,
                            &ZonePred::IsNull,
                            file_schema,
                            meta,
                        ) {
                            return None;
                        }
                        return Some(FilterExpr::Pred(make_target_pred(target, ZonePred::IsNull)));
                    }
                    let val = target_value(&target, sv)?;
                    let eq_pred = ZonePred::Eq(val);
                    if !target_allows_pred_in_file(&target, &eq_pred, file_schema, meta) {
                        return None;
                    }
                    Some(FilterExpr::And(vec![
                        FilterExpr::Pred(make_target_pred(target, ZonePred::IsNotNull)),
                        FilterExpr::Pred(make_target_pred(target, eq_pred)),
                    ]))
                }
                _ => {
                    if sv.is_null() {
                        return None;
                    }
                    let val = target_value(&target, sv)?;
                    let zpred = cmp_to_zone_pred(cmp_op, val)?;
                    if !target_allows_pred_in_file(&target, &zpred, file_schema, meta) {
                        return None;
                    }
                    Some(FilterExpr::Pred(make_target_pred(target, zpred)))
                }
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => {
            let target = extract_target(inner, schema)?;
            let (Expr::Literal(lo_sv), Expr::Literal(hi_sv)) = (low.as_ref(), high.as_ref()) else {
                return None;
            };
            if lo_sv.is_null() || hi_sv.is_null() {
                return None;
            }
            let lo = target_value(&target, lo_sv)?;
            let hi = target_value(&target, hi_sv)?;
            let zpred = ZonePred::Between(lo, hi);
            if !target_allows_pred_in_file(&target, &zpred, file_schema, meta) {
                return None;
            }
            let base = FilterExpr::Pred(make_target_pred(target, zpred));
            if *negated {
                Some(FilterExpr::Not(Box::new(base)))
            } else {
                Some(base)
            }
        }
        Expr::InList {
            expr: inner,
            list,
            negated,
            ..
        } => {
            let target = extract_target(inner, schema)?;
            let mut vals = Vec::with_capacity(list.len());
            for item in list {
                let Expr::Literal(sv) = item else {
                    return None;
                };
                if sv.is_null() {
                    return None;
                }
                vals.push(target_value(&target, sv)?);
            }
            let zpred = ZonePred::In(vals);
            if !target_allows_pred_in_file(&target, &zpred, file_schema, meta) {
                return None;
            }
            let base = FilterExpr::Pred(make_target_pred(target, zpred));
            if *negated {
                Some(FilterExpr::Not(Box::new(base)))
            } else {
                Some(base)
            }
        }
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            case_insensitive: false,
            negated: false,
        } => {
            let target = extract_target(inner, schema)?;
            if !target.is_utf8_or_map_key() {
                return None;
            }
            let Expr::Literal(ScalarValue::Utf8(pat)) = pattern.as_ref() else {
                return None;
            };
            let tokens = tokenize_like_pattern(pat, *escape);
            let [LikeToken::Literal(prefix), LikeToken::AnySeq] = tokens.as_slice() else {
                return None;
            };
            let zpred = ZonePred::Prefix(prefix.as_bytes().to_vec());
            if !target_allows_pred_in_file(&target, &zpred, file_schema, meta) {
                return None;
            }
            Some(FilterExpr::Pred(make_target_pred(target, zpred)))
        }
        _ => None,
    }
}

/// Checks whether a top-level conjunct is trivially always-true or always-false on a file
/// because it solely tests a missing nullable schema-evolution column (all-NULL in this file).
enum MissingColOutcome {
    AlwaysTrue,
    AlwaysFalse,
    Unknown,
}

fn classify_missing_col_top_conjunct(
    expr: &Expr,
    schema: &Schema,
    file_schema: &cetra_format::FormatSchema,
) -> MissingColOutcome {
    match expr {
        Expr::Unary {
            op: UnaryOp::IsNull,
            expr: inner,
            ..
        } => {
            if let Some(t) = extract_target(inner, schema)
                && file_schema.index_of(t.col_name()).is_none()
            {
                return MissingColOutcome::AlwaysTrue;
            }
            MissingColOutcome::Unknown
        }
        Expr::Unary {
            op: UnaryOp::IsNotNull,
            expr: inner,
            ..
        } => {
            if let Some(t) = extract_target(inner, schema)
                && file_schema.index_of(t.col_name()).is_none()
            {
                return MissingColOutcome::AlwaysFalse;
            }
            MissingColOutcome::Unknown
        }
        Expr::Binary {
            left,
            op:
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq,
            right,
            ..
        } => {
            let missing_target = match (
                extract_target(left, schema),
                right.as_ref(),
                left.as_ref(),
                extract_target(right, schema),
            ) {
                (Some(t), Expr::Literal(_), _, _) | (_, _, Expr::Literal(_), Some(t)) => {
                    file_schema.index_of(t.col_name()).is_none()
                }
                _ => false,
            };
            if missing_target {
                MissingColOutcome::AlwaysFalse
            } else {
                MissingColOutcome::Unknown
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            negated: false,
        } => {
            if matches!(low.as_ref(), Expr::Literal(_))
                && matches!(high.as_ref(), Expr::Literal(_))
                && let Some(t) = extract_target(inner, schema)
                && file_schema.index_of(t.col_name()).is_none()
            {
                return MissingColOutcome::AlwaysFalse;
            }
            MissingColOutcome::Unknown
        }
        Expr::InList {
            expr: inner,
            list,
            negated: false,
            ..
        } => {
            if list.iter().all(|item| matches!(item, Expr::Literal(_)))
                && let Some(t) = extract_target(inner, schema)
                && file_schema.index_of(t.col_name()).is_none()
            {
                return MissingColOutcome::AlwaysFalse;
            }
            MissingColOutcome::Unknown
        }
        Expr::Like {
            expr: inner,
            pattern,
            negated: false,
            ..
        } => {
            if matches!(pattern.as_ref(), Expr::Literal(_))
                && let Some(t) = extract_target(inner, schema)
                && file_schema.index_of(t.col_name()).is_none()
            {
                return MissingColOutcome::AlwaysFalse;
            }
            MissingColOutcome::Unknown
        }
        _ => MissingColOutcome::Unknown,
    }
}

struct ClassifiedFileFilters {
    id_lookups: Vec<IdLookup>,
    predicates: Vec<Predicate>,
    filter_exprs: Vec<FilterExpr>,
    substrings: Vec<Vec<SubstringQuery>>,
    residual_full: Vec<Expr>,
}

/// Classifies all pushdowns and `plan.flat_filters` for one opened file using `meta.col_dir`.
/// Returns `Ok(None)` when the file is provably empty (0 matching rows).
fn classify_file_filters(
    plan: &CompiledScanSpec,
    schema: &Schema,
    meta: &CetraFileMeta,
) -> Option<ClassifiedFileFilters> {
    let file_schema = &meta.schema_meta.schema;

    let mut id_lookups = Vec::with_capacity(plan.id_lookups.len());
    for lk in &plan.id_lookups {
        let cidx = file_schema.index_of(&lk.column)?;
        if meta
            .col_dir
            .get(cidx)
            .is_some_and(|cd| cd.locality_group != LocalityGroup::ExternalPayload)
        {
            id_lookups.push(lk.clone());
        }
    }

    let mut substrings: Vec<Vec<SubstringQuery>> = Vec::with_capacity(plan.substrings.len());
    for clause in &plan.substrings {
        if clause.is_empty() {
            return None;
        }
        let filtered: Vec<SubstringQuery> = clause
            .iter()
            .filter(|q| file_schema.index_of(&q.column).is_some())
            .cloned()
            .collect();
        if filtered.is_empty() {
            return None;
        }
        if !substrings.contains(&filtered) {
            substrings.push(filtered);
        }
    }

    let mut predicates = Vec::new();
    let mut filter_exprs = Vec::new();
    let mut residual_full = Vec::new();

    for conjunct in &plan.flat_filters {
        if let Some(clause) = extract_exact_substring_clause(conjunct, schema) {
            let filtered: Vec<SubstringQuery> = clause
                .into_iter()
                .filter(|q| file_schema.index_of(&q.column).is_some())
                .collect();
            if filtered.is_empty() {
                return None;
            }
            if !substrings.contains(&filtered) {
                substrings.push(filtered);
            }
            continue;
        }

        if let Some(fe) = translate_exact_filter_expr(conjunct, schema, file_schema, meta) {
            match fe {
                FilterExpr::Pred(p) => predicates.push(p),
                other => filter_exprs.push(other),
            }
            continue;
        }

        match classify_missing_col_top_conjunct(conjunct, schema, file_schema) {
            MissingColOutcome::AlwaysTrue => continue,
            MissingColOutcome::AlwaysFalse => return None,
            MissingColOutcome::Unknown => residual_full.push(conjunct.clone()),
        }
    }

    Some(ClassifiedFileFilters {
        id_lookups,
        predicates,
        filter_exprs,
        substrings,
        residual_full,
    })
}

/// Returns the `BlockEntry` slice belonging to Row Group `rg_idx` for physical column `pidx`.
fn rg_blocks_in_meta(meta: &CetraFileMeta, pidx: usize, rg_idx: usize) -> &[BlockEntry] {
    let cd = &meta.col_dir[pidx];
    let rg = &meta.rg_dir[rg_idx];
    let col_blocks =
        &meta.block_dir[cd.first_block_idx as usize..(cd.first_block_idx + cd.num_blocks) as usize];
    let rg_start = rg.first_row;
    let rg_end = rg.first_row + rg.row_count;
    let lo = col_blocks.partition_point(|b| b.first_row < rg_start);
    let hi = col_blocks.partition_point(|b| b.first_row < rg_end);
    &col_blocks[lo..hi]
}

fn id_lookup_zone_pred_in_meta(
    dt: &cetra_format::PhysicalType,
    values: &[Vec<u8>],
) -> Option<ZonePred> {
    let to_zval = |b: &[u8]| -> Option<ZoneValue> {
        match dt {
            cetra_format::PhysicalType::Utf8
            | cetra_format::PhysicalType::Binary
            | cetra_format::PhysicalType::FixedSizeBinary(_) => Some(ZoneValue::Bytes(b.to_vec())),
            _ => None,
        }
    };
    if values.len() == 1 {
        to_zval(&values[0]).map(ZonePred::Eq)
    } else {
        let mut zvals = Vec::with_capacity(values.len());
        for v in values {
            zvals.push(to_zval(v)?);
        }
        Some(ZonePred::In(zvals))
    }
}

fn invert_zone_pred_for_3vl(pred: &ZonePred) -> Option<ZonePred> {
    match pred {
        ZonePred::Eq(v) => Some(ZonePred::Ne(v.clone())),
        ZonePred::Ne(v) => Some(ZonePred::Eq(v.clone())),
        ZonePred::Lt(v) => Some(ZonePred::Ge(v.clone())),
        ZonePred::Le(v) => Some(ZonePred::Gt(v.clone())),
        ZonePred::Gt(v) => Some(ZonePred::Le(v.clone())),
        ZonePred::Ge(v) => Some(ZonePred::Lt(v.clone())),
        ZonePred::IsNull => Some(ZonePred::IsNotNull),
        ZonePred::IsNotNull => Some(ZonePred::IsNull),
        ZonePred::Between(_, _) | ZonePred::In(_) | ZonePred::Prefix(_) => None,
    }
}

fn filter_expr_may_be_true_in_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    expr: &FilterExpr,
    dicts: &HashMap<usize, FileDict>,
) -> bool {
    let schema = &meta.schema_meta.schema;
    match expr {
        FilterExpr::Pred(pred) => {
            if pred.map_key.is_some() {
                return true;
            }
            let Some(cidx) = schema.index_of(&pred.column) else {
                return true;
            };
            let blk = &rg_blocks_in_meta(meta, cidx, rg_idx)[mb_idx];
            let dt = &schema.fields()[cidx].data_type;
            zone_map_may_match(
                blk,
                dt,
                meta.col_dir[cidx].col_flags,
                &pred.pred,
                dicts.get(&cidx),
            )
        }
        FilterExpr::And(cs) => cs
            .iter()
            .all(|c| filter_expr_may_be_true_in_meta(meta, rg_idx, mb_idx, c, dicts)),
        FilterExpr::Or(cs) => cs
            .iter()
            .any(|c| filter_expr_may_be_true_in_meta(meta, rg_idx, mb_idx, c, dicts)),
        FilterExpr::Not(inner) => {
            filter_expr_may_be_false_in_meta(meta, rg_idx, mb_idx, inner, dicts)
        }
    }
}

fn filter_expr_may_be_false_in_meta(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    expr: &FilterExpr,
    dicts: &HashMap<usize, FileDict>,
) -> bool {
    let schema = &meta.schema_meta.schema;
    match expr {
        FilterExpr::Pred(pred) => {
            if pred.map_key.is_some() {
                return true;
            }
            let Some(inv) = invert_zone_pred_for_3vl(&pred.pred) else {
                return true;
            };
            let Some(cidx) = schema.index_of(&pred.column) else {
                return true;
            };
            let blk = &rg_blocks_in_meta(meta, cidx, rg_idx)[mb_idx];
            let dt = &schema.fields()[cidx].data_type;
            if matches!(
                dt,
                cetra_format::PhysicalType::Float16
                    | cetra_format::PhysicalType::Float32
                    | cetra_format::PhysicalType::Float64
            ) && (blk.block_flags & BLOCK_FLAG_HAS_NAN) != 0
            {
                return true;
            }
            zone_map_may_match(
                blk,
                dt,
                meta.col_dir[cidx].col_flags,
                &inv,
                dicts.get(&cidx),
            )
        }
        FilterExpr::And(cs) => cs
            .iter()
            .any(|c| filter_expr_may_be_false_in_meta(meta, rg_idx, mb_idx, c, dicts)),
        FilterExpr::Or(cs) => cs
            .iter()
            .all(|c| filter_expr_may_be_false_in_meta(meta, rg_idx, mb_idx, c, dicts)),
        FilterExpr::Not(inner) => {
            filter_expr_may_be_true_in_meta(meta, rg_idx, mb_idx, inner, dicts)
        }
    }
}

/// Visits surviving mini-blocks using **strictly in-memory** `CetraFileMeta` (`time_range`, Hot blooms,
/// Hot dicts, and RG/MB zone maps — NEVER performs any I/O or fetches Lazy blooms/dicts).
fn visit_surviving_mbs(
    meta: &CetraFileMeta,
    table: FileTable,
    schema: &Schema,
    plan: &CompiledScanSpec,
    stop_after_first_mb_per_rg: bool,
    mut on_mb: impl FnMut(usize, &BlockEntry),
) -> Result<(), FormatError> {
    let num_rgs = meta.rg_dir.len();
    if num_rgs == 0
        || meta.postscript.row_count == 0
        || plan.time_range.is_empty()
        || meta.col_dir.is_empty()
    {
        return Ok(());
    }
    let file_schema = &meta.schema_meta.schema;
    let Some(classified) = classify_file_filters(plan, schema, meta) else {
        return Ok(());
    };

    // Hot blooms ONLY (in-memory Hot Tail slice; returns Ok(None) for Lazy blooms -> 0 I/O).
    let mut hot_blooms: Vec<(usize, Arc<BloomIndex>, Vec<u64>)> = Vec::new();
    let mut lookup_zpreds: Vec<(usize, ZonePred)> = Vec::new();
    for lk in &classified.id_lookups {
        if lk.values.is_empty() {
            return Ok(());
        }
        if let Some(cidx) = file_schema.index_of(&lk.column) {
            let hashes: Vec<u64> = lk.values.iter().map(|v| cetra_bloom_hash(v)).collect();
            if let Some(bloom) = meta.hot_bloom(cidx)? {
                if !bloom.contains_any_hash(&hashes) {
                    return Ok(());
                }
                hot_blooms.push((cidx, bloom, hashes));
            }
            if let Some(zp) =
                id_lookup_zone_pred_in_meta(&file_schema.fields()[cidx].data_type, &lk.values)
            {
                lookup_zpreds.push((cidx, zp));
            }
        }
    }

    // Hot dicts ONLY for columns referenced by zone-map predicates (in-memory Hot Tail slice).
    let mut hot_dicts: HashMap<usize, FileDict> = HashMap::new();
    let mut try_load_hot_dict = |cidx: usize| -> Result<(), FormatError> {
        if let std::collections::hash_map::Entry::Vacant(e) = hot_dicts.entry(cidx)
            && let Some(dict) = meta.hot_dict(cidx)?
        {
            e.insert(dict);
        }
        Ok(())
    };
    for &(cidx, _) in &lookup_zpreds {
        try_load_hot_dict(cidx)?;
    }
    for p in &classified.predicates {
        if p.map_key.is_none()
            && let Some(cidx) = file_schema.index_of(&p.column)
        {
            try_load_hot_dict(cidx)?;
        }
    }
    fn collect_expr_cols(
        expr: &FilterExpr,
        file_schema: &cetra_format::FormatSchema,
        out: &mut BTreeSet<usize>,
    ) {
        match expr {
            FilterExpr::Pred(p) => {
                if p.map_key.is_none()
                    && let Some(cidx) = file_schema.index_of(&p.column)
                {
                    out.insert(cidx);
                }
            }
            FilterExpr::And(cs) | FilterExpr::Or(cs) => {
                for c in cs {
                    collect_expr_cols(c, file_schema, out);
                }
            }
            FilterExpr::Not(inner) => collect_expr_cols(inner, file_schema, out),
        }
    }
    let mut expr_cols = BTreeSet::new();
    for fe in &classified.filter_exprs {
        collect_expr_cols(fe, file_schema, &mut expr_cols);
    }
    for cidx in expr_cols {
        try_load_hot_dict(cidx)?;
    }

    let time_col_idx = if plan.time_range.is_all() {
        None
    } else {
        file_schema.index_of(time_column(table))
    };
    let time_zpred = ZonePred::Between(
        ZoneValue::TimestampNs(plan.time_range.min_ns_or_min()),
        ZoneValue::TimestampNs(plan.time_range.max_ns_or_max()),
    );

    let fields = file_schema.fields();

    'rg: for rg_idx in 0..num_rgs {
        for (_, bloom, hashes) in &hot_blooms {
            if !bloom.rg_may_contain_any_hash(rg_idx, hashes) {
                continue 'rg;
            }
        }
        let col0_blocks = rg_blocks_in_meta(meta, 0, rg_idx);
        if col0_blocks.is_empty() {
            continue;
        }
        'mb: for (mb_idx, col0_blk) in col0_blocks.iter().enumerate() {
            if let Some(tc) = time_col_idx {
                let blk = &rg_blocks_in_meta(meta, tc, rg_idx)[mb_idx];
                if !zone_map_may_match(
                    blk,
                    &fields[tc].data_type,
                    meta.col_dir[tc].col_flags,
                    &time_zpred,
                    hot_dicts.get(&tc),
                ) {
                    continue 'mb;
                }
            }
            for (cidx, zp) in &lookup_zpreds {
                let blk = &rg_blocks_in_meta(meta, *cidx, rg_idx)[mb_idx];
                if !zone_map_may_match(
                    blk,
                    &fields[*cidx].data_type,
                    meta.col_dir[*cidx].col_flags,
                    zp,
                    hot_dicts.get(cidx),
                ) {
                    continue 'mb;
                }
            }
            for p in &classified.predicates {
                if p.map_key.is_some() {
                    continue;
                }
                if let Some(cidx) = file_schema.index_of(&p.column) {
                    let blk = &rg_blocks_in_meta(meta, cidx, rg_idx)[mb_idx];
                    if !zone_map_may_match(
                        blk,
                        &fields[cidx].data_type,
                        meta.col_dir[cidx].col_flags,
                        &p.pred,
                        hot_dicts.get(&cidx),
                    ) {
                        continue 'mb;
                    }
                }
            }
            for fe in &classified.filter_exprs {
                if !filter_expr_may_be_true_in_meta(meta, rg_idx, mb_idx, fe, &hot_dicts) {
                    continue 'mb;
                }
            }
            on_mb(rg_idx, col0_blk);
            if stop_after_first_mb_per_rg {
                break;
            }
        }
    }

    Ok(())
}

/// Pre-prunes Row Groups using **strictly in-memory** `CetraFileMeta` (`time_range`, Hot blooms,
/// Hot dicts, and RG/MB zone maps — NEVER performs any I/O or fetches Lazy blooms/dicts).
fn pre_prune_rgs_in_memory(
    meta: &CetraFileMeta,
    table: FileTable,
    schema: &Schema,
    plan: &CompiledScanSpec,
) -> Result<Vec<usize>, FormatError> {
    let mut surviving_rgs = Vec::with_capacity(meta.rg_dir.len());
    visit_surviving_mbs(meta, table, schema, plan, true, |rg_idx, _| {
        surviving_rgs.push(rg_idx);
    })?;
    Ok(surviving_rgs)
}

/// Pre-prunes mini-blocks using **strictly in-memory** `CetraFileMeta` and merges contiguous
/// surviving mini-block row ranges into a `VecDeque<(u64, u64)>` for `FileScanCursor::TakeRows`.
fn pre_prune_mb_row_ranges_in_memory(
    meta: &CetraFileMeta,
    table: FileTable,
    schema: &Schema,
    plan: &CompiledScanSpec,
) -> Result<VecDeque<(u64, u64)>, FormatError> {
    let mut ranges: VecDeque<(u64, u64)> = VecDeque::new();
    visit_surviving_mbs(meta, table, schema, plan, false, |_, blk| {
        let mb_start = u64::from(blk.first_row);
        let mb_end = mb_start.saturating_add(u64::from(blk.row_count));
        if mb_start < mb_end {
            if let Some((_, prev_end)) = ranges.back_mut()
                && *prev_end == mb_start
            {
                *prev_end = mb_end;
            } else {
                ranges.push_back((mb_start, mb_end));
            }
        }
    })?;
    Ok(ranges)
}

/// Returns `true` iff `file` can be counted directly from `FileMeta::rows` with **0 disk / 0 S3 I/O**.
fn can_zero_io_count(
    file: &FileMeta,
    rg_indices: Option<&[usize]>,
    deletions: &[Arc<PendingDeletion>],
    table: FileTable,
    schema: &Schema,
    plan: &CompiledScanSpec,
) -> bool {
    if plan.emit_row_coords || rg_indices.is_some() {
        return false;
    }
    if plan.projection.as_deref() != Some(&[]) {
        return false;
    }
    if !plan.id_lookups.is_empty() || !plan.substrings.is_empty() || plan.has_unpushed_substrings {
        return false;
    }
    if !applicable(
        deletions,
        Some(file.deletions_applied_seq),
        file.min_ingest_time,
    )
    .is_empty()
    {
        return false;
    }
    if file.min_time > file.max_time
        || file.min_time < plan.time_range.min_ns_or_min()
        || file.max_time > plan.time_range.max_ns_or_max()
    {
        return false;
    }
    if plan.flat_filters.is_empty() {
        return true;
    }
    let Some(time_col_idx) = schema.index_of(time_column(table)) else {
        return false;
    };
    let field = &schema.fields()[time_col_idx];
    if field.nullable || !matches!(field.data_type, DataType::TimestampNs { .. }) {
        return false;
    }
    plan.flat_filters.iter().all(|expr| {
        time_expr_always_true_on_interval(expr, time_col_idx, file.min_time, file.max_time)
    })
}

fn is_col_index(expr: &Expr, col_idx: usize) -> bool {
    matches!(expr, Expr::Column { index, .. } if *index == col_idx)
}

/// Returns `true` ONLY when `expr` is a pure predicate on non-nullable timestamp column
/// `time_col_idx` that evaluates to `TRUE` for EVERY `t` in `[min_t, max_t]`.
fn time_expr_always_true_on_interval(
    expr: &Expr,
    time_col_idx: usize,
    min_t: i64,
    max_t: i64,
) -> bool {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => {
            time_expr_always_true_on_interval(left, time_col_idx, min_t, max_t)
                && time_expr_always_true_on_interval(right, time_col_idx, min_t, max_t)
        }
        Expr::Unary {
            op: UnaryOp::IsNotNull,
            expr: inner,
            ..
        } => is_col_index(inner, time_col_idx),
        Expr::Binary {
            left, op, right, ..
        } => {
            let (cmp_op, lit) = if is_col_index(left, time_col_idx)
                && let Expr::Literal(ScalarValue::TimestampNs { value, .. }) = right.as_ref()
            {
                (*op, *value)
            } else if is_col_index(right, time_col_idx)
                && let Expr::Literal(ScalarValue::TimestampNs { value, .. }) = left.as_ref()
            {
                let Some(flipped) = flip_cmp(*op) else {
                    return false;
                };
                (flipped, *value)
            } else {
                return false;
            };
            match cmp_op {
                BinaryOp::Eq | BinaryOp::IsNotDistinctFrom => min_t == lit && max_t == lit,
                BinaryOp::NotEq | BinaryOp::IsDistinctFrom => max_t < lit || min_t > lit,
                BinaryOp::Lt => max_t < lit,
                BinaryOp::LtEq => max_t <= lit,
                BinaryOp::Gt => min_t > lit,
                BinaryOp::GtEq => min_t >= lit,
                _ => false,
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            negated: false,
        } => {
            if !is_col_index(inner, time_col_idx) {
                return false;
            }
            let (
                Expr::Literal(ScalarValue::TimestampNs { value: lo, .. }),
                Expr::Literal(ScalarValue::TimestampNs { value: hi, .. }),
            ) = (low.as_ref(), high.as_ref())
            else {
                return false;
            };
            lo <= hi && min_t >= *lo && max_t <= *hi
        }
        _ => false,
    }
}

/// Resolves the single sibling `.ctpk` pack owned 1:1 by an L1 `spans` file,
/// caching its decoded [`PackToc`] in [`MetadataCache`].
struct SingleFilePackResolver {
    pack: PackMeta,
    pack_hint: Option<ExternalPackHint>,
    io: StorageIo,
    metadata_cache: Arc<MetadataCache>,
    runtime: tokio::runtime::Handle,
    cancel: CancelToken,
}

impl PackResolver for SingleFilePackResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        if pack_id != self.pack.id {
            return Err(FormatError::MissingPack { pack_id });
        }
        let rr = open_range_reader(
            &self.io,
            &self.pack.path,
            self.pack.size,
            self.runtime.clone(),
            self.cancel.clone(),
        )?;
        if let Some(cached) = self.metadata_cache.get_pack(pack_id) {
            return Ok(Arc::new(ChunkPackReader::open_with_toc(rr, cached)?));
        }
        // Zero-GET hydration when `M6a` inline_toc is present in ExternalPackHint:
        if let Some(ref hint) = self.pack_hint
            && rr.file_len() == hint.file_len
            && let Some(toc) = PackToc::from_external_hint(pack_id, hint)?
        {
            self.metadata_cache.insert_pack(pack_id, Arc::clone(&toc));
            return Ok(Arc::new(ChunkPackReader::open_with_toc(rr, toc)?));
        }
        let tail_hint = pack_open_tail_hint(
            rr.file_len(),
            rr.is_remote(),
            self.pack_hint.as_ref(),
            Some(self.pack.toc_size),
        );
        let reader = ChunkPackReader::open_with_tail_hint(rr, tail_hint)?;
        if reader.toc_arc().postscript.pack_id != pack_id {
            return Err(FormatError::Corrupt {
                reason: "pack_id header mismatch",
            });
        }
        self.metadata_cache
            .insert_pack(pack_id, Arc::clone(reader.toc_arc()));
        Ok(Arc::new(reader))
    }

    fn cached_toc(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
        if pack_id != self.pack.id {
            return None;
        }
        self.metadata_cache.get_pack(pack_id)
    }
}

enum FileScanCursor {
    Iter(Box<CetraScanIter>),
    IterWithCoords {
        iter: Box<CetraScanIter>,
        file_ordinal: u32,
    },
    ZeroIoCount {
        schema: Arc<Schema>,
        remaining_rows: u64,
        chunk_size: usize,
    },
    TakeRows {
        reader: Arc<CetraReader>,
        projection: Option<Vec<usize>>,
        ranges: VecDeque<(u64, u64)>,
        buffered: VecDeque<Batch>,
        batch_size: usize,
    },
}

type CursorNextBatch = (Batch, Option<(u32, Vec<u64>)>);

impl FileScanCursor {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
        file_batch_schema: &Arc<Schema>,
        dict_cache: &mut crate::format_io::convert::FormatDictCache,
    ) -> Result<Option<CursorNextBatch>, FormatError> {
        match self {
            Self::Iter(iter) => {
                let cancel_flag: Arc<dyn cetra_format::CancelFlag> = Arc::new(
                    crate::format_io::convert::CancelTokenAdapter(cancel.clone()),
                );
                let mut budget_adapter = res.map(crate::format_io::convert::ReservationAdapter);
                let budget = budget_adapter
                    .as_mut()
                    .map(|a| a as &mut dyn cetra_format::MemoryBudget);
                match guard_sync(|| iter.next_batch(Some(&cancel_flag), budget))? {
                    Some(fmt_batch) => {
                        let batch = crate::format_io::convert::from_format_batch_with_schema(
                            fmt_batch,
                            Arc::clone(file_batch_schema),
                            Some(dict_cache),
                        )?;
                        Ok(Some((batch, None)))
                    }
                    None => Ok(None),
                }
            }
            Self::IterWithCoords { iter, file_ordinal } => {
                let ord = *file_ordinal;
                let cancel_flag: Arc<dyn cetra_format::CancelFlag> = Arc::new(
                    crate::format_io::convert::CancelTokenAdapter(cancel.clone()),
                );
                let mut budget_adapter = res.map(crate::format_io::convert::ReservationAdapter);
                let budget = budget_adapter
                    .as_mut()
                    .map(|a| a as &mut dyn cetra_format::MemoryBudget);
                match guard_sync(|| iter.next_batch_with_row_ids(Some(&cancel_flag), budget))? {
                    Some((fmt_batch, rids)) => {
                        let batch = crate::format_io::convert::from_format_batch_with_schema(
                            fmt_batch,
                            Arc::clone(file_batch_schema),
                            Some(dict_cache),
                        )?;
                        Ok(Some((batch, Some((ord, rids)))))
                    }
                    None => Ok(None),
                }
            }
            Self::ZeroIoCount {
                schema,
                remaining_rows,
                chunk_size,
            } => {
                if cancel.is_cancelled() {
                    return Err(FormatError::Cancelled);
                }
                if *remaining_rows == 0 {
                    return Ok(None);
                }
                let take_u64 = (*remaining_rows).min(*chunk_size as u64);
                let take = usize::try_from(take_u64).unwrap_or(*chunk_size);
                *remaining_rows -= take as u64;
                let batch = Batch::try_new(Arc::clone(schema), Vec::new(), take, Selection::All)
                    .map_err(crate::format_io::convert::column_err_to_format)?;
                Ok(Some((batch, None)))
            }
            Self::TakeRows {
                reader,
                projection,
                ranges,
                buffered,
                batch_size,
            } => {
                let res_before = res.as_ref().map(|r| r.size());
                loop {
                    if cancel.is_cancelled() {
                        return Err(FormatError::Cancelled);
                    }
                    if let Some(batch) = buffered.pop_front() {
                        if batch.is_empty() {
                            continue;
                        }
                        let mem = batch.memory_bytes();
                        if let Some(r) = res.as_deref_mut()
                            && r.try_grow(mem).is_err()
                        {
                            if let Some(before) = res_before
                                && r.size() > before
                            {
                                r.shrink(r.size() - before);
                            }
                            return Err(FormatError::MemoryExceeded);
                        }
                        return Ok(Some((batch, None)));
                    }
                    let mut row_ids: Vec<u64> = Vec::with_capacity(*batch_size);
                    while row_ids.len() < *batch_size {
                        let Some((lo, hi)) = ranges.front_mut() else {
                            break;
                        };
                        let need = (*batch_size - row_ids.len()) as u64;
                        let avail = hi.saturating_sub(*lo);
                        let take = need.min(avail);
                        for r in *lo..(*lo + take) {
                            row_ids.push(r);
                        }
                        *lo += take;
                        if *lo >= *hi {
                            ranges.pop_front();
                        }
                    }
                    if row_ids.is_empty() {
                        return Ok(None);
                    }
                    let cancel_flag: Arc<dyn cetra_format::CancelFlag> = Arc::new(
                        crate::format_io::convert::CancelTokenAdapter(cancel.clone()),
                    );
                    let batches = guard_sync(|| {
                        reader.take_rows_with_limits(
                            &row_ids,
                            projection.as_deref(),
                            1,
                            Some(&cancel_flag),
                            None,
                        )
                    })?;
                    for fmt_b in batches {
                        if !fmt_b.is_empty() {
                            buffered.push_back(
                                crate::format_io::convert::from_format_batch_with_schema(
                                    fmt_b,
                                    Arc::clone(file_batch_schema),
                                    Some(dict_cache),
                                )?,
                            );
                        }
                    }
                }
            }
        }
    }
}

enum ScanColSlot {
    FromFile(usize),
    FillNull(DataType),
}

struct ScanBatchFill {
    schema: Arc<Schema>,
    slots: Vec<ScanColSlot>,
}

fn refresh_active_weights(cache: &MetadataCache, file_id: FileId, pack_id: Option<[u8; 16]>) {
    cache.refresh_cetra_weight(file_id);
    if let Some(pid) = pack_id {
        cache.refresh_pack_weight(pid);
    }
}

struct ActiveWeightsGuard<'a> {
    cache: &'a MetadataCache,
    file_id: FileId,
    pack_id: Option<[u8; 16]>,
    armed: bool,
}

impl Drop for ActiveWeightsGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            refresh_active_weights(self.cache, self.file_id, self.pack_id);
        }
    }
}

struct ActiveFileScan {
    file_id: FileId,
    pack_id: Option<[u8; 16]>,
    cursor: FileScanCursor,
    file_batch_schema: Arc<Schema>,
    dict_cache: crate::format_io::convert::FormatDictCache,
    fill_layout: Option<ScanBatchFill>,
    coord_scan_schema: Option<Arc<Schema>>,
    tombstone_pred: Option<Expr>,
    remapped_filters: Vec<Expr>,
    /// Maps each output column slot to its position in the scanned batch (`None` if identity).
    scan_to_output: Option<Vec<usize>>,
}

struct StatamPartitionStream {
    io: StorageIo,
    table: FileTable,
    schema: Arc<Schema>,
    files: VecDeque<FileWork>,
    deletions: Arc<[Arc<PendingDeletion>]>,
    metadata_cache: Arc<MetadataCache>,
    suspects: Suspects,
    runtime: tokio::runtime::Handle,
    plan: Arc<CompiledScanSpec>,
    remaining: Option<usize>,
    eval: EvalContext,
    batch_size: usize,
    chunk_to_batch_size: bool,
    read_threads: usize,
    executor: Option<Arc<dyn TaskExecutor>>,
    active_file: Option<ActiveFileScan>,
}

impl StatamPartitionStream {
    fn open_next_file(
        &mut self,
        cancel: &CancelToken,
    ) -> Result<Option<ActiveFileScan>, QueryError> {
        'next_file: while let Some(work) = self.files.pop_front() {
            if cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            let FileWork {
                file_ordinal,
                file,
                rg_indices,
            } = work;

            // M3.5.4: Zero-I/O COUNT(*) fast path — emits 0-column batches directly from
            // `FileMeta::rows` before touching `open_range_reader` or `MetadataCache`.
            if can_zero_io_count(
                &file,
                rg_indices.as_deref(),
                &self.deletions,
                self.table,
                &self.schema,
                &self.plan,
            ) {
                let remaining_rows = match self.remaining {
                    Some(rem) => file.rows.min(rem as u64),
                    None => file.rows,
                };
                if remaining_rows == 0 {
                    continue 'next_file;
                }
                let chunk_size = self.batch_size.clamp(1, ZERO_IO_COUNT_MAX_CHUNK);
                let zero_schema = Arc::clone(&self.plan.projected_schema);
                return Ok(Some(ActiveFileScan {
                    file_id: file.id,
                    pack_id: None,
                    cursor: FileScanCursor::ZeroIoCount {
                        schema: Arc::clone(&zero_schema),
                        remaining_rows,
                        chunk_size,
                    },
                    file_batch_schema: zero_schema,
                    dict_cache: crate::format_io::convert::FormatDictCache::default(),
                    fill_layout: None,
                    coord_scan_schema: None,
                    tombstone_pred: None,
                    remapped_filters: Vec::new(),
                    scan_to_output: None,
                }));
            }

            let (meta, maybe_rr, tail) = load_cached_statam_meta(
                &self.io,
                &file,
                &self.metadata_cache,
                &self.suspects,
                &self.runtime,
                cancel,
            )?;
            let pack_id = file.pack.as_ref().map(|p| p.id);
            let mut refresh_guard = ActiveWeightsGuard {
                cache: &self.metadata_cache,
                file_id: file.id,
                pack_id,
                armed: true,
            };

            // Resolve every target schema column against the file's schema by name
            // (spec 03 §3 schema evolution: missing nullable columns become `Const(Null)`;
            // missing non-nullable columns or type mismatches are corrupt).
            let file_schema = &meta.schema_meta.schema;
            let full_to_file =
                validate_file_schema(&self.schema, file_schema, &self.suspects, file.id)?;

            // Per-file exact-pushed vs residual filter classification using `meta.col_dir`.
            let Some(mut classified) = classify_file_filters(&self.plan, &self.schema, &meta)
            else {
                continue 'next_file;
            };

            let rr = match maybe_rr {
                Some(rr) => rr,
                None => open_range_reader(
                    &self.io,
                    &file.path,
                    file.size,
                    self.runtime.clone(),
                    cancel.clone(),
                )
                .map_err(|e| map_statam_err(&self.suspects, file.id, e))?,
            };

            let file_deletions = applicable(
                &self.deletions,
                Some(file.deletions_applied_seq),
                file.min_ingest_time,
            );
            let tombstone_full = if file_deletions.is_empty() {
                None
            } else {
                let specs = to_tombstone_specs(&file_deletions);
                covered_predicate(tombstone_table(self.table), &self.schema, &specs)?
            };

            // Determine whether compaction's bounded-RAM `TakeRows` windowing applies.
            // Because `TakeRows` does not evaluate Statam filters, keep ALL `raw_filters` in
            // `residual_full` whenever `use_take_rows` is chosen.
            let max_mb_rows = meta
                .block_dir
                .iter()
                .map(|b| usize::from(b.row_count))
                .max()
                .unwrap_or(0);
            let use_take_rows = self.chunk_to_batch_size
                && !self.plan.emit_row_coords
                && rg_indices.is_none()
                && max_mb_rows > self.batch_size
                && classified.id_lookups.is_empty()
                && classified.substrings.is_empty()
                && !self.plan.eligible_sort_desc;

            if use_take_rows {
                classified.predicates.clear();
                classified.filter_exprs.clear();
                classified.residual_full = self.plan.raw_filters.clone();
            }

            let mut scan_set = self.plan.output_cols.clone();
            for residual in &classified.residual_full {
                residual.referenced_columns(&mut scan_set);
            }
            if let Some(ref pred) = tombstone_full {
                pred.referenced_columns(&mut scan_set);
            }

            let scan_indices: Vec<usize> = scan_set.into_iter().collect();
            let mut file_proj = Vec::with_capacity(scan_indices.len());
            let mut slots = Vec::with_capacity(scan_indices.len());
            let mut has_missing_col = false;
            let mut all_nullable_match = true;
            for &full_idx in &scan_indices {
                match full_to_file[full_idx] {
                    Some(file_idx) => {
                        let file_pos = file_proj.len();
                        file_proj.push(file_idx);
                        all_nullable_match &= self.schema.fields()[full_idx].nullable
                            == file_schema.fields()[file_idx].nullable;
                        slots.push(ScanColSlot::FromFile(file_pos));
                    }
                    None => {
                        has_missing_col = true;
                        slots.push(ScanColSlot::FillNull(
                            self.schema.fields()[full_idx].data_type.clone(),
                        ));
                    }
                }
            }

            let is_all_in_order = file_proj.len() == file_schema.len()
                && file_proj.iter().enumerate().all(|(i, &c)| i == c);
            let req_projection = if is_all_in_order {
                None
            } else {
                Some(file_proj)
            };
            let scan_schema = Arc::new(self.schema.project(&scan_indices)?);
            let file_batch_schema = build_file_batch_schema(
                &self.schema,
                file_schema,
                &full_to_file,
                &scan_indices,
                &scan_schema,
                has_missing_col,
                all_nullable_match,
            )?;
            let fill_layout = if has_missing_col {
                Some(ScanBatchFill {
                    schema: Arc::clone(&scan_schema),
                    slots,
                })
            } else {
                None
            };
            let coord_scan_schema = if self.plan.emit_row_coords {
                let mut fields = scan_schema.fields().to_vec();
                fields.push(Field::new(ROW_COORD_FILE_COL, DataType::I64, false));
                fields.push(Field::new(ROW_COORD_ROW_COL, DataType::I64, false));
                Some(Schema::try_new_arc(fields)?)
            } else {
                None
            };

            let mut full_to_scan: Vec<Option<usize>> = vec![None; self.schema.len()];
            for (scan_pos, &full_idx) in scan_indices.iter().enumerate() {
                full_to_scan[full_idx] = Some(scan_pos);
            }

            let tombstone_pred = match tombstone_full {
                Some(ref expr) => Some(expr.remap_columns(&full_to_scan)?),
                None => None,
            };
            let remapped_filters: Vec<Expr> = classified
                .residual_full
                .iter()
                .map(|f| f.remap_columns(&full_to_scan))
                .collect::<Result<Vec<_>, _>>()?;

            let scan_to_output = match &self.plan.projection {
                Some(out_indices) => {
                    let mut map = Vec::with_capacity(
                        out_indices.len() + if self.plan.emit_row_coords { 2 } else { 0 },
                    );
                    for &full_idx in out_indices {
                        let pos = full_to_scan[full_idx]
                            .ok_or_else(|| QueryError::internal("projected column missing"))?;
                        map.push(pos);
                    }
                    if self.plan.emit_row_coords {
                        map.push(scan_indices.len());
                        map.push(scan_indices.len() + 1);
                    }
                    let expected_scan_len =
                        scan_indices.len() + if self.plan.emit_row_coords { 2 } else { 0 };
                    let identity = map.len() == expected_scan_len
                        && map.iter().enumerate().all(|(i, &p)| i == p);
                    if identity { None } else { Some(map) }
                }
                None => None,
            };

            // M3.5.4: Merge output + per-file residual + tombstone `MapProjection` lattice into
            // native `MapReadMode::{Full, KeysOnly, Keys}`.
            let mut merged_map_proj = self.plan.output_map_projections.clone();
            for residual in &classified.residual_full {
                collect_expr_map_projections(residual, &self.schema, &mut merged_map_proj);
            }
            if let Some(ref pred) = tombstone_full {
                collect_expr_map_projections(pred, &self.schema, &mut merged_map_proj);
            }
            let mut map_projections: HashMap<String, MapReadMode> = HashMap::new();
            for (col_name, proj) in &merged_map_proj {
                let is_valid_map = file_schema.index_of(col_name).is_some_and(|cidx| {
                    meta.col_dir.get(cidx).is_some()
                        && file_schema
                            .fields()
                            .get(cidx)
                            .is_some_and(|f| f.data_type.is_map_utf8())
                });
                if !is_valid_map {
                    continue;
                }
                match proj {
                    MapProjection::Full => {
                        map_projections.insert(col_name.clone(), MapReadMode::Full);
                    }
                    MapProjection::KeysOnly => {
                        map_projections.insert(col_name.clone(), MapReadMode::KeysOnly);
                    }
                    MapProjection::Keys(keys) if !keys.is_empty() => {
                        map_projections.insert(
                            col_name.clone(),
                            MapReadMode::Keys(keys.iter().cloned().collect()),
                        );
                    }
                    MapProjection::Keys(_) => {}
                }
            }

            let packs: Option<Arc<dyn PackResolver>> = file.pack.as_ref().map(|pack| {
                Arc::new(SingleFilePackResolver {
                    pack: pack.clone(),
                    pack_hint: meta.pack_hint(pack.id).cloned(),
                    io: self.io.clone(),
                    metadata_cache: Arc::clone(&self.metadata_cache),
                    runtime: self.runtime.clone(),
                    cancel: cancel.clone(),
                }) as Arc<dyn PackResolver>
            });

            let reader = Arc::new(
                guard_sync(|| {
                    CetraReader::open_with_shared_meta_and_tail(rr, Arc::clone(&meta), packs, tail)
                })
                .map_err(|e| map_statam_err(&self.suspects, file.id, e))?,
            );

            // M3.5.2: Exact `sort_desc_hint` and `req.limit` rules — now unlocked whenever
            // per-file `residual` is empty and 0 applicable tombstones exist!
            let no_residual_or_tombstones = remapped_filters.is_empty() && tombstone_pred.is_none();
            let sort_desc_hint = self.plan.eligible_sort_desc
                && no_residual_or_tombstones
                && self.plan.limit.is_some()
                && rg_indices.is_none();
            let req_limit =
                if no_residual_or_tombstones && (!self.plan.has_sort_hints || sort_desc_hint) {
                    if !self.plan.has_sort_hints {
                        self.remaining
                    } else {
                        self.plan.limit
                    }
                } else {
                    None
                };

            let use_take_rows = use_take_rows
                && map_projections
                    .values()
                    .all(|mode| matches!(mode, MapReadMode::Full));

            let cursor = if use_take_rows {
                let ranges =
                    pre_prune_mb_row_ranges_in_memory(&meta, self.table, &self.schema, &self.plan)
                        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                if ranges.is_empty() {
                    continue 'next_file;
                }
                FileScanCursor::TakeRows {
                    reader,
                    projection: req_projection,
                    ranges,
                    buffered: VecDeque::new(),
                    batch_size: self.batch_size,
                }
            } else {
                let req = ScanRequest {
                    projection: req_projection,
                    map_projections,
                    field_paths: HashMap::new(),
                    time_range: self.plan.time_range.clone(),
                    id_lookups: classified.id_lookups,
                    predicates: classified.predicates,
                    filter_exprs: classified.filter_exprs,
                    substrings: classified.substrings,
                    sort_desc_hint,
                    limit: req_limit,
                    top_k: None,
                    coalesce_mode: CoalesceMode::Auto,
                    read_threads: self.read_threads,
                    rg_indices,
                    executor: self.executor.clone(),
                };
                let iter = guard_sync(|| reader.scan_iter(req))
                    .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                if self.plan.emit_row_coords {
                    FileScanCursor::IterWithCoords {
                        iter: Box::new(iter),
                        file_ordinal,
                    }
                } else {
                    FileScanCursor::Iter(Box::new(iter))
                }
            };

            refresh_guard.armed = false;
            return Ok(Some(ActiveFileScan {
                file_id: file.id,
                pack_id,
                cursor,
                file_batch_schema,
                dict_cache: crate::format_io::convert::FormatDictCache::default(),
                fill_layout,
                coord_scan_schema,
                tombstone_pred,
                remapped_filters,
                scan_to_output,
            }));
        }
        Ok(None)
    }

    fn refresh_active_weights(&self, file_id: FileId, pack_id: Option<[u8; 16]>) {
        refresh_active_weights(&self.metadata_cache, file_id, pack_id);
    }

    fn clear_active_file(&mut self) {
        if let Some(active) = self.active_file.take() {
            self.refresh_active_weights(active.file_id, active.pack_id);
        }
    }
}

impl Drop for StatamPartitionStream {
    fn drop(&mut self) {
        self.clear_active_file();
    }
}

fn fill_missing_columns(batch: &Batch, layout: &ScanBatchFill) -> Result<Batch, QueryError> {
    let raw_len = batch.raw_len();
    let src_cols = batch.columns();
    let mut cols = Vec::with_capacity(layout.slots.len());
    for slot in &layout.slots {
        match slot {
            ScanColSlot::FromFile(idx) => {
                let col = src_cols
                    .get(*idx)
                    .ok_or_else(|| QueryError::internal("scanned column index out of bounds"))?;
                cols.push(Arc::clone(col));
            }
            ScanColSlot::FillNull(dt) => {
                cols.push(Arc::new(Column::Const {
                    value: ScalarValue::Null(dt.clone()),
                    len: raw_len,
                }));
            }
        }
    }
    Ok(Batch::try_new_shared(
        Arc::clone(&layout.schema),
        cols,
        raw_len,
        batch.selection().clone(),
    )?)
}

fn attach_row_coords(
    batch: &Batch,
    coord_schema: &Arc<Schema>,
    file_ordinal: u32,
    row_ids: &[u64],
) -> Result<Batch, QueryError> {
    if row_ids.len() != batch.num_rows() {
        return Err(QueryError::internal(
            "row_ids length mismatch in open_with_row_coords",
        ));
    }
    let raw_len = batch.raw_len();
    let mut row_idx_vals = vec![0i64; raw_len];
    match batch.selection() {
        Selection::All => {
            for (pos, &rid) in row_ids.iter().enumerate() {
                row_idx_vals[pos] = i64::try_from(rid).map_err(|_| QueryError::TooLarge)?;
            }
        }
        Selection::Mask(bm) => {
            for (phys, &rid) in bm.iter_ones().zip(row_ids.iter()) {
                row_idx_vals[phys] = i64::try_from(rid).map_err(|_| QueryError::TooLarge)?;
            }
        }
        Selection::Indices(idxs) => {
            for (&phys, &rid) in idxs.iter().zip(row_ids.iter()) {
                row_idx_vals[phys as usize] =
                    i64::try_from(rid).map_err(|_| QueryError::TooLarge)?;
            }
        }
    }
    let mut cols = Vec::with_capacity(batch.columns().len() + 2);
    cols.extend(batch.columns().iter().map(Arc::clone));
    cols.push(Arc::new(Column::Const {
        value: ScalarValue::I64(i64::from(file_ordinal)),
        len: raw_len,
    }));
    cols.push(Arc::new(Column::Flat(FlatColumn::try_new(
        FlatData::I64(row_idx_vals),
        None,
    )?)));
    Ok(Batch::try_new_shared(
        Arc::clone(coord_schema),
        cols,
        raw_len,
        batch.selection().clone(),
    )?)
}

fn project_scanned_batch(
    batch: Batch,
    projected_schema: &Arc<Schema>,
    scan_to_output: Option<&[usize]>,
) -> Result<Batch, QueryError> {
    let Some(indices) = scan_to_output else {
        return Ok(batch);
    };
    let cols: Vec<Arc<Column>> = indices
        .iter()
        .map(|&idx| Arc::clone(&batch.columns()[idx]))
        .collect();
    let out = Batch::try_new_shared(
        Arc::clone(projected_schema),
        cols,
        batch.raw_len(),
        batch.selection().clone(),
    )?;
    Ok(out)
}

fn truncate_active_rows(batch: Batch, keep: usize) -> Result<Batch, QueryError> {
    if batch.num_rows() <= keep {
        return Ok(batch);
    }
    match batch.selection() {
        Selection::All => Ok(batch.slice(0, keep, None)?),
        Selection::Indices(ids) => {
            let trimmed = ids[..keep].to_vec();
            Ok(batch.into_with_selection(Selection::Indices(trimmed))?)
        }
        Selection::Mask(bm) => {
            let mut trimmed = Vec::with_capacity(keep);
            for row in bm.iter_ones().take(keep) {
                let idx = u32::try_from(row).map_err(|_| QueryError::TooLarge)?;
                trimmed.push(idx);
            }
            Ok(batch.into_with_selection(Selection::Indices(trimmed))?)
        }
    }
}

impl PartitionStream for StatamPartitionStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());

        loop {
            if cancel.is_cancelled() {
                rollback_res(res, before);
                return Err(QueryError::Cancelled);
            }
            if self.remaining == Some(0) {
                rollback_res(res, before);
                return Ok(None);
            }

            if self.active_file.is_none() {
                match self.open_next_file(cancel) {
                    Ok(Some(active)) => {
                        self.clear_active_file();
                        self.active_file = Some(active);
                    }
                    Ok(None) => {
                        rollback_res(res, before);
                        return Ok(None);
                    }
                    Err(err) => {
                        rollback_res(res, before);
                        return Err(err);
                    }
                }
            }

            let Some(active) = self.active_file.as_mut() else {
                rollback_res(res, before);
                return Ok(None);
            };
            let file_id = active.file_id;
            let pulled = active.cursor.next_batch(
                cancel,
                res.as_deref_mut(),
                &active.file_batch_schema,
                &mut active.dict_cache,
            );
            let (raw_batch, coords_opt) = match pulled {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    self.clear_active_file();
                    rollback_res(res.as_deref_mut(), before);
                    continue;
                }
                Err(err) => {
                    self.clear_active_file();
                    rollback_res(res, before);
                    return Err(map_statam_err(&self.suspects, file_id, err));
                }
            };

            let raw_batch = match &active.fill_layout {
                Some(layout) => fill_missing_columns(&raw_batch, layout)
                    .inspect_err(|_| rollback_res(res.as_deref_mut(), before))?,
                None => raw_batch,
            };

            let raw_batch = match (&active.coord_scan_schema, coords_opt) {
                (Some(coord_schema), Some((file_ord, row_ids))) => {
                    attach_row_coords(&raw_batch, coord_schema, file_ord, &row_ids)
                        .inspect_err(|_| rollback_res(res.as_deref_mut(), before))?
                }
                _ => raw_batch,
            };

            let filtered = apply_tombstones_and_filters(
                raw_batch,
                active.tombstone_pred.as_ref(),
                &active.remapped_filters,
                &self.eval,
                res.as_deref_mut(),
                before,
            )?;
            if filtered.is_empty() {
                rollback_res(res.as_deref_mut(), before);
                continue;
            }

            let mut out = project_scanned_batch(
                filtered,
                &self.plan.projected_schema,
                active.scan_to_output.as_deref(),
            )
            .inspect_err(|_| rollback_res(res.as_deref_mut(), before))?;

            if let Some(rem) = self.remaining.as_mut() {
                if out.num_rows() > *rem {
                    out = truncate_active_rows(out, *rem)
                        .inspect_err(|_| rollback_res(res.as_deref_mut(), before))?;
                }
                *rem = rem.saturating_sub(out.num_rows());
            }

            reconcile_res(res, before, out.memory_bytes())?;
            return Ok(Some(out));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use cetra_column::{Batch, CancelToken, DataType, GlobalPool, ScalarValue, Schema};
    use cetra_core::ids::ProjectId;
    use cetra_core::schema::{scores, spans, traces};
    use cetra_format::{
        CetraReader, ChunkPackBuilder, InMemoryPackResolver, PackWriteOptions, SliceReader,
    };
    use cetra_query::exec::{
        ExecContext, ExecMetrics, IdLookupHint, MapProjection, ScanSource, ScanSpec, SortHint,
        SpillManager, SubstringHint, TimeRangeHint, WorkerPool,
    };
    use cetra_query::{BinaryOp, EvalContext, Expr, QueryError, ScalarFn};
    use chrono::NaiveDate;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FileId, FileMeta, FileTable, PackMeta};
    use crate::format_io::{BatchFileWriter, write_file_batch};
    use crate::test_support::{
        Call, ChaosStore, Fault, score_row, score_rows, span_row, span_rows, trace_batch,
    };
    use crate::verify::{Suspects, VerifyQueue};

    /// Decodes a stored `.cetra` file (and optional sibling `.ctpk` pack bytes) into one `Batch`.
    pub(crate) fn read_stored_statam(
        bytes: Bytes,
        pack: Option<([u8; 16], Bytes)>,
        schema: Arc<Schema>,
    ) -> Batch {
        let rr = Arc::new(SliceReader::new(bytes));
        let packs: Option<Arc<dyn PackResolver>> = pack.map(|(pack_id, pack_bytes)| {
            let mut resolver = InMemoryPackResolver::new();
            resolver
                .insert_bytes(pack_id, pack_bytes)
                .expect("open test pack");
            Arc::new(resolver) as Arc<dyn PackResolver>
        });
        let reader = Arc::new(CetraReader::open(rr, packs).expect("open test statam"));
        let batches = reader
            .scan(&ScanRequest {
                read_threads: 1,
                ..ScanRequest::default()
            })
            .expect("scan test statam");
        if batches.is_empty() {
            return Batch::empty(schema);
        }
        let converted: Vec<Batch> = batches
            .into_iter()
            .map(|b| crate::format_io::convert::from_format_batch(b).expect("convert statam batch"))
            .collect();
        let refs: Vec<&Batch> = converted.iter().collect();
        Batch::concat(schema, &refs, None).expect("concat statam batches")
    }

    fn project() -> ProjectId {
        "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap()
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, d).unwrap()
    }

    fn ns(day_num: u32, secs: i64) -> i64 {
        let date = day(day_num);
        date.and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_nanos_opt()
            .unwrap()
            + secs * 1_000_000_000
    }

    fn make_exec_ctx(pool_cap: usize, cancel: CancelToken) -> ExecContext {
        let pool = GlobalPool::standalone(pool_cap);
        let workers = Arc::new(WorkerPool::new(1).unwrap());
        ExecContext {
            pool,
            eval: EvalContext::new(0, cancel),
            spill: Arc::new(SpillManager::with_fixed_cap(PathBuf::new(), 0)),
            workers,
            batch_size: 8192,
            target_partitions: 1,
            metrics: ExecMetrics::new(),
        }
    }

    async fn put_statam_file(
        store: &Arc<dyn ObjectStore>,
        table: FileTable,
        level: u8,
        d: NaiveDate,
        batch: &Batch,
    ) -> Arc<FileMeta> {
        let written = write_file_batch(table, level, &[Arc::new(batch.clone())]).unwrap();
        let (path, id) = crate::objects::Objects::table_file_path(table, project(), d, level);
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(written.bytes.clone()),
            )
            .await
            .unwrap();
        Arc::new(FileMeta {
            id,
            table,
            project: project(),
            day: d,
            level,
            path,
            size: written.bytes.len() as u64,
            footer_size: written.footer_size,
            rows: written.rows,
            min_time: written.min_time,
            max_time: written.max_time,
            min_ingest_time: written.min_ingest_time,
            max_ingest_time: written.max_ingest_time,
            fully_merged: level == 1,
            deletions_applied_seq: 0,
            pack: None,
        })
    }

    async fn put_l1_spans_with_pack(
        store: &Arc<dyn ObjectStore>,
        d: NaiveDate,
        batch: &Batch,
    ) -> Arc<FileMeta> {
        let (path, id) =
            crate::objects::Objects::table_file_path(FileTable::Spans, project(), d, 1);
        let pack_uuid = Uuid::now_v7();
        let pack_id = *pack_uuid.as_bytes();
        let pack_path = crate::objects::Objects::pack_file_path(project(), d, pack_uuid);
        let pb = ChunkPackBuilder::new_streaming(
            pack_id,
            PackWriteOptions::default(),
            Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut writer =
            BatchFileWriter::new_with_pack(FileTable::Spans, 1, Cursor::new(Vec::new()), Some(pb))
                .unwrap();
        writer.write(batch).unwrap();
        let (statam_cursor, summary, pack_opt) = writer.finish().unwrap();
        let statam_bytes = Bytes::from(statam_cursor.into_inner());
        let pack_meta = if let Some((pack_cursor, pstats)) = pack_opt {
            let pack_bytes = Bytes::from(pack_cursor.into_inner());
            store
                .put(
                    &ObjectPath::from(pack_path.as_str()),
                    PutPayload::from(pack_bytes.clone()),
                )
                .await
                .unwrap();
            Some(PackMeta {
                id: pack_id,
                path: pack_path,
                size: pack_bytes.len() as u64,
                toc_size: u64::from(pstats.toc_stored_bytes),
            })
        } else {
            None
        };
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(statam_bytes.clone()),
            )
            .await
            .unwrap();
        Arc::new(FileMeta {
            id,
            table: FileTable::Spans,
            project: project(),
            day: d,
            level: 1,
            path,
            size: statam_bytes.len() as u64,
            footer_size: summary.footer_size,
            rows: summary.rows,
            min_time: summary.min_time,
            max_time: summary.max_time,
            min_ingest_time: summary.min_ingest_time,
            max_ingest_time: summary.max_ingest_time,
            fully_merged: true,
            deletions_applied_seq: 0,
            pack: pack_meta,
        })
    }

    fn drain_source(
        source: &CetraSource,
        spec: &ScanSpec,
        ctx: &ExecContext,
    ) -> Result<Vec<Batch>, QueryError> {
        let streams = source.open_partitions(spec, ctx)?;
        let cancel = ctx.eval.cancel.clone();
        let pool = Arc::clone(&ctx.pool);
        let tasks: Vec<_> = streams
            .into_iter()
            .map(|mut s| {
                let c = cancel.clone();
                let p = Arc::clone(&pool);
                move |_idx| {
                    let mut out = Vec::new();
                    let mut res = p.register("test_drain", false);
                    loop {
                        res.free();
                        match s.next_batch(&c, Some(&mut res))? {
                            Some(b) => out.push(b),
                            None => break,
                        }
                    }
                    res.free();
                    Ok(out)
                }
            })
            .collect();
        let parts = ctx.workers.run_scoped(&cancel, tasks)?;
        Ok(parts.into_iter().flatten().collect())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn map_projections_lattice_respects_full_keys_and_filter_merge() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.metadata.insert("env".to_owned(), "prod".to_owned());
        s1.metadata.insert("team".to_owned(), "core".to_owned());
        s1.metadata.insert("extra".to_owned(), "keep".to_owned());
        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.metadata.insert("env".to_owned(), "dev".to_owned());
        s2.metadata.insert("team".to_owned(), "ml".to_owned());
        let batch = span_rows(&[s1, s2]);
        let file = put_statam_file(&store, FileTable::Spans, 1, day(5), &batch).await;

        let schema = FileTable::Spans.column_schema();
        let meta_idx = schema.index_of(spans::METADATA).unwrap();
        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let queue = Arc::new(VerifyQueue::default());
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            cache,
            Suspects::new(queue),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // Case 1: MapProjection::Keys({"env"}) + filter on metadata['team'] = 'core' -> merges both keys!
        let filter = Expr::Binary {
            left: Box::new(Expr::MapIndex {
                map: Box::new(Expr::Column {
                    index: meta_idx,
                    name: spans::METADATA.to_owned(),
                    data_type: DataType::MapUtf8,
                }),
                key: Box::new(Expr::Literal(ScalarValue::Utf8("team".to_owned()))),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(ScalarValue::Utf8("core".to_owned()))),
            data_type: DataType::Bool,
        };
        let mut mp = BTreeMap::new();
        mp.insert(
            spans::METADATA.to_owned(),
            MapProjection::Keys(BTreeSet::from(["env".to_owned()])),
        );
        let spec = ScanSpec {
            projection: Some(vec![meta_idx]),
            map_projections: mp,
            filters: vec![filter],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec, &ctx).unwrap();
        let total: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(total, 1, "filter on metadata['team'] must find s1");

        // Case 2: MapProjection::KeysOnly must NOT emit `map_keys` (must preserve all keys).
        let mut mp_keys_only = BTreeMap::new();
        mp_keys_only.insert(spans::METADATA.to_owned(), MapProjection::KeysOnly);
        let spec_keys_only = ScanSpec {
            projection: Some(vec![meta_idx]),
            map_projections: mp_keys_only,
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_keys_only, &ctx).unwrap();
        let rows: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(rows, 2);
        // Verify `extra` key is still present on s1 (not pruned away).
        let combined = Batch::concat(
            Arc::new(schema.project(&[meta_idx]).unwrap()),
            &batches.iter().collect::<Vec<_>>(),
            None,
        )
        .unwrap();
        let ScalarValue::MapUtf8(entries) = combined.column(0).unwrap().get_scalar(0).unwrap()
        else {
            panic!("expected MapUtf8");
        };
        assert_eq!(entries.len(), 3, "KeysOnly must retain all 3 map keys");

        // Case 3: Projected MapUtf8 absent from `spec.map_projections` + filter on `metadata['env']`:
        // Must treat output column as `Full` (so all 3 keys survive in output!).
        let env_filter = Expr::Binary {
            left: Box::new(Expr::MapIndex {
                map: Box::new(Expr::Column {
                    index: meta_idx,
                    name: spans::METADATA.to_owned(),
                    data_type: DataType::MapUtf8,
                }),
                key: Box::new(Expr::Literal(ScalarValue::Utf8("env".to_owned()))),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(ScalarValue::Utf8("prod".to_owned()))),
            data_type: DataType::Bool,
        };
        let spec_full = ScanSpec {
            projection: Some(vec![meta_idx]),
            filters: vec![env_filter],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_full, &ctx).unwrap();
        let combined = Batch::concat(
            Arc::new(schema.project(&[meta_idx]).unwrap()),
            &batches.iter().collect::<Vec<_>>(),
            None,
        )
        .unwrap();
        assert_eq!(combined.num_rows(), 1);
        let ScalarValue::MapUtf8(entries) = combined.column(0).unwrap().get_scalar(0).unwrap()
        else {
            panic!("expected MapUtf8");
        };
        assert_eq!(
            entries.len(),
            3,
            "absent from map_projections means Full even with map_key filter"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cnf_substrings_push_single_disjunct_and_preserve_or_disjuncts() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.input = Some("alpha ".repeat(200));
        s1.output = Some("none".to_owned());
        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.input = Some("none".to_owned());
        s2.output = Some("beta ".repeat(200));
        let mut s3 = span_row(3, 0, ns(5, 30), ns(5, 31));
        s3.input = Some("gamma".to_owned());
        s3.output = Some("delta".to_owned());
        let batch = span_rows(&[s1, s2, s3]);
        let file = put_l1_spans_with_pack(&store, day(5), &batch).await;
        assert!(
            file.pack.is_some(),
            "L1 spans with >1KB payloads creates sibling .ctpk"
        );

        let schema = FileTable::Spans.column_schema();
        let in_idx = schema.index_of(spans::INPUT).unwrap();
        let out_idx = schema.index_of(spans::OUTPUT).unwrap();
        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            Arc::clone(&cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // Multi-disjunct OR: (input ILIKE '%alpha%' OR output ILIKE '%beta%').
        // Must return BOTH s1 and s2 (never flattened into AND!).
        let or_expr = Expr::Binary {
            left: Box::new(Expr::Call {
                func: ScalarFn::Contains,
                args: vec![
                    Expr::Column {
                        index: in_idx,
                        name: spans::INPUT.to_owned(),
                        data_type: DataType::Utf8,
                    },
                    Expr::Literal(ScalarValue::Utf8("alpha".to_owned())),
                ],
                data_type: DataType::Bool,
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Call {
                func: ScalarFn::Contains,
                args: vec![
                    Expr::Column {
                        index: out_idx,
                        name: spans::OUTPUT.to_owned(),
                        data_type: DataType::Utf8,
                    },
                    Expr::Literal(ScalarValue::Utf8("beta".to_owned())),
                ],
                data_type: DataType::Bool,
            }),
            data_type: DataType::Bool,
        };
        let spec_or = ScanSpec {
            projection: Some(vec![in_idx, out_idx]),
            filters: vec![or_expr],
            substrings: vec![vec![
                SubstringHint {
                    column: spans::INPUT.to_owned(),
                    needle: "alpha".to_owned(),
                    case_insensitive: true,
                },
                SubstringHint {
                    column: spans::OUTPUT.to_owned(),
                    needle: "beta".to_owned(),
                    case_insensitive: true,
                },
            ]],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_or, &ctx).unwrap();
        let count: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(count, 2, "OR substring clause must return both s1 and s2");
        assert!(cache.bytes() > 0, "both .cetra meta and .ctpk toc cached");

        // Second query hits cache for both .cetra and .ctpk!
        let hits_before = cache.hits();
        let spec_single = ScanSpec {
            projection: Some(vec![in_idx]),
            substrings: vec![vec![SubstringHint {
                column: spans::INPUT.to_owned(),
                needle: "alpha".to_owned(),
                case_insensitive: false,
            }]],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_single, &ctx).unwrap();
        let count: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(count, 1);
        assert!(
            cache.hits() >= hits_before + 2,
            "expected CetraFileMeta + PackToc cache hits"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sort_desc_hint_and_around_ns_and_zero_col_count() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let tb1 = trace_batch(&[
            span_row(1, 0, ns(1, 10), ns(1, 11)),
            span_row(2, 0, ns(1, 20), ns(1, 21)),
            span_row(3, 0, ns(1, 30), ns(1, 31)),
        ]);
        let tb2 = trace_batch(&[span_row(4, 0, ns(10, 10), ns(10, 11))]);
        let f1 = put_statam_file(&store, FileTable::Traces, 1, day(1), &tb1).await;
        let f2 = put_statam_file(&store, FileTable::Traces, 1, day(10), &tb2).await;

        let schema = FileTable::Traces.column_schema();
        let start_idx = schema.index_of(traces::START_TIME).unwrap();
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Traces,
            Arc::clone(&schema),
            vec![f1, f2],
            Arc::from([]),
            Arc::new(MetadataCache::new(1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // 0-column count scan.
        let count_spec = ScanSpec {
            projection: Some(vec![]),
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &count_spec, &ctx).unwrap();
        let total: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(total, 4);
        assert_eq!(batches[0].schema().len(), 0);

        // `around_ns` prunes day(10) when looking up trace 1 around day(1).
        let tid1 = *span_row(1, 0, 0, 0).trace_id.as_bytes();
        let around_spec = ScanSpec {
            projection: Some(vec![start_idx]),
            time_range: TimeRangeHint {
                min_ns: None,
                max_ns: None,
                around_ns: Some(ns(1, 15)),
            },
            id_lookups: vec![IdLookupHint::Fixed16 {
                column: traces::TRACE_ID.to_owned(),
                values: vec![tid1],
            }],
            ..ScanSpec::default()
        };
        let kept = source.prune_files(&around_spec);
        assert_eq!(kept.len(), 1, "around_ns must prune day(10) file");
        let batches = drain_source(&source, &around_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 1);

        // `sort_desc_hint` on Scores with `created_at DESC LIMIT 1`.
        let scores_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let sb = score_rows(&[
            score_row(1, 1, ns(5, 10), ns(5, 10), ns(5, 10), false, "a"),
            score_row(2, 1, ns(5, 20), ns(5, 20), ns(5, 20), false, "b"),
            score_row(3, 1, ns(5, 30), ns(5, 30), ns(5, 30), false, "c"),
        ]);
        let sf = put_statam_file(&scores_store, FileTable::Scores, 1, day(5), &sb).await;
        let sc_schema = FileTable::Scores.column_schema();
        let sc_created = sc_schema.index_of(scores::CREATED_AT).unwrap();
        let sc_source = CetraSource::new(
            StorageIo::from_store(scores_store),
            FileTable::Scores,
            Arc::clone(&sc_schema),
            vec![sf],
            Arc::from([]),
            Arc::new(MetadataCache::new(1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let desc_spec = ScanSpec {
            projection: Some(vec![sc_created]),
            sort_hints: vec![SortHint {
                column: scores::CREATED_AT.to_owned(),
                descending: true,
            }],
            limit: Some(1),
            ..ScanSpec::default()
        };
        let batches = drain_source(&sc_source, &desc_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 1);
        let active = batches[0]
            .selection()
            .to_indices(batches[0].raw_len())
            .unwrap();
        let ScalarValue::TimestampNs { value, .. } = batches[0]
            .column(0)
            .unwrap()
            .get_scalar(active[0] as usize)
            .unwrap()
        else {
            panic!("expected TimestampNs");
        };
        assert_eq!(value, ns(5, 30), "sort_desc_hint must return newest row");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oom_rollback_cancellation_and_corrupt_suspect_reporting() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        let batch = span_rows(&[
            span_row(1, 0, ns(5, 10), ns(5, 11)),
            span_row(2, 0, ns(5, 20), ns(5, 21)),
        ]);
        let file = put_statam_file(&inner, FileTable::Spans, 0, day(5), &batch).await;
        let schema = FileTable::Spans.column_schema();

        // 1. Reservation OOM rolls back cleanly.
        let source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&inner)),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let tiny_ctx = make_exec_ctx(16, CancelToken::new());
        let err = drain_source(&source, &ScanSpec::default(), &tiny_ctx).unwrap_err();
        assert!(matches!(err, QueryError::TooLarge), "got {err:?}");
        assert_eq!(
            tiny_ctx.pool.reserved(),
            0,
            "pool must roll back to 0 on OOM"
        );

        // 2. CancelToken mid-slow-S3-GET cancels immediately without hanging.
        chaos.push(Call::Get, Fault::Delay(Duration::from_secs(30)));
        let cancel = CancelToken::new();
        let cancel_source = CetraSource::new(
            StorageIo::from_store(chaos.clone() as Arc<dyn ObjectStore>),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let cancel_ctx = make_exec_ctx(64 * 1024 * 1024, cancel.clone());
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_trigger.cancel();
        });
        let started = std::time::Instant::now();
        let res = tokio::task::spawn_blocking(move || {
            drain_source(&cancel_source, &ScanSpec::default(), &cancel_ctx)
        })
        .await
        .unwrap();
        assert!(
            matches!(res, Err(QueryError::Cancelled)),
            "expected Cancelled, got {res:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancellation must abort delayed GET promptly"
        );

        // 3. Corrupt file reports suspect; transient store error does NOT report suspect.
        let corrupt_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut corrupt_file = (*file).clone();
        corrupt_file.id = FileId(Uuid::now_v7());
        corrupt_store
            .put(
                &ObjectPath::from(corrupt_file.path.as_str()),
                PutPayload::from(Bytes::from_static(b"not a valid statam file at all!!")),
            )
            .await
            .unwrap();
        corrupt_file.size = 32;
        let queue = Arc::new(VerifyQueue::default());
        let bad_source = CetraSource::new(
            StorageIo::from_store(corrupt_store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::new(corrupt_file.clone())],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::clone(&queue)),
            tokio::runtime::Handle::current(),
        );
        let ok_ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        let err = drain_source(&bad_source, &ScanSpec::default(), &ok_ctx).unwrap_err();
        assert!(matches!(err, QueryError::CorruptData(_)), "got {err:?}");
        assert_eq!(queue.take(10), vec![corrupt_file.id]);

        // Transient store error returns StorageIo and does NOT report suspect.
        let transient_chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        transient_chaos.push(
            Call::Get,
            Fault::Before(crate::test_support::Status::Internal),
        );
        let transient_queue = Arc::new(VerifyQueue::default());
        let transient_source = CetraSource::new(
            StorageIo::from_store(transient_chaos as Arc<dyn ObjectStore>),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::clone(&transient_queue)),
            tokio::runtime::Handle::current(),
        );
        let transient_ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        let err =
            drain_source(&transient_source, &ScanSpec::default(), &transient_ctx).unwrap_err();
        assert!(
            matches!(err, QueryError::StorageIo(_)),
            "expected StorageIo, got {err:?}"
        );
        assert!(
            transient_queue.take(10).is_empty(),
            "transient store error must not report suspect"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn schema_evolution_fills_missing_nullable_column_with_null() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.name = "first-span".to_owned();
        s1.metadata.insert("env".to_owned(), "prod".to_owned());
        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.name = "second-span".to_owned();
        s2.metadata.insert("env".to_owned(), "dev".to_owned());
        let batch = span_rows(&[s1, s2]);
        // File is written with the base spans schema (subset of the evolved schema below).
        let file = put_statam_file(&store, FileTable::Spans, 1, day(5), &batch).await;

        // Evolved schema inserts a new nullable Utf8 column at index 0 (shifting all
        // subsequent column indices) and appends another nullable Utf8 column at the end.
        let mut evolved_fields = vec![Field::new("evolved_prefix", DataType::Utf8, true)];
        evolved_fields.extend(FileTable::Spans.column_schema().fields().iter().cloned());
        evolved_fields.push(Field::new("evolved_suffix", DataType::Utf8, true));
        let evolved_schema = Schema::try_new_arc(evolved_fields).unwrap();
        let prefix_idx = evolved_schema.index_of("evolved_prefix").unwrap();
        let suffix_idx = evolved_schema.index_of("evolved_suffix").unwrap();
        let name_idx = evolved_schema.index_of(spans::NAME).unwrap();
        let meta_idx = evolved_schema.index_of(spans::METADATA).unwrap();

        let queue = Arc::new(VerifyQueue::default());
        let source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&store)),
            FileTable::Spans,
            Arc::clone(&evolved_schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::new(MetadataCache::new(1024 * 1024)),
            Suspects::new(Arc::clone(&queue)),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // 1. Projected missing nullable columns + shifted present column + map_keys projection.
        let mut mp = BTreeMap::new();
        mp.insert(
            spans::METADATA.to_owned(),
            MapProjection::Keys(BTreeSet::from(["env".to_owned()])),
        );
        let proj_spec = ScanSpec {
            projection: Some(vec![prefix_idx, name_idx, meta_idx, suffix_idx]),
            map_projections: mp,
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &proj_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 2);
        for b in &batches {
            assert!(matches!(
                b.column(0).unwrap(),
                Column::Const {
                    value: ScalarValue::Null(DataType::Utf8),
                    ..
                }
            ));
            assert!(matches!(
                b.column(3).unwrap(),
                Column::Const {
                    value: ScalarValue::Null(DataType::Utf8),
                    ..
                }
            ));
        }
        let combined = Batch::concat(
            Arc::new(
                evolved_schema
                    .project(&[prefix_idx, name_idx, meta_idx, suffix_idx])
                    .unwrap(),
            ),
            &batches.iter().collect::<Vec<_>>(),
            None,
        )
        .unwrap();
        assert_eq!(
            combined.column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Utf8("first-span".to_owned())
        );
        assert_eq!(
            combined.column(1).unwrap().get_scalar(1).unwrap(),
            ScalarValue::Utf8("second-span".to_owned())
        );
        assert!(queue.take(10).is_empty(), "zero suspects expected");

        // 2. Filter `evolved_suffix IS NULL` returns all rows with Const(Null).
        let is_null_spec = ScanSpec {
            projection: Some(vec![suffix_idx]),
            filters: vec![Expr::Unary {
                op: UnaryOp::IsNull,
                expr: Box::new(Expr::Column {
                    index: suffix_idx,
                    name: "evolved_suffix".to_owned(),
                    data_type: DataType::Utf8,
                }),
                data_type: DataType::Bool,
            }],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &is_null_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 2);
        assert!(matches!(
            batches[0].column(0).unwrap(),
            Column::Const {
                value: ScalarValue::Null(DataType::Utf8),
                ..
            }
        ));
        assert!(queue.take(10).is_empty(), "zero suspects expected");

        // 3. Filter `evolved_suffix = 'x'` short-circuits to 0 rows without error or suspect.
        let eq_spec = ScanSpec {
            projection: Some(vec![name_idx, suffix_idx]),
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: suffix_idx,
                    name: "evolved_suffix".to_owned(),
                    data_type: DataType::Utf8,
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::Utf8("x".to_owned()))),
                data_type: DataType::Bool,
            }],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &eq_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 0);
        assert!(queue.take(10).is_empty(), "zero suspects expected");

        // 4. Single-disjunct `SubstringHint` on missing nullable column short-circuits to 0 rows
        // (never hits `SchemaMismatch`).
        let sub_spec = ScanSpec {
            projection: Some(vec![name_idx]),
            substrings: vec![vec![SubstringHint {
                column: "evolved_suffix".to_owned(),
                needle: "needle".to_owned(),
                case_insensitive: true,
            }]],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &sub_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 0);
        assert!(queue.take(10).is_empty(), "zero suspects expected");

        // 5. `IdLookupHint` on missing nullable column short-circuits to 0 rows without error.
        let id_spec = ScanSpec {
            projection: Some(vec![name_idx]),
            id_lookups: vec![IdLookupHint::Utf8 {
                column: "evolved_suffix".to_owned(),
                values: vec!["x".to_owned()],
            }],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &id_spec, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 0);
        assert!(queue.take(10).is_empty(), "zero suspects expected");

        // 6. Missing non-nullable column reports corrupt and enqueues suspect.
        let mut bad_fields = FileTable::Spans.column_schema().fields().to_vec();
        bad_fields.push(Field::new("required_missing", DataType::Utf8, false));
        let bad_schema = Schema::try_new_arc(bad_fields).unwrap();
        let bad_queue = Arc::new(VerifyQueue::default());
        let bad_source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            bad_schema,
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::clone(&bad_queue)),
            tokio::runtime::Handle::current(),
        );
        let err = drain_source(&bad_source, &ScanSpec::default(), &ctx).unwrap_err();
        assert!(matches!(err, QueryError::CorruptData(_)), "got {err:?}");
        assert_eq!(bad_queue.take(10), vec![file.id]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn four_way_or_ui_substring_search_and_non_ascii_ilike_residual_safety() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.name = "ui-TargetName-span".to_owned();
        s1.input = None;
        s1.output = None;
        s1.system_instructions = None;

        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.name = "other".to_owned();
        s2.input = Some(format!("{}targetname{}", "x".repeat(1200), "y".repeat(200)));

        let mut s3 = span_row(3, 0, ns(5, 30), ns(5, 31));
        s3.name = "other".to_owned();
        s3.output = Some(format!("{}TARGETNAME{}", "z".repeat(1200), "w".repeat(200)));

        let mut s4 = span_row(4, 0, ns(5, 40), ns(5, 41));
        s4.name = "other".to_owned();
        s4.system_instructions = Some(format!("{}TaRgEtNaMe{}", "q".repeat(1200), "r".repeat(200)));

        let mut s5 = span_row(5, 0, ns(5, 50), ns(5, 51));
        s5.name = "song-of-ascii".to_owned();
        s5.input = Some("no match here".to_owned());

        let mut s6 = span_row(6, 0, ns(5, 60), ns(5, 61));
        s6.name = "completely-unrelated".to_owned();
        s6.input = None;

        let batch = span_rows(&[s1, s2, s3, s4, s5, s6]);
        let file = put_l1_spans_with_pack(&store, day(5), &batch).await;
        assert!(file.pack.is_some());

        let schema = FileTable::Spans.column_schema();
        let name_idx = schema.index_of(spans::NAME).unwrap();
        let in_idx = schema.index_of(spans::INPUT).unwrap();
        let out_idx = schema.index_of(spans::OUTPUT).unwrap();
        let sys_idx = schema.index_of(spans::SYSTEM_INSTRUCTIONS).unwrap();
        let trace_idx = schema.index_of(spans::TRACE_ID).unwrap();

        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // 1. 4-way UI OR search: `name ILIKE '%targetname%' OR input ILIKE '%targetname%' OR
        //    output ILIKE '%targetname%' OR system_instructions ILIKE '%targetname%'`.
        let mk_ilike = |idx: usize, col: &str, needle: &str| Expr::Like {
            expr: Box::new(Expr::Column {
                index: idx,
                name: col.to_owned(),
                data_type: DataType::Utf8,
            }),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8(format!("%{needle}%")))),
            escape: Some('\\'),
            case_insensitive: true,
            negated: false,
        };
        let four_way_or = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(mk_ilike(name_idx, spans::NAME, "targetname")),
                op: BinaryOp::Or,
                right: Box::new(mk_ilike(in_idx, spans::INPUT, "targetname")),
                data_type: DataType::Bool,
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(mk_ilike(out_idx, spans::OUTPUT, "targetname")),
                op: BinaryOp::Or,
                right: Box::new(mk_ilike(sys_idx, spans::SYSTEM_INSTRUCTIONS, "targetname")),
                data_type: DataType::Bool,
            }),
            data_type: DataType::Bool,
        };
        let spec_4way = ScanSpec {
            projection: Some(vec![trace_idx]),
            filters: vec![four_way_or],
            substrings: vec![vec![
                SubstringHint {
                    column: spans::NAME.to_owned(),
                    needle: "targetname".to_owned(),
                    case_insensitive: true,
                },
                SubstringHint {
                    column: spans::INPUT.to_owned(),
                    needle: "targetname".to_owned(),
                    case_insensitive: true,
                },
                SubstringHint {
                    column: spans::OUTPUT.to_owned(),
                    needle: "targetname".to_owned(),
                    case_insensitive: true,
                },
                SubstringHint {
                    column: spans::SYSTEM_INSTRUCTIONS.to_owned(),
                    needle: "targetname".to_owned(),
                    case_insensitive: true,
                },
            ]],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_4way, &ctx).unwrap();
        assert_eq!(
            batches.iter().map(Batch::num_rows).sum::<usize>(),
            4,
            "4-way OR must match s1..s4 across name, input, output, system_instructions"
        );

        // 2. Non-ASCII ILIKE needle `"ſ"` (U+017F Latin small letter long s):
        //    `cetra-query`'s `regex (?i)` folds `"ſ"` <-> `"s"`, so `"song-of-ascii"` MUST match!
        //    Because Statam keeps non-ASCII ILIKE in residual (never exact-pushed), zero false negatives.
        let non_ascii_filter = mk_ilike(name_idx, spans::NAME, "\u{017f}ong");
        let spec_non_ascii = ScanSpec {
            projection: Some(vec![name_idx]),
            filters: vec![non_ascii_filter],
            substrings: vec![vec![SubstringHint {
                column: spans::NAME.to_owned(),
                needle: "\u{017f}ong".to_owned(),
                case_insensitive: true,
            }]],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_non_ascii, &ctx).unwrap();
        assert_eq!(
            batches.iter().map(Batch::num_rows).sum::<usize>(),
            1,
            "non-ASCII ILIKE must stay in residual and match 'song-of-ascii'"
        );
    }

    #[test]
    fn sound_ilike_prefilter_needle_handles_ascii_safe_unicode_and_anomalies() {
        assert_eq!(
            sound_ilike_prefilter_needle("photosynthesis"),
            Some("photosynthesis")
        );
        assert_eq!(
            sound_ilike_prefilter_needle("programación"),
            Some("programación")
        );
        assert_eq!(sound_ilike_prefilter_needle("人工智能"), Some("人工智能"));
        assert_eq!(sound_ilike_prefilter_needle("français"), Some("françai"));
        assert_eq!(sound_ilike_prefilter_needle("привет"), Some("привет"));
        assert_eq!(sound_ilike_prefilter_needle("s"), Some("s"));
        assert_eq!(sound_ilike_prefilter_needle("\u{017f}"), None);
        assert_eq!(sound_ilike_prefilter_needle(""), None);
        assert_eq!(sound_ilike_prefilter_needle("a\u{017f}"), None);
        assert_eq!(sound_ilike_prefilter_needle("ab\u{017f}"), Some("ab"));
        // Equal-length tie-breaker: prefer candidate with an ASCII >= 3-byte run.
        assert_eq!(sound_ilike_prefilter_needle("éasabc"), Some("abc"));
        // Equal-length tie-breaker when both have ASCII >= 3-byte runs: prefer first seen.
        assert_eq!(sound_ilike_prefilter_needle("abc\u{017f}def"), Some("abc"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_ascii_ilike_pushdown_has_zero_false_negatives_and_matches_residual() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let values = [
            "programación",
            "PROGRAMACIÓN",
            "français",
            "fran\u{00e7}ai\u{017f}", // "françaiſ" (long s U+017F)
            "привет",
            "\u{043f}\u{0440}\u{0438}\u{1c80}\u{0435}\u{1c84}", // "приᲀеᲄ" (Cyrillic 'р' U+0440)
            "人工智能",
            "\u{0130}zmir", // "İzmir"
            "i\u{0307}zmir",
            "unrelated-row",
        ];
        let rows: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(i, val)| {
                let mut s = span_row(
                    (i + 1) as u16,
                    0,
                    ns(5, 10 + i as i64),
                    ns(5, 11 + i as i64),
                );
                s.name = (*val).to_owned();
                s.input = Some(format!("{} {val} {}", "x".repeat(700), "y".repeat(700)));
                s
            })
            .collect();
        let batch = span_rows(&rows);
        let file = put_l1_spans_with_pack(&store, day(5), &batch).await;
        assert!(file.pack.is_some());

        let schema = FileTable::Spans.column_schema();
        let name_idx = schema.index_of(spans::NAME).unwrap();
        let in_idx = schema.index_of(spans::INPUT).unwrap();

        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        let collect_names = |batches: Vec<Batch>| -> Vec<String> {
            let mut out = Vec::new();
            for b in batches {
                let idxs = b.selection().to_indices(b.raw_len()).unwrap();
                for r in idxs {
                    let ScalarValue::Utf8(s) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected Utf8 name column");
                    };
                    out.push(s);
                }
            }
            out.sort();
            out
        };

        let mk_ilike = |idx: usize, col: &str, needle: &str| Expr::Like {
            expr: Box::new(Expr::Column {
                index: idx,
                name: col.to_owned(),
                data_type: DataType::Utf8,
            }),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8(format!("%{needle}%")))),
            escape: Some('\\'),
            case_insensitive: true,
            negated: false,
        };

        let needles = [
            "programación",
            "PROGRAMACIÓN",
            "français",
            "fran\u{00e7}ai\u{017f}",
            "привет",
            "\u{043f}\u{0440}\u{0438}\u{1c80}\u{0435}\u{1c84}",
            "人工智能",
            "\u{0130}zmir",
            "\u{017f}",
            "不存在的测试查询词",
        ];

        for (col_idx, col_name) in [(name_idx, spans::NAME), (in_idx, spans::INPUT)] {
            for needle in needles {
                let filter = mk_ilike(col_idx, col_name, needle);
                let pushed_spec = ScanSpec {
                    projection: Some(vec![name_idx]),
                    filters: vec![filter.clone()],
                    substrings: vec![vec![SubstringHint {
                        column: col_name.to_owned(),
                        needle: needle.to_owned(),
                        case_insensitive: true,
                    }]],
                    ..ScanSpec::default()
                };
                let unpushed_spec = ScanSpec {
                    projection: Some(vec![name_idx]),
                    filters: vec![filter],
                    substrings: Vec::new(),
                    ..ScanSpec::default()
                };

                let pushed = collect_names(drain_source(&source, &pushed_spec, &ctx).unwrap());
                let unpushed = collect_names(drain_source(&source, &unpushed_spec, &ctx).unwrap());
                assert_eq!(
                    pushed, unpushed,
                    "parity mismatch for column `{col_name}` and needle `{needle}`"
                );

                // Verify specific cross-folding cases directly.
                match needle {
                    "français" | "fran\u{00e7}ai\u{017f}" => assert_eq!(
                        pushed,
                        vec!["français".to_owned(), "fran\u{00e7}ai\u{017f}".to_owned()],
                        "français/françaiſ must match each other on `{col_name}`"
                    ),
                    "привет" | "\u{043f}\u{0440}\u{0438}\u{1c80}\u{0435}\u{1c84}" => {
                        assert_eq!(
                            pushed,
                            vec![
                                "привет".to_owned(),
                                "\u{043f}\u{0440}\u{0438}\u{1c80}\u{0435}\u{1c84}".to_owned(),
                            ],
                            "привет/приᲀеᲄ must match each other on `{col_name}`"
                        );
                    }
                    "\u{0130}zmir" => assert_eq!(
                        pushed,
                        vec!["\u{0130}zmir".to_owned()],
                        "İzmir must match İzmir only (residual filters out i\\u0307zmir)"
                    ),
                    "programación" | "PROGRAMACIÓN" => assert_eq!(
                        pushed,
                        vec!["PROGRAMACIÓN".to_owned(), "programación".to_owned()]
                    ),
                    "人工智能" => assert_eq!(pushed, vec!["人工智能".to_owned()]),
                    "\u{017f}" => assert_eq!(
                        pushed,
                        vec!["français".to_owned(), "fran\u{00e7}ai\u{017f}".to_owned()]
                    ),
                    "不存在的测试查询词" => assert!(pushed.is_empty()),
                    _ => unreachable!(),
                }

                // Verify CompiledScanSpec pushes sound prefilters and skips only `"ſ"`.
                let compiled = CompiledScanSpec::compile(
                    FileTable::Spans,
                    &schema,
                    Arc::clone(&schema),
                    &pushed_spec,
                    false,
                )
                .unwrap();
                if let Some(expected_sub) = sound_ilike_prefilter_needle(needle) {
                    assert_eq!(compiled.substrings.len(), 1);
                    assert_eq!(compiled.substrings[0][0].needle, expected_sub.as_bytes());
                    assert!(!compiled.has_unpushed_substrings);
                } else {
                    assert!(compiled.substrings.is_empty());
                    assert!(compiled.has_unpushed_substrings);
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn differential_filter_parity_3vl_prefix_external_payload_and_filtered_limit() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut rows = Vec::new();
        for i in 0..12_u16 {
            let mut s = span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i)));
            s.name = match i % 4 {
                0 => "foo%bar_baz".to_owned(),
                1 => "fooXbar_baz".to_owned(),
                2 => "prefix_alpha".to_owned(),
                _ => "other_name".to_owned(),
            };
            s.environment = match i % 3 {
                0 => Some("prod".to_owned()),
                1 => Some("staging".to_owned()),
                _ => None,
            };
            s.total_tokens = match i {
                0 => None,
                1 => Some(1),
                2 => Some(5),
                3 => Some(10),
                4 => Some(15),
                5 => Some(20),
                _ => Some(i64::from(i) * 3),
            };
            s.status = if i % 5 == 0 {
                cetra_core::enums::SpanStatus::Error
            } else {
                cetra_core::enums::SpanStatus::Ok
            };
            // ExternalPayload column with >1KB payloads so it spills into `.ctpk`.
            s.input = match i {
                1 | 7 => Some(format!("exact_payload_{}", "p".repeat(1200))),
                2 => None,
                _ => Some(format!("other_payload_{i}_{}", "q".repeat(1200))),
            };
            rows.push(s);
        }
        let batch = span_rows(&rows);
        let file = put_l1_spans_with_pack(&store, day(5), &batch).await;
        assert!(file.pack.is_some());

        let schema = FileTable::Spans.column_schema();
        let name_idx = schema.index_of(spans::NAME).unwrap();
        let env_idx = schema.index_of(spans::ENVIRONMENT).unwrap();
        let tok_idx = schema.index_of(spans::TOTAL_TOKENS).unwrap();
        let status_idx = schema.index_of(spans::STATUS).unwrap();
        let in_idx = schema.index_of(spans::INPUT).unwrap();
        let start_idx = schema.index_of(spans::START_TIME).unwrap();

        let col = |idx: usize| {
            let f = &schema.fields()[idx];
            Expr::Column {
                index: idx,
                name: f.name.clone(),
                data_type: f.data_type.clone(),
            }
        };
        let exact_payload = format!("exact_payload_{}", "p".repeat(1200));

        let test_exprs: Vec<(&str, Expr)> = vec![
            (
                "NOT (a AND b) 3VL with NULLs",
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(Expr::Binary {
                        left: Box::new(Expr::Binary {
                            left: Box::new(col(env_idx)),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(ScalarValue::Utf8("prod".to_owned()))),
                            data_type: DataType::Bool,
                        }),
                        op: BinaryOp::And,
                        right: Box::new(Expr::Binary {
                            left: Box::new(col(tok_idx)),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(ScalarValue::I64(5))),
                            data_type: DataType::Bool,
                        }),
                        data_type: DataType::Bool,
                    }),
                    data_type: DataType::Bool,
                },
            ),
            (
                "NOT (a OR b) 3VL with NULLs",
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(Expr::Binary {
                        left: Box::new(Expr::Binary {
                            left: Box::new(col(env_idx)),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(ScalarValue::Utf8("prod".to_owned()))),
                            data_type: DataType::Bool,
                        }),
                        op: BinaryOp::Or,
                        right: Box::new(Expr::Binary {
                            left: Box::new(col(tok_idx)),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(ScalarValue::I64(1))),
                            data_type: DataType::Bool,
                        }),
                        data_type: DataType::Bool,
                    }),
                    data_type: DataType::Bool,
                },
            ),
            (
                "IN (1, NULL)",
                Expr::InList {
                    expr: Box::new(col(tok_idx)),
                    list: vec![
                        Expr::Literal(ScalarValue::I64(1)),
                        Expr::Literal(ScalarValue::Null(DataType::I64)),
                    ],
                    negated: false,
                    redacted: false,
                },
            ),
            (
                "NOT IN (1, NULL) -> always empty",
                Expr::InList {
                    expr: Box::new(col(tok_idx)),
                    list: vec![
                        Expr::Literal(ScalarValue::I64(1)),
                        Expr::Literal(ScalarValue::Null(DataType::I64)),
                    ],
                    negated: true,
                    redacted: false,
                },
            ),
            (
                "NOT BETWEEN 10 AND NULL",
                Expr::Between {
                    expr: Box::new(col(tok_idx)),
                    low: Box::new(Expr::Literal(ScalarValue::I64(10))),
                    high: Box::new(Expr::Literal(ScalarValue::Null(DataType::I64))),
                    negated: true,
                },
            ),
            (
                "NOT BETWEEN 10 AND 5 (inverted bounds)",
                Expr::Between {
                    expr: Box::new(col(tok_idx)),
                    low: Box::new(Expr::Literal(ScalarValue::I64(10))),
                    high: Box::new(Expr::Literal(ScalarValue::I64(5))),
                    negated: true,
                },
            ),
            (
                "LIKE escaped prefix 'foo\\%bar%' ESCAPE '\\'",
                Expr::Like {
                    expr: Box::new(col(name_idx)),
                    pattern: Box::new(Expr::Literal(ScalarValue::Utf8("foo\\%bar%".to_owned()))),
                    escape: Some('\\'),
                    case_insensitive: false,
                    negated: false,
                },
            ),
            (
                "ExternalPayload Eq never dropped",
                Expr::Binary {
                    left: Box::new(col(in_idx)),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Literal(ScalarValue::Utf8(exact_payload.clone()))),
                    data_type: DataType::Bool,
                },
            ),
            (
                "Or(status='error', ExternalPayload Eq) never dropped",
                Expr::Binary {
                    left: Box::new(Expr::Binary {
                        left: Box::new(col(status_idx)),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(ScalarValue::Utf8("error".to_owned()))),
                        data_type: DataType::Bool,
                    }),
                    op: BinaryOp::Or,
                    right: Box::new(Expr::Binary {
                        left: Box::new(col(in_idx)),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(ScalarValue::Utf8(exact_payload))),
                        data_type: DataType::Bool,
                    }),
                    data_type: DataType::Bool,
                },
            ),
        ];

        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        let eval_ctx = EvalContext::new(0, CancelToken::new());

        for (label, expr) in test_exprs {
            // Oracle: unpushed `cetra_query::eval_filter` directly on the full batch.
            let mask = cetra_query::eval_filter(&expr, &batch, &eval_ctx, None).unwrap();
            let mut expected_starts: Vec<i64> = mask
                .iter_ones()
                .map(|r| {
                    let ScalarValue::TimestampNs { value, .. } =
                        batch.column(start_idx).unwrap().get_scalar(r).unwrap()
                    else {
                        panic!("expected TimestampNs");
                    };
                    value
                })
                .collect();
            expected_starts.sort_unstable();

            let spec = ScanSpec {
                projection: Some(vec![start_idx]),
                filters: vec![expr],
                ..ScanSpec::default()
            };
            let got_batches = drain_source(&source, &spec, &ctx).unwrap();
            let mut got_starts = Vec::new();
            for b in got_batches {
                let idxs = b.selection().to_indices(b.raw_len()).unwrap();
                for r in idxs {
                    let ScalarValue::TimestampNs { value, .. } =
                        b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected TimestampNs");
                    };
                    got_starts.push(value);
                }
            }
            got_starts.sort_unstable();
            assert_eq!(got_starts, expected_starts, "parity mismatch for: {label}");
        }

        // Filtered `LIMIT` unlocked when exact-pushed (`environment = 'prod' LIMIT 2`).
        let limited_spec = ScanSpec {
            projection: Some(vec![env_idx]),
            filters: vec![Expr::Binary {
                left: Box::new(col(env_idx)),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::Utf8("prod".to_owned()))),
                data_type: DataType::Bool,
            }],
            limit: Some(2),
            ..ScanSpec::default()
        };
        let limited = drain_source(&source, &limited_spec, &ctx).unwrap();
        assert_eq!(
            limited.iter().map(Batch::num_rows).sum::<usize>(),
            2,
            "filtered exact-pushed LIMIT must return exactly 2 matching rows"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_rg_partitioning_and_single_rg_worker_pool_executor() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let spans_vec: Vec<_> = (0..64_u16)
            .map(|i| span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i))))
            .collect();
        let batch = span_rows(&spans_vec);
        let schema = FileTable::Spans.column_schema();

        // Write a 4-RG Statam file (`row_group_size = 16`, `mini_block_size = 8`, 64 rows -> 4 RGs).
        let mut opts = crate::format_io::presets::write_options_for_table(
            FileTable::Spans,
            cetra_format::WriteProfile::L1Compact,
        );
        opts.sort_cols = crate::format_io::sort_col_indices(FileTable::Spans);
        opts.row_group_size = 16;
        opts.mini_block_size = 8;
        let mut writer = cetra_format::CetraWriter::new(
            Cursor::new(Vec::new()),
            Arc::new(crate::format_io::convert::to_format_schema(&schema).unwrap()),
            opts,
            None,
        )
        .unwrap();
        writer
            .write_batch(&crate::format_io::convert::to_format_batch(&batch).unwrap())
            .unwrap();
        let (cursor, stats, _) = writer.finish_into_inner().unwrap();
        let bytes = Bytes::from(cursor.into_inner());
        let (path, id) =
            crate::objects::Objects::table_file_path(FileTable::Spans, project(), day(5), 1);
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(bytes.clone()),
            )
            .await
            .unwrap();
        let meta = Arc::new(
            CetraFileMeta::read_from_with_hint(
                &SliceReader::new(bytes.clone()),
                Some(u64::from(stats.hot_tail_bytes)),
            )
            .unwrap(),
        );
        assert_eq!(meta.rg_dir.len(), 4, "expected 4 Row Groups");

        let file = Arc::new(FileMeta {
            id,
            table: FileTable::Spans,
            project: project(),
            day: day(5),
            level: 1,
            path,
            size: bytes.len() as u64,
            footer_size: u64::from(stats.hot_tail_bytes),
            rows: 64,
            min_time: ns(5, 10),
            max_time: ns(5, 73),
            min_ingest_time: ns(5, 11),
            max_ingest_time: ns(5, 74),
            fully_merged: true,
            deletions_applied_seq: 0,
            pack: None,
        });

        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        cache.insert_cetra(file.id, meta);

        let source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&store)),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            cache,
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );

        let workers = Arc::new(WorkerPool::new(4).unwrap());
        let multi_ctx = ExecContext {
            pool: GlobalPool::standalone(64 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(PathBuf::new(), 0)),
            workers: Arc::clone(&workers),
            batch_size: 8192,
            target_partitions: 4,
            metrics: ExecMetrics::new(),
        };

        // 1. Multi-RG cached file splits into 4 parallel partition streams.
        let spec = ScanSpec {
            projection: Some(vec![schema.index_of(spans::START_TIME).unwrap()]),
            ..ScanSpec::default()
        };
        let streams = source.open_partitions(&spec, &multi_ctx).unwrap();
        assert_eq!(
            streams.len(),
            4,
            "4-RG file with target_partitions=4 must split into 4 streams"
        );
        drop(streams);
        let batches = drain_source(&source, &spec, &multi_ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 64);

        // 2. 1-RG file with `target_partitions = 4` produces 1 stream that uses `WorkerPoolExecutor`
        //    on `ctx.workers` (testing `WorkerPool::run_helping` from inside a pool worker without deadlock).
        let one_rg_file = put_statam_file(&store, FileTable::Spans, 1, day(5), &batch).await;
        let one_rg_source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![one_rg_file],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let streams_1rg = one_rg_source.open_partitions(&spec, &multi_ctx).unwrap();
        assert_eq!(streams_1rg.len(), 1);
        drop(streams_1rg);
        let batches_1rg = drain_source(&one_rg_source, &spec, &multi_ctx).unwrap();
        assert_eq!(batches_1rg.iter().map(Batch::num_rows).sum::<usize>(), 64);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zero_io_count_uses_zero_store_gets_and_respects_bounds_limit_and_tombstones() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let b1 = span_rows(&[
            span_row(1, 0, ns(5, 10), ns(5, 11)),
            span_row(2, 0, ns(5, 20), ns(5, 21)),
            span_row(3, 0, ns(5, 30), ns(5, 31)),
        ]);
        let b2 = span_rows(&[
            span_row(4, 0, ns(6, 10), ns(6, 11)),
            span_row(5, 0, ns(6, 20), ns(6, 21)),
        ]);
        let f1 = put_statam_file(&inner, FileTable::Spans, 1, day(5), &b1).await;
        let f2 = put_statam_file(&inner, FileTable::Spans, 1, day(6), &b2).await;

        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        // Hold ALL `Get` calls: any disk/S3 read will immediately fail!
        chaos.hold(&[Call::Get]);

        let schema = FileTable::Spans.column_schema();
        let start_idx = schema.index_of(spans::START_TIME).unwrap();
        let source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&f1), Arc::clone(&f2)],
            Arc::from([]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        // 1. Unfiltered COUNT(*) -> 5 rows, 0 GET calls!
        let spec_all = ScanSpec {
            projection: Some(vec![]),
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_all, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 5);
        assert_eq!(
            chaos.count(Call::Get),
            0,
            "unfiltered COUNT(*) must do 0 GETs"
        );

        // 2. `visible_from`-bounded COUNT(*) covering both files -> 5 rows, 0 GET calls!
        let spec_vf =
            crate::engine::apply_visible_from(&spec_all, &schema, spans::START_TIME, ns(5, 10))
                .unwrap();
        let batches = drain_source(&source, &spec_vf, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 5);
        assert_eq!(
            chaos.count(Call::Get),
            0,
            "visible_from COUNT(*) covering files must do 0 GETs"
        );

        // 3. Window-aligned COUNT(*) covering f1 completely and pruning f2 -> 3 rows, 0 GETs!
        let spec_win = ScanSpec {
            projection: Some(vec![]),
            time_range: TimeRangeHint {
                min_ns: Some(ns(5, 0)),
                max_ns: Some(ns(5, 100)),
                around_ns: None,
            },
            filters: vec![
                Expr::Binary {
                    left: Box::new(Expr::Column {
                        index: start_idx,
                        name: spans::START_TIME.to_owned(),
                        data_type: DataType::TimestampNs { utc: true },
                    }),
                    op: BinaryOp::GtEq,
                    right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                        value: ns(5, 0),
                        utc: true,
                    })),
                    data_type: DataType::Bool,
                },
                Expr::Binary {
                    left: Box::new(Expr::Column {
                        index: start_idx,
                        name: spans::START_TIME.to_owned(),
                        data_type: DataType::TimestampNs { utc: true },
                    }),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                        value: ns(5, 100),
                        utc: true,
                    })),
                    data_type: DataType::Bool,
                },
            ],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_win, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 3);
        assert_eq!(
            chaos.count(Call::Get),
            0,
            "window-aligned COUNT(*) must do 0 GETs"
        );

        // 4. `limit`-capped COUNT(*) -> 4 rows, 0 GET calls!
        let spec_lim = ScanSpec {
            projection: Some(vec![]),
            limit: Some(4),
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_lim, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 4);
        assert_eq!(
            chaos.count(Call::Get),
            0,
            "limit-capped COUNT(*) must do 0 GETs"
        );

        // 5. Partial-overlap window (`start_time >= ns(5, 20)` splits f1) MUST fall back to I/O.
        chaos.release();
        let spec_partial = ScanSpec {
            projection: Some(vec![]),
            time_range: TimeRangeHint {
                min_ns: Some(ns(5, 20)),
                max_ns: Some(ns(5, 100)),
                around_ns: None,
            },
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: start_idx,
                    name: spans::START_TIME.to_owned(),
                    data_type: DataType::TimestampNs { utc: true },
                }),
                op: BinaryOp::GtEq,
                right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                    value: ns(5, 20),
                    utc: true,
                })),
                data_type: DataType::Bool,
            }],
            ..ScanSpec::default()
        };
        let batches = drain_source(&source, &spec_partial, &ctx).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 2);
        assert!(
            chaos.count(Call::Get) > 0,
            "partial-overlap window must read file"
        );

        // 6. Active tombstone MUST disable Zero-I/O COUNT(*) and filter out deleted trace.
        let tid1 = *span_row(1, 0, 0, 0).trace_id.as_bytes();
        let del = Arc::new(PendingDeletion {
            id: Uuid::now_v7(),
            seq: 1,
            project: project(),
            cutoff: ns(7, 0),
            registered_at: ns(7, 0),
            trace_ids: std::collections::HashSet::from([tid1]),
            users: std::collections::HashSet::new(),
            sessions: std::collections::HashSet::new(),
        });
        let tomb_source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&inner)),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![f1, f2],
            Arc::from([del]),
            Arc::new(MetadataCache::new(0)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let batches = drain_source(&tomb_source, &spec_all, &ctx).unwrap();
        assert_eq!(
            batches.iter().map(Batch::num_rows).sum::<usize>(),
            4,
            "tombstone must exclude deleted trace from COUNT(*)"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_with_row_coords_and_take_rows_with_schema_evolution_and_oom() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.name = "first".to_owned();
        s1.end_time = s1.start_time + 500;
        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.name = "second".to_owned();
        s2.end_time = s2.start_time + 900;
        let mut s3 = span_row(3, 0, ns(6, 10), ns(6, 11));
        s3.name = "third".to_owned();
        s3.end_time = s3.start_time + 700;

        let f1 = put_statam_file(&store, FileTable::Spans, 1, day(5), &span_rows(&[s1, s2])).await;
        let f2 = put_statam_file(&store, FileTable::Spans, 1, day(6), &span_rows(&[s3])).await;

        let mut evolved_fields = FileTable::Spans.column_schema().fields().to_vec();
        evolved_fields.push(Field::new("evolved_note", DataType::Utf8, true));
        let evolved_schema = Schema::try_new_arc(evolved_fields).unwrap();
        let dur_idx = evolved_schema.index_of(spans::DURATION_NS).unwrap();
        let name_idx = evolved_schema.index_of(spans::NAME).unwrap();
        let note_idx = evolved_schema.index_of("evolved_note").unwrap();

        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&evolved_schema),
            vec![f1, f2],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        let spec = ScanSpec {
            projection: Some(vec![dur_idx]),
            ..ScanSpec::default()
        };
        tokio::task::spawn_blocking(move || {
            let (streams, coord_schema) = source.open_with_row_coords(&spec, &ctx).unwrap();
            assert_eq!(coord_schema.len(), 3);
            assert_eq!(coord_schema.fields()[1].name, ROW_COORD_FILE_COL);
            assert_eq!(coord_schema.fields()[2].name, ROW_COORD_ROW_COL);

            let mut winners: Vec<(i64, u32, u64)> = Vec::new();
            let mut res = ctx.pool.register("test_coords", false);
            for mut st in streams {
                while let Some(b) = st.next_batch(&ctx.eval.cancel, Some(&mut res)).unwrap() {
                    let idxs = b.selection().to_indices(b.raw_len()).unwrap();
                    for r in idxs {
                        let ScalarValue::I64(dur) =
                            b.column(0).unwrap().get_scalar(r as usize).unwrap()
                        else {
                            panic!("expected I64 dur");
                        };
                        let ScalarValue::I64(fo) =
                            b.column(1).unwrap().get_scalar(r as usize).unwrap()
                        else {
                            panic!("expected I64 file_ord");
                        };
                        let ScalarValue::I64(ri) =
                            b.column(2).unwrap().get_scalar(r as usize).unwrap()
                        else {
                            panic!("expected I64 row_idx");
                        };
                        winners.push((dur, fo as u32, ri as u64));
                    }
                }
                res.free();
            }
            winners.sort_by_key(|a| std::cmp::Reverse(a.0));
            let top2_coords: Vec<(u32, u64)> =
                winners.iter().take(2).map(|&(_, f, r)| (f, r)).collect();

            let mut take_res = ctx.pool.register("test_take", false);
            let batches = source
                .take_rows(
                    &top2_coords,
                    &[name_idx, dur_idx, note_idx],
                    &ctx,
                    &mut take_res,
                )
                .unwrap();
            let mut names = Vec::new();
            for b in &batches {
                assert_eq!(b.schema().len(), 3);
                for r in b.selection().to_indices(b.raw_len()).unwrap() {
                    let ScalarValue::Utf8(n) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected Utf8");
                    };
                    assert!(matches!(
                        b.column(2).unwrap().get_scalar(r as usize).unwrap(),
                        ScalarValue::Null(DataType::Utf8)
                    ));
                    names.push(n);
                }
            }
            names.sort();
            assert_eq!(names, vec!["second".to_owned(), "third".to_owned()]);
            drop(batches);
            take_res.free();

            // OOM on take_rows rolls back reservation to 0.
            let tiny_ctx = make_exec_ctx(16, CancelToken::new());
            let mut tiny_res = tiny_ctx.pool.register("tiny_take", false);
            let err = source
                .take_rows(&top2_coords, &[name_idx, dur_idx], &tiny_ctx, &mut tiny_res)
                .unwrap_err();
            assert!(matches!(err, QueryError::TooLarge), "got {err:?}");
            assert_eq!(tiny_res.size(), 0);
            assert_eq!(tiny_ctx.pool.reserved(), 0);
        })
        .await
        .unwrap();
    }

    /// B1 regression: on a `CurrentThread` Tokio runtime against an `ObjectStore` (`InMemory`),
    /// both `build_rg_partitioned_groups` (opening an uncached >= 16 MiB file) AND `take_rows`
    /// MUST succeed when called from inside `tokio::task::spawn_blocking` (as `EngineContext::run_with_ctx`
    /// does) without failing with `"cannot block on current_thread runtime"`.
    #[tokio::test]
    async fn current_thread_runtime_spawn_blocking_supports_rg_split_open_and_take_rows() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let spans_vec: Vec<_> = (0..64_u16)
            .map(|i| {
                let mut s = span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i)));
                s.name = format!("ct-span-{i}");
                s.end_time = s.start_time + i64::from(i + 1) * 100;
                s
            })
            .collect();
        let batch = span_rows(&spans_vec);
        let schema = FileTable::Spans.column_schema();

        let mut opts = crate::format_io::presets::write_options_for_table(
            FileTable::Spans,
            cetra_format::WriteProfile::L1Compact,
        );
        opts.sort_cols = crate::format_io::sort_col_indices(FileTable::Spans);
        opts.row_group_size = 16;
        opts.mini_block_size = 8;
        let mut writer = cetra_format::CetraWriter::new(
            Cursor::new(Vec::new()),
            Arc::new(crate::format_io::convert::to_format_schema(&schema).unwrap()),
            opts,
            None,
        )
        .unwrap();
        writer
            .write_batch(&crate::format_io::convert::to_format_batch(&batch).unwrap())
            .unwrap();
        let (cursor, stats, _) = writer.finish_into_inner().unwrap();
        let bytes = Bytes::from(cursor.into_inner());
        let (path, id) =
            crate::objects::Objects::table_file_path(FileTable::Spans, project(), day(5), 1);
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(bytes.clone()),
            )
            .await
            .unwrap();

        // Give `file` a `total_bytes() >= 16 MiB` via `PackMeta::size` so uncached Hot Tail open
        // in `build_rg_partitioned_groups` executes against `InMemory` ObjectStore.
        let file = Arc::new(FileMeta {
            id,
            table: FileTable::Spans,
            project: project(),
            day: day(5),
            level: 1,
            path,
            size: bytes.len() as u64,
            footer_size: u64::from(stats.hot_tail_bytes),
            rows: 64,
            min_time: ns(5, 10),
            max_time: ns(5, 73),
            min_ingest_time: ns(5, 11),
            max_ingest_time: ns(5, 74),
            fully_merged: true,
            deletions_applied_seq: 0,
            pack: Some(PackMeta {
                id: *Uuid::now_v7().as_bytes(),
                path: "unused.ctpk".to_owned(),
                size: RG_SPLIT_OPEN_THRESHOLD_BYTES,
                toc_size: 0,
            }),
        });

        let name_idx = schema.index_of(spans::NAME).unwrap();
        let dur_idx = schema.index_of(spans::DURATION_NS).unwrap();
        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::clone(&cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let workers = Arc::new(WorkerPool::new(4).unwrap());
        let ctx = ExecContext {
            pool: GlobalPool::standalone(64 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(PathBuf::new(), 0)),
            workers,
            batch_size: 8192,
            target_partitions: 4,
            metrics: ExecMetrics::new(),
        };

        tokio::task::spawn_blocking(move || {
            assert_eq!(
                tokio::runtime::Handle::current().runtime_flavor(),
                tokio::runtime::RuntimeFlavor::CurrentThread
            );
            // 1. Uncached >= 16 MiB file triggers `build_rg_partitioned_groups` Hot Tail open.
            let spec = ScanSpec {
                projection: Some(vec![dur_idx]),
                ..ScanSpec::default()
            };
            let streams = source.open_partitions(&spec, &ctx).unwrap();
            assert_eq!(
                streams.len(),
                4,
                "uncached >=16 MiB 4-RG file must split into 4 streams on CurrentThread runtime"
            );
            drop(streams);

            // 2. Uncached `take_rows` (using a fresh empty cache so both meta read and data read
            //    hit `ObjectStoreRangeReader` inside `spawn_blocking`).
            let uncached_source = CetraSource::new(
                source.io.clone(),
                FileTable::Spans,
                Arc::clone(&schema),
                vec![file],
                Arc::from([]),
                Arc::new(MetadataCache::new(0)),
                Suspects::new(Arc::new(VerifyQueue::default())),
                source.runtime.clone(),
            );
            let mut take_res = ctx.pool.register("ct_take", false);
            let batches = uncached_source
                .take_rows(
                    &[(0, 63), (0, 0), (0, 63)],
                    &[name_idx],
                    &ctx,
                    &mut take_res,
                )
                .unwrap();
            let mut got = Vec::new();
            for b in &batches {
                for r in b.selection().to_indices(b.raw_len()).unwrap() {
                    let ScalarValue::Utf8(s) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected Utf8");
                    };
                    got.push(s);
                }
            }
            assert_eq!(
                got,
                vec!["ct-span-0".to_owned(), "ct-span-63".to_owned()],
                "take_rows must deduplicate and return rows in ascending row_idx order"
            );
            drop(batches);
            take_res.free();
        })
        .await
        .unwrap();
    }

    /// M1 regression: a corrupt multi-RG file missing a required non-nullable column (or with a
    /// DataType mismatch) MUST fail with `QueryError::CorruptData` and report `suspects` even when
    /// a filter would otherwise prune all RGs in `build_rg_partitioned_groups`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupt_multi_rg_file_reports_corrupt_before_rg_pruning() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let spans_vec: Vec<_> = (0..64_u16)
            .map(|i| span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i))))
            .collect();
        let batch = span_rows(&spans_vec);
        let base_schema = FileTable::Spans.column_schema();

        let mut opts = crate::format_io::presets::write_options_for_table(
            FileTable::Spans,
            cetra_format::WriteProfile::L1Compact,
        );
        opts.sort_cols = crate::format_io::sort_col_indices(FileTable::Spans);
        opts.row_group_size = 16;
        opts.mini_block_size = 8;
        let mut writer = cetra_format::CetraWriter::new(
            Cursor::new(Vec::new()),
            Arc::new(crate::format_io::convert::to_format_schema(&base_schema).unwrap()),
            opts,
            None,
        )
        .unwrap();
        writer
            .write_batch(&crate::format_io::convert::to_format_batch(&batch).unwrap())
            .unwrap();
        let (cursor, stats, _) = writer.finish_into_inner().unwrap();
        let bytes = Bytes::from(cursor.into_inner());
        let (path, id) =
            crate::objects::Objects::table_file_path(FileTable::Spans, project(), day(5), 1);
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(bytes.clone()),
            )
            .await
            .unwrap();
        let meta = Arc::new(
            CetraFileMeta::read_from_with_hint(
                &SliceReader::new(bytes.clone()),
                Some(u64::from(stats.hot_tail_bytes)),
            )
            .unwrap(),
        );
        assert_eq!(meta.rg_dir.len(), 4);

        let file = Arc::new(FileMeta {
            id,
            table: FileTable::Spans,
            project: project(),
            day: day(5),
            level: 1,
            path,
            size: bytes.len() as u64,
            footer_size: u64::from(stats.hot_tail_bytes),
            rows: 64,
            min_time: ns(5, 10),
            max_time: ns(5, 73),
            min_ingest_time: ns(5, 11),
            max_ingest_time: ns(5, 74),
            fully_merged: true,
            deletions_applied_seq: 0,
            pack: None,
        });

        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        cache.insert_cetra(file.id, meta);

        // Schema requires a non-nullable column absent from the 4-RG file.
        let mut bad_fields = base_schema.fields().to_vec();
        bad_fields.push(Field::new("required_missing_col", DataType::Utf8, false));
        let bad_schema = Schema::try_new_arc(bad_fields).unwrap();
        let start_idx = bad_schema.index_of(spans::START_TIME).unwrap();

        let queue = Arc::new(VerifyQueue::default());
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&bad_schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            cache,
            Suspects::new(Arc::clone(&queue)),
            tokio::runtime::Handle::current(),
        );
        let multi_ctx = ExecContext {
            pool: GlobalPool::standalone(64 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(PathBuf::new(), 0)),
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            batch_size: 8192,
            target_partitions: 4,
            metrics: ExecMetrics::new(),
        };

        // Filter on `start_time = ns(5, 999)` would prune all 4 RGs via zone maps; schema
        // validation MUST fire first and surface `CorruptData` + report `file.id` as suspect!
        let pruning_spec = ScanSpec {
            projection: Some(vec![start_idx]),
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: start_idx,
                    name: spans::START_TIME.to_owned(),
                    data_type: DataType::TimestampNs { utc: true },
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                    value: ns(5, 999),
                    utc: true,
                })),
                data_type: DataType::Bool,
            }],
            ..ScanSpec::default()
        };
        let err = match source.open_partitions(&pruning_spec, &multi_ctx) {
            Ok(_) => panic!("expected CorruptData for corrupt multi-RG file"),
            Err(e) => e,
        };
        assert!(matches!(err, QueryError::CorruptData(_)), "got {err:?}");
        assert_eq!(queue.take(10), vec![file.id]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_rg_cached_file_pruned_by_hot_bloom() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = FileTable::Traces.column_schema();
        let trace_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let cache = Arc::new(MetadataCache::new(16 * 1024 * 1024));

        let mut files = Vec::with_capacity(20);
        for file_idx in 0..20_u16 {
            let mut batch_spans = Vec::with_capacity(5);
            for j in 0..5_u16 {
                let id_num = file_idx * 10 + j + 1;
                let ts = ns(5, i64::from(file_idx) * 100 + i64::from(j));
                batch_spans.push(span_row(id_num, 0, ts, ts + 500));
            }
            let batch = trace_batch(&batch_spans);
            let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
            let (path, id) =
                crate::objects::Objects::table_file_path(FileTable::Traces, project(), day(5), 0);
            inner
                .put(
                    &ObjectPath::from(path.as_str()),
                    PutPayload::from(written.bytes.clone()),
                )
                .await
                .unwrap();
            let meta = Arc::new(
                CetraFileMeta::read_from_with_hint(
                    &SliceReader::new(written.bytes.clone()),
                    Some(written.footer_size),
                )
                .unwrap(),
            );
            assert_eq!(meta.rg_dir.len(), 1);
            cache.insert_cetra(id, meta);
            files.push(Arc::new(FileMeta {
                id,
                table: FileTable::Traces,
                project: project(),
                day: day(5),
                level: 0,
                path,
                size: written.bytes.len() as u64,
                footer_size: written.footer_size,
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: false,
                deletions_applied_seq: 0,
                pack: None,
            }));
        }

        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        let absent_tid = [0xFFu8; 16];
        let present_tid = *span_row(73, 0, ns(5, 0), ns(5, 1)).trace_id.as_bytes();

        let make_lookup_spec = |tid: [u8; 16]| ScanSpec {
            projection: Some(vec![trace_idx]),
            id_lookups: vec![IdLookupHint::Fixed16 {
                column: traces::TRACE_ID.to_owned(),
                values: vec![tid],
            }],
            ..ScanSpec::default()
        };

        // 1. 1 cached 1-RG file with target_partitions = 4 and absent trace_id -> 0 streams, 0 I/O.
        let one_source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            FileTable::Traces,
            Arc::clone(&schema),
            vec![Arc::clone(&files[0])],
            Arc::from([]),
            Arc::clone(&cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let mut ctx4 = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        ctx4.target_partitions = 4;
        let streams = one_source
            .open_partitions(&make_lookup_spec(absent_tid), &ctx4)
            .unwrap();
        assert_eq!(streams.len(), 0);
        assert_eq!(chaos.count(Call::Get), 0);

        // 2. 1 cached 1-RG file with target_partitions = 1 and absent trace_id -> 0 streams, 0 I/O.
        let ctx1 = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        let streams = one_source
            .open_partitions(&make_lookup_spec(absent_tid), &ctx1)
            .unwrap();
        assert_eq!(streams.len(), 0);
        assert_eq!(chaos.count(Call::Get), 0);

        // 3. 20 cached 1-RG files with target_partitions = 4 where only 1 file contains present_tid
        //    -> 1 stream and 0 I/O on the 19 rejected files (drain reads only that 1 file).
        let many_source = CetraSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            FileTable::Traces,
            Arc::clone(&schema),
            files,
            Arc::from([]),
            Arc::clone(&cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let streams = many_source
            .open_partitions(&make_lookup_spec(present_tid), &ctx4)
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(chaos.count(Call::Get), 0);

        let batches = drain_source(&many_source, &make_lookup_spec(present_tid), &ctx4).unwrap();
        let total_rows: usize = batches.iter().map(Batch::num_rows).sum();
        assert_eq!(total_rows, 1);
        // Only 1 file opened (and only column data read, since metadata is cached).
        let io_after_drain = chaos.count(Call::Get);
        assert!(
            io_after_drain > 0 && io_after_drain <= 4,
            "expected I/O only on the single matching file, got {io_after_drain}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prune_files_for_spec_and_open_with_row_coords_for_files_preserve_ordinals_and_suspects()
     {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s0 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s0.name = "file0".to_owned();
        let mut s1a = span_row(2, 0, ns(6, 10), ns(6, 11));
        s1a.name = "file1-a".to_owned();
        let mut s1b = span_row(3, 0, ns(6, 20), ns(6, 21));
        s1b.name = "file1-b".to_owned();
        let mut s3 = span_row(4, 0, ns(7, 10), ns(7, 11));
        s3.name = "file3".to_owned();

        let f0 = put_statam_file(&store, FileTable::Spans, 1, day(5), &span_rows(&[s0])).await;
        let f1 =
            put_statam_file(&store, FileTable::Spans, 1, day(6), &span_rows(&[s1a, s1b])).await;
        let empty_f2 = Arc::new(FileMeta {
            rows: 0,
            id: crate::catalog::FileId(Uuid::now_v7()),
            ..(*f1).clone()
        });
        let f3 = put_statam_file(&store, FileTable::Spans, 1, day(7), &span_rows(&[s3])).await;

        let schema = FileTable::Spans.column_schema();
        let start_idx = schema.index_of(spans::START_TIME).unwrap();
        let name_idx = schema.index_of(spans::NAME).unwrap();

        let queue = Arc::new(VerifyQueue::default());
        let suspects = Suspects::new(Arc::clone(&queue));
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![
                Arc::clone(&f0),
                Arc::clone(&f1),
                Arc::clone(&empty_f2),
                Arc::clone(&f3),
            ],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            suspects.clone(),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        let full_spec = ScanSpec {
            projection: Some(vec![start_idx]),
            ..ScanSpec::default()
        };
        let kept_all = source.prune_files_for_spec(&full_spec).unwrap();
        assert_eq!(
            kept_all
                .iter()
                .map(|(ord, f)| (*ord, f.id))
                .collect::<Vec<_>>(),
            vec![(0, f0.id), (1, f1.id), (3, f3.id)]
        );

        let day6_spec = ScanSpec {
            projection: Some(vec![start_idx]),
            time_range: TimeRangeHint {
                min_ns: Some(ns(6, 0)),
                max_ns: Some(ns(6, 100)),
                around_ns: None,
            },
            ..ScanSpec::default()
        };
        let kept_day6 = source.prune_files_for_spec(&day6_spec).unwrap();
        assert_eq!(
            kept_day6
                .iter()
                .map(|(ord, f)| (*ord, f.id))
                .collect::<Vec<_>>(),
            vec![(1, f1.id)]
        );

        // Contradicting time range and empty id lookup both prune to empty.
        let bad_range = ScanSpec {
            time_range: TimeRangeHint {
                min_ns: Some(ns(6, 10)),
                max_ns: Some(ns(6, 5)),
                around_ns: None,
            },
            ..ScanSpec::default()
        };
        assert!(source.prune_files_for_spec(&bad_range).unwrap().is_empty());
        let empty_lookup = ScanSpec {
            id_lookups: vec![IdLookupHint::Fixed16 {
                column: spans::TRACE_ID.to_owned(),
                values: Vec::new(),
            }],
            ..ScanSpec::default()
        };
        assert!(
            source
                .prune_files_for_spec(&empty_lookup)
                .unwrap()
                .is_empty()
        );

        // `open_with_row_coords_for_files` matches `open_with_row_coords` schema, returns empty
        // on `limit == Some(0)` or empty `kept_files` without recording suspects, rejects
        // out-of-bounds ordinals, and preserves `file_ordinal == 1` for `take_rows` + `suspects`.
        let (_, full_schema) = source.open_with_row_coords(&full_spec, &ctx).unwrap();
        let fresh_queue = Arc::new(VerifyQueue::default());
        let fresh_suspects = Suspects::new(Arc::clone(&fresh_queue));
        let subset_source = CetraSource::new(
            source.io.clone(),
            FileTable::Spans,
            Arc::clone(&schema),
            source.files.clone(),
            Arc::from([]),
            Arc::clone(&source.metadata_cache),
            fresh_suspects.clone(),
            source.runtime.clone(),
        );

        let (empty_streams, empty_schema) = subset_source
            .open_with_row_coords_for_files(&full_spec, Vec::new(), &ctx)
            .unwrap();
        assert!(empty_streams.is_empty());
        assert_eq!(empty_schema, full_schema);

        let limit_zero = ScanSpec {
            limit: Some(0),
            ..full_spec.clone()
        };
        let (zero_streams, _) = subset_source
            .open_with_row_coords_for_files(&limit_zero, kept_day6.clone(), &ctx)
            .unwrap();
        assert!(zero_streams.is_empty());
        fresh_suspects.report(&crate::error::EngineError::from_query(
            &QueryError::CorruptData("empty-check".to_owned()),
        ));
        assert!(fresh_queue.take(10).is_empty());

        let oob_err = match subset_source.open_with_row_coords_for_files(
            &full_spec,
            vec![(99, Arc::clone(&f1))],
            &ctx,
        ) {
            Ok(_) => panic!("expected Internal error for out-of-bounds file_ordinal"),
            Err(e) => e,
        };
        assert!(
            matches!(oob_err, QueryError::Internal(_)),
            "got {oob_err:?}"
        );

        let mismatch_err = match subset_source.open_with_row_coords_for_files(
            &full_spec,
            vec![(0, Arc::clone(&f1))],
            &ctx,
        ) {
            Ok(_) => panic!("expected Internal error for mismatched FileMeta.id"),
            Err(e) => e,
        };
        assert!(
            matches!(mismatch_err, QueryError::Internal(_)),
            "got {mismatch_err:?}"
        );

        let (streams, subset_schema) = subset_source
            .open_with_row_coords_for_files(&full_spec, kept_day6, &ctx)
            .unwrap();
        assert_eq!(subset_schema, full_schema);
        assert_eq!(subset_schema.fields()[1].name, ROW_COORD_FILE_COL);
        assert_eq!(subset_schema.fields()[2].name, ROW_COORD_ROW_COL);

        // Suspects must record ONLY `f1.id` (the opened subset), not `f0.id` or `f3.id`.
        fresh_suspects.report(&crate::error::EngineError::from_query(
            &QueryError::CorruptData("probe".to_owned()),
        ));
        assert_eq!(fresh_queue.take(10), vec![f1.id]);

        let (coords, names) = tokio::task::spawn_blocking(move || {
            let mut coords: Vec<(u32, u64)> = Vec::new();
            let mut res = ctx.pool.register("subset_coords", false);
            for mut st in streams {
                while let Some(b) = st.next_batch(&ctx.eval.cancel, Some(&mut res)).unwrap() {
                    for r in b.selection().to_indices(b.raw_len()).unwrap() {
                        let ScalarValue::I64(fo) =
                            b.column(1).unwrap().get_scalar(r as usize).unwrap()
                        else {
                            panic!("expected I64 file_ord");
                        };
                        let ScalarValue::I64(ri) =
                            b.column(2).unwrap().get_scalar(r as usize).unwrap()
                        else {
                            panic!("expected I64 row_idx");
                        };
                        assert_eq!(fo, 1, "original file_ordinal must be preserved");
                        coords.push((fo as u32, ri as u64));
                    }
                }
                res.free();
            }

            let mut take_res = ctx.pool.register("subset_take", false);
            let batches = subset_source
                .take_rows(&coords, &[name_idx], &ctx, &mut take_res)
                .unwrap();
            let mut names = Vec::new();
            for b in &batches {
                for r in b.selection().to_indices(b.raw_len()).unwrap() {
                    let ScalarValue::Utf8(n) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected Utf8");
                    };
                    names.push(n);
                }
            }
            drop(batches);
            take_res.free();
            (coords, names)
        })
        .await
        .unwrap();
        assert_eq!(coords.len(), 2);
        assert_eq!(names, vec!["file1-a".to_owned(), "file1-b".to_owned()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn intra_group_parallelism_scales_between_one_and_target_partitions() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let b1: Vec<_> = (0..16_u16)
            .map(|i| span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i))))
            .collect();
        let b2: Vec<_> = (16..32_u16)
            .map(|i| span_row(i + 1, 0, ns(6, 10 + i64::from(i)), ns(6, 11 + i64::from(i))))
            .collect();
        let f1 = put_statam_file(&store, FileTable::Spans, 1, day(5), &span_rows(&b1)).await;
        let f2 = put_statam_file(&store, FileTable::Spans, 1, day(6), &span_rows(&b2)).await;

        let schema = FileTable::Spans.column_schema();
        let start_idx = schema.index_of(spans::START_TIME).unwrap();
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&f1), Arc::clone(&f2)],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );

        let workers = Arc::new(WorkerPool::new(8).unwrap());
        let ctx_8 = ExecContext {
            pool: GlobalPool::standalone(64 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(PathBuf::new(), 0)),
            workers: Arc::clone(&workers),
            batch_size: 8192,
            target_partitions: 8,
            metrics: ExecMetrics::new(),
        };

        // `make_query_executor` clamps to `1..=MAX_QUERY_READ_THREADS`,
        // `ctx.target_partitions`, and `ctx.workers.num_workers()`.
        assert!(make_query_executor(&ctx_8, 1).1.is_none());
        assert_eq!(make_query_executor(&ctx_8, 1).0, 1);

        let (t4, exec4) = make_query_executor(&ctx_8, 4);
        assert_eq!(t4, 4);
        assert_eq!(exec4.expect("executor for 4 threads").max_threads(), 4);

        let (t_clamped, exec_clamped) = make_query_executor(&ctx_8, 64);
        assert_eq!(t_clamped, 8);
        assert_eq!(
            exec_clamped.expect("executor clamped to 8").max_threads(),
            8
        );

        let ctx_64 = ExecContext {
            target_partitions: 64,
            ..ctx_8.clone()
        };
        let (t_cap, exec_cap) = make_query_executor(&ctx_64, 64);
        assert_eq!(t_cap, 8);
        assert_eq!(
            exec_cap
                .expect("executor clamped by workers.num_workers() == 8")
                .max_threads(),
            8
        );

        let ctx_4 = ExecContext {
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            target_partitions: 16,
            ..ctx_8.clone()
        };
        let (t_workers, exec_workers) = make_query_executor(&ctx_4, 16);
        assert_eq!(t_workers, 4);
        assert_eq!(
            exec_workers
                .expect("executor clamped by workers.num_workers() == 4")
                .max_threads(),
            4
        );

        let ctx_1 = ExecContext {
            workers: Arc::new(WorkerPool::new(1).unwrap()),
            target_partitions: 8,
            ..ctx_8.clone()
        };
        let (t_one, exec_one) = make_query_executor(&ctx_1, 8);
        assert_eq!(t_one, 1);
        assert!(exec_one.is_none());

        // 2 single-RG files (`1 < groups.len() == 2 < target_partitions == 8`):
        // produces 2 streams, each configured with `8 / 2 = 4` intra-group threads, and drains cleanly.
        let spec = ScanSpec {
            projection: Some(vec![start_idx]),
            ..ScanSpec::default()
        };
        let streams = source.open_partitions(&spec, &ctx_8).unwrap();
        assert_eq!(streams.len(), 2);
        drop(streams);
        let batches = drain_source(&source, &spec, &ctx_8).unwrap();
        assert_eq!(batches.iter().map(Batch::num_rows).sum::<usize>(), 32);

        let kept = source.prune_files_for_spec(&spec).unwrap();
        let (coord_streams, _) = source
            .open_with_row_coords_for_files(&spec, kept, &ctx_8)
            .unwrap();
        assert_eq!(coord_streams.len(), 2);
        let total_coord_rows = tokio::task::spawn_blocking(move || {
            let mut total = 0usize;
            for mut st in coord_streams {
                while let Some(b) = st.next_batch(&ctx_8.eval.cancel, None).unwrap() {
                    total += b.num_rows();
                }
            }
            total
        })
        .await
        .unwrap();
        assert_eq!(total_coord_rows, 32);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exact_non_ascii_ilike_pushdown_drops_residual_for_cjk_spanish_cyrillic() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut s1 = span_row(1, 0, ns(5, 10), ns(5, 11));
        s1.name = "人工智能".to_owned();
        s1.input = Some(format!("{} 人工智能 {}", "x".repeat(700), "y".repeat(700)));

        let mut s2 = span_row(2, 0, ns(5, 20), ns(5, 21));
        s2.name = "PROGRAMACIÓN".to_owned();
        s2.input = Some(format!(
            "{} programación {}",
            "x".repeat(700),
            "y".repeat(700)
        ));

        let mut s3 = span_row(3, 0, ns(5, 30), ns(5, 31));
        s3.name = "при\u{1C80}е\u{1C84}".to_owned();
        s3.input = Some(format!("{} ПРИВЕТ {}", "x".repeat(700), "y".repeat(700)));

        let mut s4 = span_row(4, 0, ns(5, 40), ns(5, 41));
        s4.name = "\u{0130}zmir".to_owned();
        s4.input = Some(format!(
            "{} i\u{0307}zmir {}",
            "x".repeat(700),
            "y".repeat(700)
        ));

        let mut s5 = span_row(5, 0, ns(5, 50), ns(5, 51));
        s5.name = "français".to_owned();
        s5.input = Some(format!(
            "{} fran\u{00e7}ai\u{017f} {}",
            "x".repeat(700),
            "y".repeat(700)
        ));

        let batch = span_rows(&[s1, s2, s3, s4, s5]);
        let file = put_l1_spans_with_pack(&store, day(5), &batch).await;
        assert!(file.pack.is_some());

        let schema = FileTable::Spans.column_schema();
        let in_idx = schema.index_of(spans::INPUT).unwrap();
        let name_idx = schema.index_of(spans::NAME).unwrap();

        let bytes = store
            .get(&ObjectPath::from(file.path.as_str()))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let file_meta =
            CetraFileMeta::read_from_with_hint(&SliceReader::new(bytes), Some(file.footer_size))
                .unwrap();

        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            Arc::new(MetadataCache::new(4 * 1024 * 1024)),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        let mk_ilike = |idx: usize, col: &str, needle: &str| Expr::Like {
            expr: Box::new(Expr::Column {
                index: idx,
                name: col.to_owned(),
                data_type: DataType::Utf8,
            }),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8(format!("%{needle}%")))),
            escape: Some('\\'),
            case_insensitive: true,
            negated: false,
        };

        // Exact-parity non-ASCII needles MUST compile with `residual_full.is_empty()`!
        for needle in [
            "人工智能",
            "programación",
            "PROGRAMACIÓN",
            "привет",
            "ПРИВЕТ",
            "при\u{1C80}е\u{1C84}",
        ] {
            let filter = mk_ilike(in_idx, spans::INPUT, needle);
            let spec = ScanSpec {
                projection: Some(vec![name_idx]),
                filters: vec![filter],
                substrings: vec![vec![SubstringHint {
                    column: spans::INPUT.to_owned(),
                    needle: needle.to_owned(),
                    case_insensitive: true,
                }]],
                ..ScanSpec::default()
            };
            let compiled = CompiledScanSpec::compile(
                FileTable::Spans,
                &schema,
                Arc::clone(&schema),
                &spec,
                false,
            )
            .unwrap();
            let classified = classify_file_filters(&compiled, &schema, &file_meta).unwrap();
            assert!(
                classified.residual_full.is_empty(),
                "expected exact-parity needle {needle:?} to drop residual_full, got {:?}",
                classified.residual_full
            );
            assert_eq!(classified.substrings.len(), 1);
            assert_eq!(classified.substrings[0][0].needle, needle.as_bytes());
            let pushed_rows: usize = drain_source(&source, &spec, &ctx)
                .unwrap()
                .iter()
                .map(Batch::num_rows)
                .sum();
            assert_eq!(pushed_rows, 1, "expected 1 exact-pushed row for {needle:?}");
        }

        // Anomaly needles (`İzmir`, `français`, `éai`, `ſ`) MUST remain in `residual_full`.
        for needle in ["\u{0130}zmir", "français", "éai", "\u{017f}"] {
            let filter = mk_ilike(in_idx, spans::INPUT, needle);
            let spec = ScanSpec {
                projection: Some(vec![name_idx]),
                filters: vec![filter],
                substrings: vec![vec![SubstringHint {
                    column: spans::INPUT.to_owned(),
                    needle: needle.to_owned(),
                    case_insensitive: true,
                }]],
                ..ScanSpec::default()
            };
            let compiled = CompiledScanSpec::compile(
                FileTable::Spans,
                &schema,
                Arc::clone(&schema),
                &spec,
                false,
            )
            .unwrap();
            let classified = classify_file_filters(&compiled, &schema, &file_meta).unwrap();
            assert_eq!(
                classified.residual_full.len(),
                1,
                "anomaly needle {needle:?} must stay in residual_full"
            );
        }
    }

    #[test]
    fn unicode_ilike_exact_parity_matches_regex_case_fold_simple_exhaustively() {
        use cetra_column::{Field, FlatColumn, FlatData, Schema, Utf8Data};
        use cetra_format::io::SliceReader;
        use cetra_format::payload::PayloadRefRow;
        use cetra_format::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
        use cetra_format::payload::search::search_pack_rows;
        use cetra_query::{EvalContext, eval_filter};

        let fold_char = |c: char| -> char {
            match c {
                '\u{03C2}' => '\u{03C3}',
                '\u{1C80}' => '\u{0432}',
                '\u{1C81}' => '\u{0434}',
                '\u{1C82}' => '\u{043E}',
                '\u{1C83}' => '\u{0441}',
                '\u{1C84}' | '\u{1C85}' => '\u{0442}',
                '\u{1C86}' => '\u{044A}',
                '\u{1C87}' => '\u{0463}',
                '\u{1C88}' => '\u{A64B}',
                _ => c,
            }
        };
        let statam_fold = |c: char| -> Vec<char> {
            let fc = fold_char(c);
            if fc != c {
                vec![fc]
            } else {
                c.to_lowercase().map(fold_char).collect()
            }
        };

        let mut all_chars: Vec<char> = Vec::with_capacity(1_114_112);
        let mut by_fold: HashMap<Vec<char>, Vec<char>> = HashMap::new();
        for cp in 0u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            all_chars.push(c);
            let f = statam_fold(c);
            if is_unicode_ilike_exact_parity_char(c) {
                assert_eq!(
                    f.len(),
                    1,
                    "multi-char to_lowercase expansion for exact-parity char U+{cp:04X}: {f:?}"
                );
            }
            by_fold.entry(f).or_default().push(c);
        }

        let mut singleton_chars: Vec<char> = Vec::new();
        let mut interesting_chars: Vec<char> = Vec::new();
        for &c in &all_chars {
            let f = statam_fold(c);
            let is_singleton = is_unicode_ilike_exact_parity_char(c)
                && f == vec![c]
                && by_fold[&f].len() == 1
                && c.to_uppercase().eq(std::iter::once(c));
            if is_singleton {
                singleton_chars.push(c);
            } else {
                interesting_chars.push(c);
            }
        }

        let col_schema =
            Arc::new(Schema::try_new(vec![Field::new("s", DataType::Utf8, false)]).unwrap());
        let make_batch = |strs: &[String]| -> Batch {
            let col = Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(strs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            Batch::try_new_all(Arc::clone(&col_schema), vec![col], strs.len()).unwrap()
        };
        let build_char_class_regex = |chars: &[char]| -> String {
            let mut pat = String::from(r"\A[");
            let mut i = 0usize;
            while i < chars.len() {
                let start = chars[i] as u32;
                let mut end = start;
                while i + 1 < chars.len() && chars[i + 1] as u32 == end + 1 {
                    i += 1;
                    end = chars[i] as u32;
                }
                if start == end {
                    pat.push_str(&format!(r"\u{{{start:X}}}"));
                } else {
                    pat.push_str(&format!(r"\u{{{start:X}}}-\u{{{end:X}}}"));
                }
                i += 1;
            }
            pat.push_str(r"]\z");
            pat
        };
        let eval_ctx = EvalContext::new(0, CancelToken::new());
        let col_expr = Expr::Column {
            index: 0,
            name: "s".to_owned(),
            data_type: DataType::Utf8,
        };
        let mk_regexp_like = |pat: String| Expr::Call {
            func: cetra_query::ScalarFn::RegexpLike,
            args: vec![
                col_expr.clone(),
                Expr::Literal(ScalarValue::Utf8(pat)),
                Expr::Literal(ScalarValue::Utf8("i".to_owned())),
            ],
            data_type: DataType::Bool,
        };

        // 1. Verify no scalar in `interesting_chars` matches ANY `singleton_chars` under `regex (?i)`.
        let interesting_strs: Vec<String> =
            interesting_chars.iter().map(|c| c.to_string()).collect();
        let interesting_batch = make_batch(&interesting_strs);
        for chunk in singleton_chars.chunks(65_536) {
            let re = mk_regexp_like(build_char_class_regex(chunk));
            let bm = eval_filter(&re, &interesting_batch, &eval_ctx, None).unwrap();
            assert!(
                bm.all_zeros(),
                "interesting char unexpectedly matched singleton class: {:?}",
                bm.iter_ones()
                    .map(|i| format!("U+{:04X}", interesting_chars[i] as u32))
                    .collect::<Vec<_>>()
            );
        }

        // 2. Verify no two distinct scalars inside `singleton_chars` fold to each other under `regex (?i)`
        //    via binary-hypercube bit partitioning across all 21 codepoint bits.
        let check_block_bits = |subset: &[char], bits: std::ops::Range<u32>| {
            let subset_strs: Vec<String> = subset.iter().map(|c| c.to_string()).collect();
            let batch = make_batch(&subset_strs);
            for bit in bits {
                for want_one in [false, true] {
                    let mut pat_chars = Vec::new();
                    for &c in subset {
                        if (((c as u32 >> bit) & 1) != 0) == want_one {
                            pat_chars.push(c);
                        }
                    }
                    if pat_chars.is_empty() || pat_chars.len() == subset.len() {
                        continue;
                    }
                    let re = mk_regexp_like(build_char_class_regex(&pat_chars));
                    let bm = eval_filter(&re, &batch, &eval_ctx, None).unwrap();
                    for idx in bm.iter_ones() {
                        let matched_c = subset[idx];
                        assert_eq!(
                            ((matched_c as u32 >> bit) & 1) != 0,
                            want_one,
                            "bit {bit} cross-fold in singleton_chars: U+{:04X}",
                            matched_c as u32
                        );
                    }
                }
            }
        };

        check_block_bits(&singleton_chars, 10..21);
        let run_banded_bits = |shift: u32, bits: std::ops::Range<u32>| {
            let mut start = 0usize;
            while start < singleton_chars.len() {
                let key = (singleton_chars[start] as u32) >> shift;
                let mut end = start + 1;
                while end < singleton_chars.len() && ((singleton_chars[end] as u32) >> shift) == key
                {
                    end += 1;
                }
                check_block_bits(&singleton_chars[start..end], bits.clone());
                start = end;
            }
        };
        run_banded_bits(15, 5..10);
        run_banded_bits(13, 0..5);

        // 3. Exhaustively verify EVERY `interesting_chars` scalar against BOTH `cetra_query`'s
        //    `Expr::Like` (`regex (?i)`) AND `cetra_format::search_pack_rows`.
        let pb = ChunkPackBuilder::new([0u8; 16], PackWriteOptions::default());
        let mut pb_bytes = Vec::new();
        pb.finish(&mut pb_bytes).unwrap();
        let empty_pack = ChunkPackReader::open(Arc::new(SliceReader::new(pb_bytes))).unwrap();
        let inline_rows: Vec<PayloadRefRow> = interesting_strs
            .iter()
            .map(|s| PayloadRefRow::Inline(s.as_bytes().to_vec()))
            .collect();

        let mut mismatches = Vec::new();
        for &c in &interesting_chars {
            if !is_unicode_ilike_exact_parity_char(c) {
                continue;
            }
            let needle = c.to_string();
            let escaped = if matches!(c, '\\' | '%' | '_') {
                format!("\\{c}")
            } else {
                needle.clone()
            };
            let like_expr = Expr::Like {
                expr: Box::new(col_expr.clone()),
                pattern: Box::new(Expr::Literal(ScalarValue::Utf8(format!("%{escaped}%")))),
                escape: Some('\\'),
                case_insensitive: true,
                negated: false,
            };
            let bm_regex = eval_filter(&like_expr, &interesting_batch, &eval_ctx, None).unwrap();
            let mut got_regex: Vec<char> = bm_regex
                .iter_ones()
                .map(|idx| interesting_chars[idx])
                .collect();
            got_regex.sort_unstable();

            let mut expected = by_fold[&statam_fold(c)].clone();
            expected.sort_unstable();
            if got_regex != expected {
                mismatches.push(format!(
                    "U+{:04X} ({c:?}): regex={got_regex:?} statam_fold={expected:?}",
                    c as u32
                ));
                continue;
            }

            // Also cross-check actual `cetra_format::search_pack_rows` (`NeedleMatcher::UnicodeIlike` / `AsciiIlike`).
            let bm_statam =
                search_pack_rows(&empty_pack, &inline_rows, 0, needle.as_bytes(), true).unwrap();
            let mut got_statam: Vec<char> = bm_statam
                .iter_ones()
                .map(|idx| interesting_chars[idx])
                .collect();
            got_statam.sort_unstable();
            assert_eq!(
                got_statam, got_regex,
                "search_pack_rows vs regex parity mismatch for U+{:04X} ({c:?})",
                c as u32
            );
        }
        assert!(
            mismatches.is_empty(),
            "found {} bidirectional parity mismatches:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn take_rows_prunes_out_of_range_mini_blocks() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        // 4 mini-blocks of 16 rows each (all in 1 RG) with disjoint `start_time` windows:
        // MB 0: rows 0..16  -> t = 100..116
        // MB 1: rows 16..32 -> t = 200..216
        // MB 2: rows 32..48 -> t = 300..316
        // MB 3: rows 48..64 -> t = 400..416
        let mut spans_vec = Vec::with_capacity(64);
        for mb in 0..4_i64 {
            let base = (mb + 1) * 100;
            for offset in 0..16_i64 {
                let start = ns(5, base + offset);
                let mut s = span_row(
                    1,
                    u8::try_from(mb * 16 + offset + 1).unwrap(),
                    start,
                    start + 1,
                );
                s.name = format!("mb{mb}-row{offset}");
                spans_vec.push(s);
            }
        }
        let batch = span_rows(&spans_vec);
        let schema = FileTable::Spans.column_schema();

        let mut opts = crate::format_io::presets::write_options_for_table(
            FileTable::Spans,
            cetra_format::WriteProfile::L0Fast,
        );
        opts.sort_cols = crate::format_io::sort_col_indices(FileTable::Spans);
        opts.row_group_size = 64;
        opts.mini_block_size = 16;
        let mut writer = cetra_format::CetraWriter::new(
            Cursor::new(Vec::new()),
            Arc::new(crate::format_io::convert::to_format_schema(&schema).unwrap()),
            opts,
            None,
        )
        .unwrap();
        writer
            .write_batch(&crate::format_io::convert::to_format_batch(&batch).unwrap())
            .unwrap();
        let (cursor, stats, _) = writer.finish_into_inner().unwrap();
        let bytes = Bytes::from(cursor.into_inner());
        let (path, id) =
            crate::objects::Objects::table_file_path(FileTable::Spans, project(), day(5), 0);
        store
            .put(
                &ObjectPath::from(path.as_str()),
                PutPayload::from(bytes.clone()),
            )
            .await
            .unwrap();

        let rr = Arc::new(SliceReader::new(bytes.clone()));
        let reader = CetraReader::open(rr, None).unwrap();
        let meta = reader.meta().clone();
        assert_eq!(meta.rg_dir.len(), 1);
        assert_eq!(rg_blocks_in_meta(&meta, 0, 0).len(), 4);

        let file = Arc::new(FileMeta {
            id,
            table: FileTable::Spans,
            project: project(),
            day: day(5),
            level: 0,
            path,
            size: bytes.len() as u64,
            footer_size: u64::from(stats.hot_tail_bytes),
            rows: 64,
            min_time: ns(5, 100),
            max_time: ns(5, 415),
            min_ingest_time: ns(5, 101),
            max_ingest_time: ns(5, 416),
            fully_merged: false,
            deletions_applied_seq: 0,
            pack: None,
        });

        let start_col_idx = schema.index_of(spans::START_TIME).unwrap();
        let name_idx = schema.index_of(spans::NAME).unwrap();
        let lo = ns(5, 205);
        let hi_excl = ns(5, 210);
        let spec = ScanSpec {
            projection: Some(vec![start_col_idx, name_idx]),
            time_range: TimeRangeHint {
                min_ns: Some(lo),
                max_ns: Some(hi_excl - 1),
                around_ns: None,
            },
            filters: vec![
                Expr::Binary {
                    left: Box::new(Expr::Column {
                        index: start_col_idx,
                        name: spans::START_TIME.to_owned(),
                        data_type: DataType::TimestampNs { utc: true },
                    }),
                    op: BinaryOp::GtEq,
                    right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                        value: lo,
                        utc: true,
                    })),
                    data_type: DataType::Bool,
                },
                Expr::Binary {
                    left: Box::new(Expr::Column {
                        index: start_col_idx,
                        name: spans::START_TIME.to_owned(),
                        data_type: DataType::TimestampNs { utc: true },
                    }),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                        value: hi_excl,
                        utc: true,
                    })),
                    data_type: DataType::Bool,
                },
            ],
            ..ScanSpec::default()
        };

        let compiled =
            CompiledScanSpec::compile(FileTable::Spans, &schema, Arc::clone(&schema), &spec, false)
                .unwrap();
        let pruned_ranges =
            pre_prune_mb_row_ranges_in_memory(&meta, FileTable::Spans, &schema, &compiled).unwrap();
        assert_eq!(
            pruned_ranges,
            VecDeque::from([(16, 32)]),
            "only mini-block 1 (rows 16..32) overlaps [205, 210)"
        );

        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let source = CetraSource::new(
            StorageIo::from_store(store),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![file],
            Arc::from([]),
            cache,
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        )
        .with_chunk_to_batch_size();
        // `batch_size = 4 < max_mb_rows = 16`, forcing `FileScanCursor::TakeRows`.
        let mut ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        ctx.batch_size = 4;

        let batches = drain_source(&source, &spec, &ctx).unwrap();
        let mut got_names: Vec<String> = Vec::new();
        for b in &batches {
            let dense = b.compact(None).unwrap();
            let col = dense.column(1).unwrap();
            for r in 0..dense.num_rows() {
                let ScalarValue::Utf8(name) = col.get_scalar(r).unwrap() else {
                    panic!("expected utf8 span name");
                };
                got_names.push(name);
            }
        }
        assert_eq!(
            got_names,
            vec!["mb1-row5", "mb1-row6", "mb1-row7", "mb1-row8", "mb1-row9"]
        );
    }

    #[derive(Debug)]
    struct PathCountingStore {
        inner: Arc<InMemory>,
        get_ranges_by_path: Mutex<BTreeMap<String, Vec<Option<std::ops::Range<u64>>>>>,
    }

    impl PathCountingStore {
        fn new(inner: Arc<InMemory>) -> Self {
            Self {
                inner,
                get_ranges_by_path: Mutex::new(BTreeMap::new()),
            }
        }

        fn count_for(&self, path: &str) -> usize {
            self.get_ranges_by_path
                .lock()
                .unwrap()
                .get(path)
                .map_or(0, Vec::len)
        }

        fn ranges_for(&self, path: &str) -> Vec<Option<std::ops::Range<u64>>> {
            self.get_ranges_by_path
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .unwrap_or_default()
        }

        fn clear_counts(&self) {
            self.get_ranges_by_path.lock().unwrap().clear();
        }
    }

    impl fmt::Display for PathCountingStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "PathCountingStore")
        }
    }

    #[async_trait]
    impl ObjectStore for PathCountingStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            if !options.head {
                let bounded = match &options.range {
                    Some(object_store::GetRange::Bounded(r)) => Some(r.clone()),
                    _ => None,
                };
                self.get_ranges_by_path
                    .lock()
                    .unwrap()
                    .entry(location.to_string())
                    .or_default()
                    .push(bounded);
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjectPath,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: futures::stream::BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_cold_open_retains_cetra_and_pack_tails_eliminating_re_reads() {
        let inner = Arc::new(InMemory::new());
        let needle = "m7_unique_tail_needle";
        let mut rows = Vec::with_capacity(24);
        for i in 0..24_u16 {
            let mut s = span_row(i + 1, 0, ns(5, 10 + i64::from(i)), ns(5, 11 + i64::from(i)));
            s.name = format!("span-{i:02}");
            let input_pad = format!("in-{i:02}-{}", "a".repeat(1200));
            s.input = Some(input_pad);
            if i == 3 || i == 17 {
                s.output = Some(format!(
                    "out-{i:02}-{}-{needle}-{}",
                    "b".repeat(600),
                    "c".repeat(600)
                ));
            } else {
                s.output = Some(format!("out-{i:02}-{}", "d".repeat(1200)));
            }
            rows.push(s);
        }
        let batch = span_rows(&rows);
        let write_store: Arc<dyn ObjectStore> = Arc::clone(&inner) as Arc<dyn ObjectStore>;
        let file = put_l1_spans_with_pack(&write_store, day(5), &batch).await;
        let pack = file.pack.as_ref().expect("L1 spans must emit sibling pack");
        assert!(
            file.size < 192 * 1024,
            "expected small .cetra file (< 192 KiB), got {}",
            file.size
        );
        assert!(
            pack.size < 1024 * 1024,
            "expected small .ctpk pack (< 1 MiB), got {}",
            pack.size
        );

        let counting = Arc::new(PathCountingStore::new(Arc::clone(&inner)));
        let io = StorageIo::from_remote_store(Arc::clone(&counting) as Arc<dyn ObjectStore>);
        assert!(!io.has_read_cache());

        let schema = FileTable::Spans.column_schema();
        let name_idx = schema.index_of(spans::NAME).unwrap();
        let out_idx = schema.index_of(spans::OUTPUT).unwrap();

        let like_output = Expr::Like {
            expr: Box::new(Expr::Column {
                index: out_idx,
                name: spans::OUTPUT.to_owned(),
                data_type: DataType::Utf8,
            }),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8(format!("%{needle}%")))),
            escape: Some('\\'),
            case_insensitive: false,
            negated: false,
        };
        let spec = ScanSpec {
            projection: Some(vec![name_idx]),
            filters: vec![like_output],
            substrings: vec![vec![SubstringHint {
                column: spans::OUTPUT.to_owned(),
                needle: needle.to_owned(),
                case_insensitive: false,
            }]],
            ..ScanSpec::default()
        };

        let collect_names = |batches: &[Batch]| -> Vec<String> {
            let mut names = Vec::new();
            for b in batches {
                for r in b.selection().to_indices(b.raw_len()).unwrap() {
                    let ScalarValue::Utf8(s) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                    else {
                        panic!("expected Utf8 span name");
                    };
                    names.push(s);
                }
            }
            names.sort();
            names
        };

        // 1. Cold substring scan on empty MetadataCache: 1 GET on .cetra, 1 GET on .ctpk.
        let cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let source = CetraSource::new(
            io.clone(),
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::clone(&cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());

        let cold_batches = drain_source(&source, &spec, &ctx).unwrap();
        let cold_names = collect_names(&cold_batches);
        assert_eq!(cold_names, vec!["span-03".to_owned(), "span-17".to_owned()]);

        let cached_meta = cache
            .get_cetra(file.id)
            .expect("cold scan must populate MetadataCache for .cetra");
        let hint = cached_meta
            .pack_hint(pack.id)
            .expect("pack_hint must be present on L1 spans meta");
        assert!(hint.ts03_len > 0, "indexed pack must have ts03_len > 0");
        assert!(
            hint.inline_toc.is_none(),
            "indexed pack must not carry inline_toc so ChunkPackReader::open_with_tail_hint runs"
        );
        assert!(
            cache.get_pack(pack.id).is_some(),
            "cold scan must populate MetadataCache for .ctpk"
        );

        assert_eq!(
            counting.count_for(&file.path),
            1,
            "cold remote scan on <192 KiB .cetra must issue exactly 1 GET (0 data block re-reads)"
        );
        assert_eq!(
            counting.count_for(&pack.path),
            1,
            "cold remote scan on <1 MiB .ctpk must issue exactly 1 GET (0 Dict/TS03/PB02/Frame re-reads)"
        );

        // 2. Cold take_rows projecting spans::OUTPUT on a fresh empty MetadataCache inside
        //    spawn_blocking: 1 GET on .cetra, 1 GET on .ctpk.
        counting.clear_counts();
        let take_cache = Arc::new(MetadataCache::new(4 * 1024 * 1024));
        let take_source = CetraSource::new(
            io,
            FileTable::Spans,
            Arc::clone(&schema),
            vec![Arc::clone(&file)],
            Arc::from([]),
            Arc::clone(&take_cache),
            Suspects::new(Arc::new(VerifyQueue::default())),
            tokio::runtime::Handle::current(),
        );
        let take_ctx = make_exec_ctx(64 * 1024 * 1024, CancelToken::new());
        let take_batches = tokio::task::spawn_blocking(move || {
            let mut take_res = take_ctx.pool.register("test_cold_take", false);
            let out = take_source
                .take_rows(&[(0, 3), (0, 17)], &[out_idx], &take_ctx, &mut take_res)
                .unwrap();
            drop(take_res);
            out
        })
        .await
        .unwrap();
        let mut take_outputs = Vec::new();
        for b in &take_batches {
            for r in b.selection().to_indices(b.raw_len()).unwrap() {
                let ScalarValue::Utf8(s) = b.column(0).unwrap().get_scalar(r as usize).unwrap()
                else {
                    panic!("expected Utf8 output column");
                };
                assert!(s.contains(needle));
                take_outputs.push(s);
            }
        }
        assert_eq!(take_outputs.len(), 2);
        assert_eq!(
            counting.count_for(&file.path),
            1,
            "cold remote take_rows on <192 KiB .cetra must issue exactly 1 GET"
        );
        assert_eq!(
            counting.count_for(&pack.path),
            1,
            "cold remote take_rows on <1 MiB .ctpk must issue exactly 1 GET"
        );

        // 3. Second warm scan on the populated MetadataCache: hits cache, 0 .cetra tail re-open
        //    GETs, and exact row parity.
        counting.clear_counts();
        let hits_before = cache.hits();
        let misses_before = cache.misses();
        let warm_batches = drain_source(&source, &spec, &ctx).unwrap();
        let warm_names = collect_names(&warm_batches);
        assert_eq!(warm_names, cold_names);
        assert!(
            cache.hits() >= hits_before + 2,
            "warm scan must hit MetadataCache for both .cetra and .ctpk (before={hits_before}, after={})",
            cache.hits()
        );
        assert_eq!(
            cache.misses(),
            misses_before,
            "warm scan must not incur any MetadataCache misses"
        );
        for range in counting.ranges_for(&file.path) {
            let r = range.expect("warm scan GETs on .cetra must be bounded ranges");
            assert!(
                r.end <= cached_meta.hot_tail_start,
                "warm scan must not re-read .cetra Hot Tail [{}, {}): saw GET {r:?}",
                cached_meta.hot_tail_start,
                file.size
            );
        }
    }
}
