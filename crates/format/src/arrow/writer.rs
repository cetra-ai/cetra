//! Streaming Arrow [`RecordBatch`] writer (`ArrowCetraWriter`) over [`CetraWriter`].
//!
//! The writer defaults to a single self-contained `.cetra` file (`PackMode::Embedded`) that
//! embeds the Arrow schema (`arrow_schema_ipc`). Payload columns (`ExternalPayload`) are chosen
//! by [`PayloadColumnPolicy`]: `Auto` samples the first batches and promotes long `Utf8`/`Binary`
//! columns and shredded `Struct`/`List<Struct>` leaves; `Explicit` and `None` skip sampling.
//!
//! Sampling buffers the first batches in memory until a row or byte threshold is reached, then
//! the inner [`CetraWriter`] is created with the resolved `payload_cols` and the buffered batches
//! are drained into it, so no data is written before the policy is decided.

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::{Schema, SchemaRef};

use super::schema::{arrow_schema_to_format, encode_arrow_schema_ipc};
use super::to_format::record_batch_to_decoded_batch;
use crate::bitmap::Bitmap;
use crate::codec::WriteProfile;
use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn};
use crate::error::FormatError;
use crate::payload::pack::ChunkPackBuilder;
use crate::reader::CetraFileMeta;
use crate::types::{FormatField, FormatSchema, PhysicalType, ScalarValue};
use crate::writer::{
    CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions, WriteStats, validate_write_options,
};

/// Tuning parameters for automatic `ExternalPayload` column detection in [`ArrowCetraWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadHeuristicConfig {
    /// Maximum rows to buffer/sample before finalizing `payload_cols` (default: `4_096`; `0` disables this limit).
    pub sample_rows: usize,
    /// Maximum decoded bytes (`DecodedBatch::memory_bytes()`) to buffer/sample before finalizing
    /// `payload_cols` (default: `4 * 1024 * 1024`; `0` disables this limit).
    /// When both `sample_rows == 0` and `sample_bytes == 0`, no sampling occurs and the writer
    /// initializes eagerly with `include` only.
    pub sample_bytes: usize,
    /// Promote an eligible `Utf8`/`Binary` column or shredded struct leaf when mean non-null byte
    /// length `>= min_mean_bytes` (default: `512`).
    pub min_mean_bytes: usize,
    /// Long-tail promotion: also promote when max non-null byte length `>= min_max_bytes` AND
    /// mean non-null byte length `>= min_long_tail_mean_bytes` (default: `2_048` / `128`).
    pub min_max_bytes: usize,
    /// Minimum mean non-null byte length paired with `min_max_bytes` (default: `128`).
    pub min_long_tail_mean_bytes: usize,
    /// Minimum non-null values observed before auto-promotion triggers (default: `1`; always
    /// requires at least `1` non-null value even if set to `0`).
    pub min_sampled_non_null: usize,
    /// Also inspect shredded `Struct` and `List<...<Struct>>` `Utf8`/`Binary` leaves via dotted paths
    /// such as `"messages.content"` (default: `true`).
    pub include_nested_struct_leaves: bool,
    /// In `WriteProfile::L1Compact`, automatically add resolved `Utf8` payload columns (both
    /// `include` and auto-promoted) to `narrow_trigram_cols` so inline-payload substring searches
    /// stay indexed (default: `true`).
    pub auto_narrow_trigram: bool,
}

impl Default for PayloadHeuristicConfig {
    fn default() -> Self {
        Self {
            sample_rows: 4_096,
            sample_bytes: 4 * 1024 * 1024,
            min_mean_bytes: 512,
            min_max_bytes: 2_048,
            min_long_tail_mean_bytes: 128,
            min_sampled_non_null: 1,
            include_nested_struct_leaves: true,
            auto_narrow_trigram: true,
        }
    }
}

/// Controls how [`ArrowCetraWriter`] selects `ExternalPayload` columns (overwriting `write.payload_cols`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadColumnPolicy {
    /// Sample initial batch(es) and auto-promote eligible `Utf8`/`Binary` top-level columns and
    /// shredded `Struct`/`List<...<Struct>>` leaves, honoring explicit `include` (always promoted
    /// if eligible) and `exclude` (never auto-promoted; matches exact top-level names, exact
    /// dotted leaf paths, and struct prefixes so `"messages"` excludes `"messages.*"` and
    /// `"messages.meta"` excludes `"messages.meta.*"`).
    Auto {
        /// Sampling thresholds and promotion rules.
        config: PayloadHeuristicConfig,
        /// Names always promoted when eligible.
        include: Vec<String>,
        /// Names and struct prefixes never auto-promoted.
        exclude: Vec<String>,
    },
    /// Promote only these exact column names or dotted shredded-struct leaf paths (no sampling).
    Explicit(Vec<String>),
    /// Disable `ExternalPayload` promotion (no sampling).
    None,
}

impl PayloadColumnPolicy {
    /// `Auto` with the default [`PayloadHeuristicConfig`] and no overrides.
    pub fn auto() -> Self {
        Self::auto_with_config(PayloadHeuristicConfig::default())
    }

    /// `Auto` with `config` and no overrides.
    pub fn auto_with_config(config: PayloadHeuristicConfig) -> Self {
        Self::Auto {
            config,
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }

    /// `Explicit` with `cols` (exact names or dotted shredded leaf paths).
    pub fn explicit(cols: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Explicit(cols.into_iter().map(Into::into).collect())
    }

    /// `None`: no `ExternalPayload` columns.
    pub fn none() -> Self {
        Self::None
    }
}

impl Default for PayloadColumnPolicy {
    fn default() -> Self {
        Self::auto()
    }
}

/// Configuration for [`ArrowCetraWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowWriteOptions {
    /// Underlying [`WriteOptions`]. Defaults to `PackMode::Embedded(EmbeddedPackOptions::default())`
    /// for `WriteProfile::L1Compact` and `PackMode::LocalL0` for `WriteProfile::L0Fast`.
    pub write: WriteOptions,
    /// Payload-column selection policy (default: `PayloadColumnPolicy::auto()`).
    pub payload_policy: PayloadColumnPolicy,
    /// When `true` (default), encodes `schema` via [`encode_arrow_schema_ipc`] and stores it in
    /// `write.arrow_schema_ipc` (`FLAG_HAS_ARROW_SCHEMA`). When `false`, sets `write.arrow_schema_ipc = None`.
    pub write_arrow_schema_ipc: bool,
}

impl ArrowWriteOptions {
    /// Creates options for `profile`: `L1Compact` uses `PackMode::Embedded(EmbeddedPackOptions::default())`
    /// (single-file self-contained `.cetra` default); `L0Fast` uses `PackMode::LocalL0`.
    pub fn new(profile: WriteProfile) -> Self {
        let mut write = WriteOptions::new(profile);
        if profile == WriteProfile::L1Compact {
            write.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
        }
        Self {
            write,
            payload_policy: PayloadColumnPolicy::auto(),
            write_arrow_schema_ipc: true,
        }
    }

    /// Sets the pack mode of the underlying [`WriteOptions`].
    pub fn with_pack_mode(mut self, pack_mode: PackMode) -> Self {
        self.write.pack_mode = pack_mode;
        self
    }

    /// Sets the payload-column selection policy.
    pub fn with_payload_policy(mut self, policy: PayloadColumnPolicy) -> Self {
        self.payload_policy = policy;
        self
    }

    /// Enables or disables encapsulated `arrow_schema_ipc` emission.
    pub fn with_arrow_schema_ipc(mut self, enabled: bool) -> Self {
        self.write_arrow_schema_ipc = enabled;
        self
    }
}

impl Default for ArrowWriteOptions {
    fn default() -> Self {
        Self::new(WriteProfile::L1Compact)
    }
}

/// Pack builder handed to the inner [`CetraWriter`]: borrowed for `new`, owned for `new_with_owned_pack`.
enum PackTarget<'a, PW: Write> {
    Borrowed(&'a mut ChunkPackBuilder<PW>),
    Owned(Box<ChunkPackBuilder<PW>>),
}

/// One path that auto-sampling may promote: a top-level `Utf8`/`Binary` column (no steps) or a
/// shredded leaf reached from `root_col` through `steps`.
struct SamplingCandidate {
    path: String,
    root_col: usize,
    steps: Vec<StructStep>,
}

/// One navigation step from a shredded root column to a leaf: a list level or a struct child.
#[derive(Clone, Copy)]
enum StructStep {
    List,
    Field(usize),
}

/// Running statistics of one candidate over the sampled rows that are visible (not masked by a
/// null parent).
#[derive(Default)]
struct LeafStats {
    non_null_count: u64,
    total_bytes: u64,
    max_bytes: usize,
}

impl LeafStats {
    /// Adds the statistics of one batch's walk (`other`) to these running totals.
    fn merge(&mut self, other: &LeafStats) {
        self.non_null_count = self.non_null_count.saturating_add(other.non_null_count);
        self.total_bytes = self.total_bytes.saturating_add(other.total_bytes);
        self.max_bytes = self.max_bytes.max(other.max_bytes);
    }
}

struct SamplingState<'a, W: Write, PW: Write> {
    out: W,
    pack_target: Option<PackTarget<'a, PW>>,
    write_options: WriteOptions,
    config: PayloadHeuristicConfig,
    include: Vec<String>,
    utf8_paths: HashSet<String>,
    candidates: Vec<SamplingCandidate>,
    stats: Vec<LeafStats>,
    buffered: Vec<DecodedBatch>,
    sampled_rows: usize,
    sampled_bytes: usize,
    pack_id_override: Option<[u8; 16]>,
}

enum WriterState<'a, W: Write, PW: Write> {
    Sampling(Box<SamplingState<'a, W, PW>>),
    /// The inner writer is boxed so the enum stays small next to `Sampling` and `Failed`.
    Writing {
        writer: Box<CetraWriter<'a, W, PW>>,
        resolved_payload_cols: Vec<String>,
    },
    /// Entered while a flush is in progress (the previous state was moved out). Stays here if the
    /// flush fails, so later calls return an error instead of touching partial state.
    Failed,
}

fn failed_error() -> FormatError {
    FormatError::Corrupt {
        reason: "arrow writer used after flush failure",
    }
}

/// Streaming Arrow [`RecordBatch`] writer wrapping [`CetraWriter`] (non-`Seek` `W: Write`).
pub struct ArrowCetraWriter<'a, W: Write, PW: Write = std::io::Cursor<Vec<u8>>> {
    schema: SchemaRef,
    format_schema: Arc<FormatSchema>,
    state: WriterState<'a, W, PW>,
}

impl<W: Write, PW: Write> fmt::Debug for ArrowCetraWriter<'_, W, PW> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut dbg = f.debug_struct("ArrowCetraWriter");
        dbg.field("num_columns", &self.schema.fields().len());
        match &self.state {
            WriterState::Sampling(s) => dbg
                .field("state", &"Sampling")
                .field("buffered_batches", &s.buffered.len())
                .field("sampled_rows", &s.sampled_rows)
                .field("sampled_bytes", &s.sampled_bytes),
            WriterState::Writing { .. } => dbg.field("state", &"Writing"),
            WriterState::Failed => dbg.field("state", &"Failed"),
        };
        dbg.finish()
    }
}

impl<'a, W: Write> ArrowCetraWriter<'a, W, std::io::Cursor<Vec<u8>>> {
    /// Creates a streaming Arrow writer over `out` that borrows an optional external pack builder.
    ///
    /// Schema, option and pack validation happen here; sampling-related errors surface on the
    /// first flush (or on `write_batch` for schema mismatches).
    pub fn new(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack_builder: Option<&'a mut ChunkPackBuilder>,
    ) -> Result<Self, FormatError> {
        Self::new_inner(out, schema, options, pack_builder.map(PackTarget::Borrowed))
    }
}

impl<W: Write, PW: Write> ArrowCetraWriter<'static, W, PW> {
    /// Creates a `'static` Arrow writer that owns its optional [`ChunkPackBuilder`].
    ///
    /// When `options.write.pack_id` is `None` and `pack` is `Some`, the pack's id is used.
    pub fn new_with_owned_pack(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack: Option<ChunkPackBuilder<PW>>,
    ) -> Result<Self, FormatError> {
        Self::new_inner(
            out,
            schema,
            options,
            pack.map(|p| PackTarget::Owned(Box::new(p))),
        )
    }
}

impl<'a, W: Write, PW: Write> ArrowCetraWriter<'a, W, PW> {
    fn new_inner(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack_target: Option<PackTarget<'a, PW>>,
    ) -> Result<Self, FormatError> {
        let format_schema = Arc::new(arrow_schema_to_format(schema.as_ref())?);
        if format_schema.is_empty() {
            return Err(FormatError::SchemaMismatch {
                reason: "schema must contain at least one field",
            });
        }
        let ArrowWriteOptions {
            mut write,
            payload_policy,
            write_arrow_schema_ipc,
        } = options;
        write.arrow_schema_ipc = if write_arrow_schema_ipc {
            Some(encode_arrow_schema_ipc(schema.as_ref())?)
        } else {
            None
        };
        validate_write_options(format_schema.len(), &write, pack_target.is_some())?;
        if let Some(PackTarget::Owned(pb)) = pack_target.as_ref() {
            match write.pack_id {
                None => write.pack_id = Some(pb.pack_id()),
                Some(id) if id != pb.pack_id() => {
                    return Err(FormatError::SchemaMismatch {
                        reason: "WriteOptions::pack_id does not match owned ChunkPackBuilder::pack_id",
                    });
                }
                Some(_) => {}
            }
        }

        let state = match payload_policy {
            PayloadColumnPolicy::Explicit(cols) => {
                let cols = dedup_names(cols);
                write.payload_cols = cols.clone();
                WriterState::Writing {
                    writer: construct_cetra_writer(
                        out,
                        Arc::clone(&format_schema),
                        write,
                        pack_target,
                    )?,
                    resolved_payload_cols: cols,
                }
            }
            PayloadColumnPolicy::None => {
                write.payload_cols.clear();
                WriterState::Writing {
                    writer: construct_cetra_writer(
                        out,
                        Arc::clone(&format_schema),
                        write,
                        pack_target,
                    )?,
                    resolved_payload_cols: Vec::new(),
                }
            }
            PayloadColumnPolicy::Auto {
                config,
                include,
                exclude,
            } => {
                let include = dedup_names(include);
                validate_auto_include(&format_schema, &write, &include)?;
                let discovered =
                    discover_candidates(&format_schema, &write, &config, &include, &exclude);
                if discovered.candidates.is_empty()
                    || (config.sample_rows == 0 && config.sample_bytes == 0)
                {
                    write.payload_cols = include.clone();
                    add_auto_narrow_trigram(&mut write, &config, &include, &discovered.utf8_paths);
                    WriterState::Writing {
                        writer: construct_cetra_writer(
                            out,
                            Arc::clone(&format_schema),
                            write,
                            pack_target,
                        )?,
                        resolved_payload_cols: include,
                    }
                } else {
                    let stats = discovered
                        .candidates
                        .iter()
                        .map(|_| LeafStats::default())
                        .collect();
                    WriterState::Sampling(Box::new(SamplingState {
                        out,
                        pack_target,
                        write_options: write,
                        config,
                        include,
                        utf8_paths: discovered.utf8_paths,
                        candidates: discovered.candidates,
                        stats,
                        buffered: Vec::new(),
                        sampled_rows: 0,
                        sampled_bytes: 0,
                        pack_id_override: None,
                    }))
                }
            }
        };
        Ok(Self {
            schema,
            format_schema,
            state,
        })
    }

    /// Sets or updates the external `.ctpk` `pack_id` recorded in `FileSchemaMeta` (matching
    /// [`CetraWriter::set_pack_id`]; no-op if the writer is in the `Failed` state).
    pub fn set_pack_id(&mut self, pack_id: [u8; 16]) {
        match &mut self.state {
            WriterState::Sampling(s) => s.pack_id_override = Some(pack_id),
            WriterState::Writing { writer, .. } => writer.set_pack_id(pack_id),
            WriterState::Failed => {}
        }
    }

    /// The Arrow schema every written batch must match.
    pub fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The Cetra schema derived from [`Self::schema`].
    pub fn format_schema(&self) -> &Arc<FormatSchema> {
        &self.format_schema
    }

    /// The resolved `payload_cols` once the inner [`CetraWriter`] has been initialized
    /// (`None` while still sampling or if `Failed`).
    pub fn resolved_payload_cols(&self) -> Option<&[String]> {
        match &self.state {
            WriterState::Writing {
                resolved_payload_cols,
                ..
            } => Some(resolved_payload_cols.as_slice()),
            WriterState::Sampling(_) | WriterState::Failed => None,
        }
    }

    /// Appends `batch` to the stream. Its schema must equal [`Self::schema`].
    pub fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), FormatError> {
        if matches!(self.state, WriterState::Failed) {
            return Err(failed_error());
        }
        check_arrow_schema(&self.schema, batch.schema_ref())?;
        let decoded = record_batch_to_decoded_batch(batch, &self.format_schema)?;
        if batch.num_rows() == 0 {
            return Ok(());
        }
        let flush = match &mut self.state {
            WriterState::Writing { writer, .. } => return writer.write_batch(&decoded),
            WriterState::Sampling(s) => {
                // Walk into scratch statistics and merge only after every candidate succeeded, so a
                // failing walk leaves `s.stats` as it was before this (unbuffered) batch.
                let mut batch_stats: Vec<LeafStats> =
                    s.candidates.iter().map(|_| LeafStats::default()).collect();
                for (cand, st) in s.candidates.iter().zip(batch_stats.iter_mut()) {
                    let col = decoded
                        .column(cand.root_col)
                        .ok_or(FormatError::InvalidBatch {
                            reason: "candidate column index out of bounds",
                        })?;
                    walk_shredded_struct_column(col, &cand.steps, None, st)?;
                }
                for (total, batch) in s.stats.iter_mut().zip(&batch_stats) {
                    total.merge(batch);
                }
                s.sampled_rows = s.sampled_rows.saturating_add(batch.num_rows());
                s.sampled_bytes = s.sampled_bytes.saturating_add(decoded.memory_bytes());
                s.buffered.push(decoded);
                (s.config.sample_rows > 0 && s.sampled_rows >= s.config.sample_rows)
                    || (s.config.sample_bytes > 0 && s.sampled_bytes >= s.config.sample_bytes)
            }
            WriterState::Failed => return Err(failed_error()),
        };
        if flush {
            self.flush_sampling_to_writer()?;
        }
        Ok(())
    }

    /// Resolves `payload_cols` from the sampled statistics, creates the inner [`CetraWriter`] and
    /// drains the buffered batches into it. On error the state is `Failed`.
    fn flush_sampling_to_writer(&mut self) -> Result<(), FormatError> {
        let state = std::mem::replace(&mut self.state, WriterState::Failed);
        let WriterState::Sampling(s) = state else {
            self.state = state;
            return Ok(());
        };
        let SamplingState {
            out,
            pack_target,
            mut write_options,
            config,
            include,
            utf8_paths,
            candidates,
            stats,
            buffered,
            pack_id_override,
            ..
        } = *s;

        let mut payload_cols = include;
        for (cand, st) in candidates.iter().zip(stats.iter()) {
            if st.non_null_count == 0 || st.non_null_count < config.min_sampled_non_null as u64 {
                continue;
            }
            let mean = st.total_bytes / st.non_null_count;
            let long_mean = mean >= config.min_mean_bytes as u64;
            let long_tail = st.max_bytes >= config.min_max_bytes
                && mean >= config.min_long_tail_mean_bytes as u64;
            if (long_mean || long_tail) && !payload_cols.contains(&cand.path) {
                payload_cols.push(cand.path.clone());
            }
        }
        write_options.payload_cols = payload_cols.clone();
        add_auto_narrow_trigram(&mut write_options, &config, &payload_cols, &utf8_paths);

        let mut writer = construct_cetra_writer(
            out,
            Arc::clone(&self.format_schema),
            write_options,
            pack_target,
        )?;
        if let Some(pid) = pack_id_override {
            writer.set_pack_id(pid);
        }
        // Each batch is freed as soon as it is written, not after the whole drain.
        for batch in buffered {
            writer.write_batch(&batch)?;
        }
        self.state = WriterState::Writing {
            writer,
            resolved_payload_cols: payload_cols,
        };
        Ok(())
    }

    /// Returns the inner writer, flushing any pending sample first.
    fn into_inner_writer(mut self) -> Result<CetraWriter<'a, W, PW>, FormatError> {
        if matches!(self.state, WriterState::Sampling(_)) {
            self.flush_sampling_to_writer()?;
        }
        match self.state {
            WriterState::Writing { writer, .. } => Ok(*writer),
            WriterState::Sampling(_) | WriterState::Failed => Err(failed_error()),
        }
    }

    /// Finishes the `.cetra` file (see [`CetraWriter::finish`]).
    pub fn finish(self) -> Result<WriteStats, FormatError> {
        self.into_inner_writer()?.finish()
    }

    /// Finishes the file and returns `(out, stats, owned_pack_builder)`.
    #[allow(clippy::type_complexity)]
    pub fn finish_into_inner(
        self,
    ) -> Result<(W, WriteStats, Option<ChunkPackBuilder<PW>>), FormatError> {
        self.into_inner_writer()?.finish_into_inner()
    }

    /// Finishes the file and returns `(out, stats, file_meta, owned_pack_builder)`.
    #[allow(clippy::type_complexity)]
    pub fn finish_with_meta(
        self,
    ) -> Result<(W, WriteStats, CetraFileMeta, Option<ChunkPackBuilder<PW>>), FormatError> {
        self.into_inner_writer()?.finish_with_meta()
    }
}

/// Builds the inner [`CetraWriter`] for whichever pack target the writer was given.
fn construct_cetra_writer<'a, W: Write, PW: Write>(
    out: W,
    schema: Arc<FormatSchema>,
    options: WriteOptions,
    pack_target: Option<PackTarget<'a, PW>>,
) -> Result<Box<CetraWriter<'a, W, PW>>, FormatError> {
    let writer = match pack_target {
        Some(PackTarget::Borrowed(pb)) => {
            CetraWriter::new_with_borrowed_pack(out, schema, options, Some(pb))?
        }
        Some(PackTarget::Owned(pb)) => {
            CetraWriter::new_with_owned_pack_scoped(out, schema, options, Some(*pb))?
        }
        None => CetraWriter::new_with_borrowed_pack(out, schema, options, None)?,
    };
    Ok(Box::new(writer))
}

/// Keeps the first occurrence of each name.
fn dedup_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Rejects an explicit `include` column that is a sort, bloom or hot-bloom column.
fn validate_auto_include(
    format: &FormatSchema,
    write: &WriteOptions,
    include: &[String],
) -> Result<(), FormatError> {
    for name in include {
        let Some(idx) = format.index_of(name) else {
            continue;
        };
        let is_text = matches!(
            format.fields()[idx].data_type,
            PhysicalType::Utf8 | PhysicalType::Binary
        );
        let blocked = write.sort_cols.iter().any(|&sc| sc as usize == idx)
            || write.bloom_cols.contains(name)
            || write.hot_bloom_col.as_deref() == Some(name.as_str());
        if is_text && blocked {
            return Err(FormatError::SchemaMismatch {
                reason: "auto payload include column is a sort, bloom or hot-bloom column",
            });
        }
    }
    Ok(())
}

/// Adds resolved `Utf8` payload columns to `narrow_trigram_cols` under `auto_narrow_trigram`.
fn add_auto_narrow_trigram(
    write: &mut WriteOptions,
    config: &PayloadHeuristicConfig,
    payload_cols: &[String],
    utf8_paths: &HashSet<String>,
) {
    if !config.auto_narrow_trigram || write.profile != WriteProfile::L1Compact {
        return;
    }
    for path in payload_cols {
        if utf8_paths.contains(path) && !write.narrow_trigram_cols.contains(path) {
            write.narrow_trigram_cols.push(path.clone());
        }
    }
}

/// Rejects a batch whose Arrow schema differs from the writer's schema.
fn check_arrow_schema(expected: &SchemaRef, got: &Schema) -> Result<(), FormatError> {
    let same = expected.fields().len() == got.fields().len()
        && expected
            .fields()
            .iter()
            .zip(got.fields().iter())
            .all(|(e, g)| {
                e.name() == g.name()
                    && e.data_type() == g.data_type()
                    && e.is_nullable() == g.is_nullable()
            });
    if same {
        Ok(())
    } else {
        Err(FormatError::SchemaMismatch {
            reason: "record batch Arrow schema does not match writer schema",
        })
    }
}

/// Candidate paths found by walking the schema.
#[derive(Default)]
struct Discovered {
    candidates: Vec<SamplingCandidate>,
    utf8_paths: HashSet<String>,
}

/// Name sets that gate candidate eligibility.
struct DiscoverCtx<'a> {
    config: &'a PayloadHeuristicConfig,
    include: HashSet<&'a str>,
    exclude: HashSet<&'a str>,
    blocked: HashSet<&'a str>,
    blocked_top: HashSet<usize>,
}

impl DiscoverCtx<'_> {
    /// Whether `path` may be auto-promoted (not already included, excluded, blocked, or under an
    /// excluded struct prefix). `top_idx` is the top-level column index for top-level paths.
    fn eligible(&self, path: &str, excluded: bool, top_idx: Option<usize>) -> bool {
        !excluded
            && !self.include.contains(path)
            && !self.exclude.contains(path)
            && !self.blocked.contains(path)
            && top_idx.is_none_or(|idx| !self.blocked_top.contains(&idx))
    }
}

/// Walks every top-level column and collects `Utf8` paths and auto-promotion candidates.
fn discover_candidates(
    format: &FormatSchema,
    write: &WriteOptions,
    config: &PayloadHeuristicConfig,
    include: &[String],
    exclude: &[String],
) -> Discovered {
    let mut blocked: HashSet<&str> = write.bloom_cols.iter().map(String::as_str).collect();
    if let Some(hot) = write.hot_bloom_col.as_deref() {
        blocked.insert(hot);
    }
    let ctx = DiscoverCtx {
        config,
        include: include.iter().map(String::as_str).collect(),
        exclude: exclude.iter().map(String::as_str).collect(),
        blocked,
        blocked_top: write.sort_cols.iter().map(|&sc| sc as usize).collect(),
    };
    let mut out = Discovered::default();
    for (idx, field) in format.fields().iter().enumerate() {
        let name = field.name.as_str();
        match &field.data_type {
            PhysicalType::Utf8 | PhysicalType::Binary => {
                if field.data_type == PhysicalType::Utf8 {
                    out.utf8_paths.insert(name.to_owned());
                }
                if ctx.eligible(name, false, Some(idx)) {
                    out.candidates.push(SamplingCandidate {
                        path: name.to_owned(),
                        root_col: idx,
                        steps: Vec::new(),
                    });
                }
            }
            other => {
                let excluded = ctx.exclude.contains(name);
                walk_shredded_type(format, &ctx, &mut out, idx, other, name, &[], excluded);
            }
        }
    }
    out
}

/// Peels any `List` chain around a `Struct`, returning the list depth and the struct's fields.
fn peel_struct(mut dt: &PhysicalType) -> Option<(usize, &[FormatField])> {
    let mut depth = 0usize;
    while let PhysicalType::List(inner) = dt {
        depth += 1;
        dt = inner;
    }
    match dt {
        PhysicalType::Struct(fields) => Some((depth, fields.as_slice())),
        _ => None,
    }
}

/// Visits the struct children of a shredded column of type `dt` rooted at top-level `root_col`.
/// `prefix` is the dotted path of `dt`, `steps` reach `dt` from the root column, and `excluded`
/// says whether an ancestor struct prefix is excluded.
#[allow(clippy::too_many_arguments)]
fn walk_shredded_type(
    format: &FormatSchema,
    ctx: &DiscoverCtx<'_>,
    out: &mut Discovered,
    root_col: usize,
    dt: &PhysicalType,
    prefix: &str,
    steps: &[StructStep],
    excluded: bool,
) {
    let Some((depth, children)) = peel_struct(dt) else {
        return;
    };
    let mut base = steps.to_vec();
    base.extend(std::iter::repeat_n(StructStep::List, depth));
    for (fi, child) in children.iter().enumerate() {
        let dotted = format!("{prefix}.{}", child.name);
        let mut child_steps = base.clone();
        child_steps.push(StructStep::Field(fi));
        match &child.data_type {
            PhysicalType::Utf8 | PhysicalType::Binary => {
                let unshadowed = format.index_of(&dotted).is_none();
                if !unshadowed {
                    continue;
                }
                if child.data_type == PhysicalType::Utf8 {
                    out.utf8_paths.insert(dotted.clone());
                }
                if ctx.config.include_nested_struct_leaves && ctx.eligible(&dotted, excluded, None)
                {
                    out.candidates.push(SamplingCandidate {
                        path: dotted,
                        root_col,
                        steps: child_steps,
                    });
                }
            }
            other => {
                let child_excluded = excluded || ctx.exclude.contains(dotted.as_str());
                walk_shredded_type(
                    format,
                    ctx,
                    out,
                    root_col,
                    other,
                    &dotted,
                    &child_steps,
                    child_excluded,
                );
            }
        }
    }
}

/// Whether row `row` is visible through the optional parent mask.
fn row_active(active: Option<&Bitmap>, row: usize) -> bool {
    active.is_none_or(|bm| bm.get(row))
}

/// Byte length of the value at `row` of a `Utf8`/`Binary` buffer, or `None` for other types.
fn value_byte_len(data: &DecodedFlat, row: usize) -> Option<usize> {
    match data {
        DecodedFlat::Utf8Raw(b) => b.get_bytes(row).map(<[u8]>::len),
        DecodedFlat::Utf8(b) => b.get_bytes(row).map(<[u8]>::len),
        DecodedFlat::Binary(b) => b.get(row).map(<[u8]>::len),
        _ => None,
    }
}

/// Adds `count` non-null values of `byte_len` bytes each to `stats`.
fn add_stats(stats: &mut LeafStats, count: u64, byte_len: usize) {
    if count == 0 {
        return;
    }
    stats.non_null_count = stats.non_null_count.saturating_add(count);
    stats.total_bytes = stats
        .total_bytes
        .saturating_add(count.saturating_mul(byte_len as u64));
    stats.max_bytes = stats.max_bytes.max(byte_len);
}

/// Intersects two optional validity masks.
fn intersect_masks(a: Option<&Bitmap>, b: Option<&Bitmap>) -> Result<Option<Bitmap>, FormatError> {
    match (a, b) {
        (Some(a), Some(b)) => Ok(Some(a.and(b)?)),
        (Some(a), None) => Ok(Some(a.clone())),
        (None, Some(b)) => Ok(Some(b.clone())),
        (None, None) => Ok(None),
    }
}

/// Accumulates statistics for the leaf values of `col` that are visible through `active`.
fn accumulate_column_stats(
    col: &DecodedColumn,
    active: Option<&Bitmap>,
    stats: &mut LeafStats,
) -> Result<(), FormatError> {
    match col {
        DecodedColumn::Flat(f) => {
            for row in 0..f.len() {
                if !row_active(active, row) || f.is_null(row) {
                    continue;
                }
                if let Some(n) = value_byte_len(f.data(), row) {
                    add_stats(stats, 1, n);
                }
            }
        }
        DecodedColumn::Const { value, len } => {
            let byte_len = match value {
                ScalarValue::Utf8(s) => Some(s.len()),
                ScalarValue::Binary(b) => Some(b.len()),
                _ => None,
            };
            if let Some(n) = byte_len
                && *len > 0
            {
                let count = active.map_or(*len, |bm| bm.count_ones());
                add_stats(stats, count as u64, n);
            }
        }
        DecodedColumn::Dict(d) => {
            for row in 0..d.len() {
                if !row_active(active, row) || d.is_null(row) {
                    continue;
                }
                let code = d.codes().get(row).copied().unwrap_or(u32::MAX) as usize;
                if let Some(n) = value_byte_len(d.values().data(), code) {
                    add_stats(stats, 1, n);
                }
            }
        }
        DecodedColumn::Rle(rle) => {
            let mut prev = 0usize;
            for (run_idx, &end) in rle.run_ends().iter().enumerate() {
                let end = end as usize;
                if !rle.values().is_null(run_idx) {
                    let count = match active {
                        None => end.saturating_sub(prev),
                        Some(bm) => (prev..end).filter(|&r| bm.get(r)).count(),
                    };
                    if let Some(n) = value_byte_len(rle.values().data(), run_idx) {
                        add_stats(stats, count as u64, n);
                    }
                }
                prev = end;
            }
        }
    }
    Ok(())
}

/// Walks a shredded root column along `steps` and accumulates leaf statistics for the rows that
/// are visible through every enclosing validity mask (so values under a null parent are ignored).
fn walk_shredded_struct_column(
    col: &DecodedColumn,
    steps: &[StructStep],
    active: Option<&Bitmap>,
    stats: &mut LeafStats,
) -> Result<(), FormatError> {
    if let DecodedColumn::Const { value, len } = col
        && (*len == 0 || matches!(value, ScalarValue::Null(_)))
    {
        return Ok(());
    }
    let Some((&step, rest)) = steps.split_first() else {
        return accumulate_column_stats(col, active, stats);
    };
    let materialized: DecodedFlatColumn;
    let flat: &DecodedFlatColumn = match col {
        DecodedColumn::Flat(f) => f,
        other => {
            materialized = other.materialize()?;
            &materialized
        }
    };
    match (step, flat.data()) {
        (_, DecodedFlat::Null(_)) => Ok(()),
        (
            StructStep::List,
            DecodedFlat::List {
                offsets, values, ..
            },
        ) => {
            if active.is_none() && flat.nulls().is_none() {
                return walk_shredded_struct_column(values, rest, None, stats);
            }
            let mut child = Bitmap::new_zeroed(values.len());
            for row in 0..flat.len() {
                if !row_active(active, row) || flat.is_null(row) {
                    continue;
                }
                let (Some(&lo), Some(&hi)) = (offsets.get(row), offsets.get(row + 1)) else {
                    return Err(FormatError::Corrupt {
                        reason: "list offsets out of bounds",
                    });
                };
                for j in (lo as usize)..(hi as usize) {
                    child.set(j, true)?;
                }
            }
            walk_shredded_struct_column(values, rest, Some(&child), stats)
        }
        (StructStep::Field(fi), DecodedFlat::Struct { columns, .. }) => {
            let child_active = intersect_masks(active, flat.nulls())?;
            let child = columns.get(fi).ok_or(FormatError::InvalidBatch {
                reason: "struct child index out of bounds",
            })?;
            walk_shredded_struct_column(child, rest, child_active.as_ref(), stats)
        }
        _ => Err(FormatError::InvalidBatch {
            reason: "shredded column does not match its struct path",
        }),
    }
}

#[cfg(test)]
mod tests {
    use arrow::compute::concat_batches;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Int8Type, Int32Type};
    use arrow_array::{
        Array, ArrayRef, BinaryArray, DictionaryArray, Int8Array, Int32Array, Int64Array,
        ListArray, RecordBatch, RunArray, StringArray, StringViewArray, StructArray,
    };
    use arrow_buffer::{NullBuffer, OffsetBuffer, ScalarBuffer};
    use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef};

    use super::*;
    use crate::arrow::{ArrowCetraReader, AsyncArrowCetraReader};
    use crate::async_io::{
        AsyncInMemoryPackResolver, AsyncPackResolver, AsyncRangeReader, AsyncSliceReader,
    };
    use crate::payload::pack::PackWriteOptions;
    use crate::reader::{InMemoryPackResolver, PackResolver, ScanRequest, SubstringQuery};
    use crate::{SliceReader, WriteProfile};

    const ROWS_PER_BATCH: usize = 4;

    /// Schema with short and long payload candidates, a shredded `List<Struct>`, and dictionary and
    /// run-end encoded text.
    fn main_schema() -> SchemaRef {
        let message_fields = Fields::from(vec![
            Field::new("role", DataType::Utf8, false),
            Field::new("content", DataType::Utf8View, true),
        ]);
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("status", DataType::Utf8, false),
            Field::new("prompt", DataType::Utf8, true),
            Field::new("stderr", DataType::Utf8, false),
            Field::new("blob", DataType::Binary, false),
            Field::new(
                "dict_text",
                DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(
                "ree_text",
                DataType::RunEndEncoded(
                    Arc::new(Field::new("run_ends", DataType::Int32, false)),
                    Arc::new(Field::new("values", DataType::Utf8, true)),
                ),
                false,
            ),
            Field::new(
                "messages",
                DataType::List(Arc::new(Field::new(
                    "item",
                    DataType::Struct(message_fields),
                    true,
                ))),
                true,
            ),
        ]))
    }

    /// Rows `start..start + ROWS_PER_BATCH` of [`main_schema`].
    fn main_batch(schema: &SchemaRef, start: usize) -> RecordBatch {
        let rows: Vec<usize> = (start..start + ROWS_PER_BATCH).collect();
        let id = Int64Array::from(rows.iter().map(|&i| i as i64).collect::<Vec<_>>());
        let status = StringArray::from(
            rows.iter()
                .map(|&i| if i % 2 == 0 { "ok" } else { "failed" })
                .collect::<Vec<_>>(),
        );
        let prompt = StringArray::from(
            rows.iter()
                .map(|&i| {
                    (i != 3).then(|| format!("PROMPT-{i:04} {}", "lorem ipsum dolor ".repeat(60)))
                })
                .collect::<Vec<_>>(),
        );
        let stderr = StringArray::from(
            rows.iter()
                .map(|&i| {
                    if i % 12 == 5 {
                        "X".repeat(4096)
                    } else {
                        "ok".to_owned()
                    }
                })
                .collect::<Vec<_>>(),
        );
        let blob = BinaryArray::from_iter_values(rows.iter().map(|&i| vec![i as u8; 1024]));
        let dict_values = StringArray::from(vec!["A".repeat(700), "B".repeat(700)]);
        let dict_keys = Int8Array::from(rows.iter().map(|&i| (i % 2) as i8).collect::<Vec<_>>());
        let dict_text =
            DictionaryArray::<Int8Type>::new(dict_keys, Arc::new(dict_values) as ArrayRef);
        let run_values = StringArray::from(vec![
            format!("run-{start}-a {}", "a".repeat(800)),
            format!("run-{start}-b {}", "b".repeat(800)),
        ]);
        let ree_text = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2, ROWS_PER_BATCH as i32]),
            &run_values,
        )
        .unwrap();
        // Two messages per row: a short role and a long content whose first word names the row.
        let mut roles = Vec::new();
        let mut contents = Vec::new();
        for &i in &rows {
            roles.push("user");
            contents.push(format!("C{i:03}-user {}", "m".repeat(1000)));
            roles.push("assistant");
            contents.push(format!("C{i:03}-reply {}", "r".repeat(1000)));
        }
        let item_fields = match schema.field(7).data_type() {
            DataType::List(item) => match item.data_type() {
                DataType::Struct(fields) => fields.clone(),
                _ => unreachable!("messages item is a struct"),
            },
            _ => unreachable!("messages is a list"),
        };
        let struct_arr = StructArray::new(
            item_fields,
            vec![
                Arc::new(StringArray::from(roles)) as ArrayRef,
                Arc::new(StringViewArray::from(contents)) as ArrayRef,
            ],
            None,
        );
        let offsets = OffsetBuffer::new(ScalarBuffer::from(
            (0..=ROWS_PER_BATCH)
                .map(|r| (r * 2) as i32)
                .collect::<Vec<_>>(),
        ));
        let messages = ListArray::new(
            Arc::new(Field::new("item", struct_arr.data_type().clone(), true)),
            offsets,
            Arc::new(struct_arr),
            None,
        );
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(id),
                Arc::new(status),
                Arc::new(prompt),
                Arc::new(stderr),
                Arc::new(blob),
                Arc::new(dict_text),
                Arc::new(ree_text),
                Arc::new(messages),
            ],
        )
        .unwrap()
    }

    fn pack_ref(pack: &Option<([u8; 16], Vec<u8>)>) -> Option<([u8; 16], &[u8])> {
        pack.as_ref().map(|(id, bytes)| (*id, bytes.as_slice()))
    }

    fn sync_reader(bytes: &[u8], pack: Option<([u8; 16], &[u8])>) -> ArrowCetraReader {
        let packs: Option<Arc<dyn PackResolver>> = pack.map(|(id, b)| {
            let mut resolver = InMemoryPackResolver::new();
            resolver.insert_bytes(id, b.to_vec()).unwrap();
            Arc::new(resolver) as Arc<dyn PackResolver>
        });
        ArrowCetraReader::open(Arc::new(SliceReader::new(bytes.to_vec())), packs).unwrap()
    }

    async fn async_reader(bytes: &[u8], pack: Option<([u8; 16], &[u8])>) -> AsyncArrowCetraReader {
        let packs: Option<Arc<dyn AsyncPackResolver>> = pack.map(|(id, b)| {
            let mut resolver = AsyncInMemoryPackResolver::new();
            resolver.insert_bytes(id, b.to_vec());
            Arc::new(resolver) as Arc<dyn AsyncPackResolver>
        });
        let reader: Arc<dyn AsyncRangeReader> = Arc::new(AsyncSliceReader::new(bytes.to_vec()));
        AsyncArrowCetraReader::open(reader, packs).await.unwrap()
    }

    /// Asserts that `got` holds the same rows and column data as `want`.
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

    fn concat(schema: &SchemaRef, batches: &[RecordBatch]) -> RecordBatch {
        concat_batches(schema, batches).unwrap()
    }

    fn count_rows(batches: &[RecordBatch]) -> usize {
        batches.iter().map(RecordBatch::num_rows).sum()
    }

    /// Writes `batches` with `writer`'s pack handling left to the caller, then returns the bytes.
    fn write_all(
        mut writer: ArrowCetraWriter<'_, Vec<u8>>,
        batches: &[RecordBatch],
    ) -> (Vec<u8>, WriteStats, CetraFileMeta) {
        for batch in batches {
            writer.write_batch(batch).unwrap();
        }
        let (out, stats, meta, pack) = writer.finish_with_meta().unwrap();
        assert!(pack.is_none());
        (out, stats, meta)
    }

    #[tokio::test]
    async fn arrow_cetra_writer_embedded_default_auto_heuristics_and_round_trip() {
        let schema = main_schema();
        let batches: Vec<RecordBatch> = (0..3)
            .map(|b| main_batch(&schema, b * ROWS_PER_BATCH))
            .collect();
        let expected = concat(&schema, &batches);

        // Sampling ends after the 12th row, so the third batch triggers the flush.
        let opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 12,
                ..PayloadHeuristicConfig::default()
            }),
        );
        assert_eq!(opts.write.profile, WriteProfile::L1Compact);
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        assert!(writer.resolved_payload_cols().is_none());
        for batch in &batches[..2] {
            writer.write_batch(batch).unwrap();
        }
        assert!(writer.resolved_payload_cols().is_none());
        writer.write_batch(&batches[2]).unwrap();
        let resolved = writer.resolved_payload_cols().unwrap().to_vec();
        for want in [
            "prompt",
            "stderr",
            "blob",
            "dict_text",
            "ree_text",
            "messages.content",
        ] {
            assert!(
                resolved.iter().any(|p| p == want),
                "{want} not promoted: {resolved:?}"
            );
        }
        for not_want in ["id", "status", "messages.role"] {
            assert!(
                !resolved.iter().any(|p| p == not_want),
                "{not_want} promoted"
            );
        }
        // Finish from the Writing state (no re-sampling).
        let (bytes, stats, meta) = write_all(writer, &[]);
        assert!(stats.embedded_pack_bytes > 0);
        assert!(meta.has_embedded_pack());
        assert_eq!(stats.row_count, 12);

        let sync = sync_reader(&bytes, None);
        assert_same_rows(&sync.scan(&ScanRequest::default()).unwrap(), &expected);
        let asyn = async_reader(&bytes, None).await;
        assert_same_rows(&asyn.scan(ScanRequest::default()).await.unwrap(), &expected);

        // ILIKE on a promoted top-level column and on a promoted shredded leaf.
        let prompt_needle = "prompt-0007";
        let prompt_want = expected
            .column_by_name("prompt")
            .unwrap()
            .as_string::<i32>()
            .iter()
            .flatten()
            .filter(|s| s.to_ascii_lowercase().contains(prompt_needle))
            .count();
        assert_eq!(prompt_want, 1);
        let content_needle = "c007-user";
        let search = |col: &str, needle: &str| ScanRequest {
            substrings: vec![vec![SubstringQuery::ilike(col, needle)]],
            ..ScanRequest::default()
        };
        assert_eq!(
            count_rows(&sync.scan(&search("prompt", prompt_needle)).unwrap()),
            prompt_want
        );
        assert_eq!(
            count_rows(&asyn.scan(search("prompt", prompt_needle)).await.unwrap()),
            prompt_want
        );
        assert_eq!(
            count_rows(
                &sync
                    .scan(&search("messages.content", content_needle))
                    .unwrap()
            ),
            1
        );
        assert_eq!(
            count_rows(
                &asyn
                    .scan(search("messages.content", content_needle))
                    .await
                    .unwrap()
            ),
            1
        );
    }

    #[test]
    fn arrow_cetra_writer_lazy_flush_thresholds() {
        // Row threshold: flush after the second 3-row batch (6 >= 4 rows), not before.
        let schema: SchemaRef =
            Arc::new(Schema::new(vec![Field::new("text", DataType::Utf8, false)]));
        let text_batch = |v: &str, rows: usize| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(vec![v; rows])) as ArrayRef],
            )
            .unwrap()
        };
        let opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 4,
                sample_bytes: 0,
                ..PayloadHeuristicConfig::default()
            }),
        );
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&text_batch("t", 0)).unwrap();
        assert!(
            writer.resolved_payload_cols().is_none(),
            "empty batch must not flush"
        );
        writer.write_batch(&text_batch("t", 3)).unwrap();
        assert!(writer.resolved_payload_cols().is_none());
        writer.write_batch(&text_batch("t", 3)).unwrap();
        assert!(writer.resolved_payload_cols().is_some());
        writer.write_batch(&text_batch("t", 3)).unwrap();
        let (bytes, stats, _meta) = write_all(writer, &[]);
        assert_eq!(stats.row_count, 9);
        let back = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_eq!(count_rows(&back), 9);

        // Byte threshold: a one-row batch stays under 1 KiB; a 2000-byte value crosses it mid-stream.
        let schema2: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, false),
        ]));
        let row = |id: i64, text: String| {
            RecordBatch::try_new(
                Arc::clone(&schema2),
                vec![
                    Arc::new(Int64Array::from(vec![id])) as ArrayRef,
                    Arc::new(StringArray::from(vec![text])) as ArrayRef,
                ],
            )
            .unwrap()
        };
        let opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 0,
                sample_bytes: 1024,
                ..PayloadHeuristicConfig::default()
            }),
        );
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema2), opts, None).unwrap();
        writer.write_batch(&row(1, "short".to_owned())).unwrap();
        assert!(
            writer.resolved_payload_cols().is_none(),
            "one short row must not flush"
        );
        writer.write_batch(&row(2, "L".repeat(2000))).unwrap();
        assert_eq!(writer.resolved_payload_cols().unwrap(), ["text".to_owned()]);
        let (bytes, stats, _meta) = write_all(writer, &[]);
        assert_eq!(stats.row_count, 2);
        assert_eq!(
            count_rows(
                &sync_reader(&bytes, None)
                    .scan(&ScanRequest::default())
                    .unwrap()
            ),
            2
        );

        // Both thresholds at 0: no sampling, the writer is initialized eagerly with `include`.
        let opts = ArrowWriteOptions::default().with_payload_policy(PayloadColumnPolicy::Auto {
            config: PayloadHeuristicConfig {
                sample_rows: 0,
                sample_bytes: 0,
                ..PayloadHeuristicConfig::default()
            },
            include: vec!["text".to_owned()],
            exclude: Vec::new(),
        });
        let writer = ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        assert_eq!(writer.resolved_payload_cols().unwrap(), ["text".to_owned()]);
    }

    /// Batch of a `Struct` and a `List<Struct>` whose null parents hide 4 KiB values, plus an
    /// all-null column. Visible values are short, so none of the masked columns may be promoted.
    fn masking_schema_and_batch() -> (SchemaRef, RecordBatch) {
        let inner = Fields::from(vec![Field::new("inner", DataType::Utf8, true)]);
        let ree_struct = Fields::from(vec![Field::new(
            "inner_ree",
            DataType::RunEndEncoded(
                Arc::new(Field::new("run_ends", DataType::Int32, false)),
                Arc::new(Field::new("values", DataType::Utf8, true)),
            ),
            true,
        )]);
        let schema: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("outer", DataType::Struct(inner.clone()), true),
            Field::new("outer_ree", DataType::Struct(ree_struct.clone()), true),
            Field::new(
                "lst",
                DataType::List(Arc::new(Field::new(
                    "item",
                    DataType::Struct(inner.clone()),
                    true,
                ))),
                true,
            ),
            Field::new("all_null", DataType::Utf8, true),
        ]));
        let big = "B".repeat(4096);
        // outer: rows 0 and 1 have a null parent that hides 4 KiB; rows 2 and 3 show "x".
        let outer = StructArray::new(
            inner,
            vec![Arc::new(StringArray::from(vec![
                big.clone(),
                big.clone(),
                "x".to_owned(),
                "x".to_owned(),
            ])) as ArrayRef],
            Some(NullBuffer::from(vec![false, false, true, true])),
        );
        // outer_ree: same masking, with a run-end encoded child.
        let ree = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2, 4]),
            &StringArray::from(vec![big.clone(), "x".to_owned()]),
        )
        .unwrap();
        let outer_ree = StructArray::new(
            ree_struct,
            vec![Arc::new(ree) as ArrayRef],
            Some(NullBuffer::from(vec![false, false, true, true])),
        );
        // lst: list rows 0 and 3 are null but hold 4 KiB children; rows 1 and 2 hold "x".
        let lst_fields = Fields::from(vec![Field::new("inner", DataType::Utf8, true)]);
        let lst_values = StructArray::new(
            lst_fields.clone(),
            vec![Arc::new(StringArray::from(vec![
                big.clone(),
                big.clone(),
                "x".to_owned(),
                "x".to_owned(),
                big.clone(),
                big,
            ])) as ArrayRef],
            None,
        );
        let lst = ListArray::new(
            Arc::new(Field::new("item", DataType::Struct(lst_fields), true)),
            OffsetBuffer::new(ScalarBuffer::from(vec![0i32, 2, 3, 4, 6])),
            Arc::new(lst_values),
            Some(NullBuffer::from(vec![false, true, true, false])),
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(outer) as ArrayRef,
                Arc::new(outer_ree) as ArrayRef,
                Arc::new(lst) as ArrayRef,
                Arc::new(StringArray::from(vec![None::<&str>; 4])) as ArrayRef,
            ],
        )
        .unwrap();
        (schema, batch)
    }

    #[test]
    fn arrow_cetra_writer_null_parent_masking_flat_and_rle() {
        let (schema, batch) = masking_schema_and_batch();
        let opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 4,
                min_sampled_non_null: 0,
                ..PayloadHeuristicConfig::default()
            }),
        );
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        let resolved = writer.resolved_payload_cols().unwrap().to_vec();
        assert!(
            resolved.is_empty(),
            "masked values were promoted: {resolved:?}"
        );
        let (bytes, _stats, _meta) = write_all(writer, &[]);

        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &batch);
    }

    #[test]
    fn arrow_cetra_writer_policy_overrides_and_shadowing() {
        let s = |name: &str| Field::new(name, DataType::Utf8, false);
        let node_fields =
            |names: &[&str]| Fields::from(names.iter().map(|n| s(n)).collect::<Vec<_>>());
        let meta_fields = Fields::from(vec![s("note")]);
        let nest_fields = Fields::from(vec![
            Field::new("meta", DataType::Struct(meta_fields.clone()), false),
            s("body"),
        ]);
        let msg_fields = Fields::from(vec![s("content")]);
        let schema: SchemaRef = Arc::new(Schema::new(vec![
            s("sorted"),
            s("bloomed"),
            s("hot"),
            s("excluded"),
            s("short_inc"),
            s("a.b"),
            Field::new("a", DataType::Struct(node_fields(&["b"])), false),
            Field::new("ex", DataType::Struct(node_fields(&["body"])), false),
            Field::new("nest", DataType::Struct(nest_fields.clone()), false),
            Field::new(
                "msgs",
                DataType::List(Arc::new(Field::new(
                    "item",
                    DataType::Struct(msg_fields.clone()),
                    true,
                ))),
                false,
            ),
        ]));
        let long = |tag: &str| format!("{tag} {}", "z".repeat(1200));
        let rows = 4usize;
        let utf = |f: &dyn Fn(usize) -> String| {
            Arc::new(StringArray::from((0..rows).map(f).collect::<Vec<_>>())) as ArrayRef
        };
        let strct = |fields: &Fields, cols: Vec<ArrayRef>| {
            Arc::new(StructArray::new(fields.clone(), cols, None)) as ArrayRef
        };
        let meta_arr = strct(&meta_fields, vec![utf(&|_| long("note"))]);
        let nest_arr = strct(&nest_fields, vec![meta_arr, utf(&|_| long("body"))]);
        let msg_values = Arc::new(StructArray::new(
            msg_fields.clone(),
            vec![Arc::new(StringArray::from(vec![long("msg"); rows * 2])) as ArrayRef],
            None,
        ));
        let msgs = ListArray::new(
            Arc::new(Field::new("item", DataType::Struct(msg_fields), true)),
            OffsetBuffer::new(ScalarBuffer::from(
                (0..=rows).map(|r| (r * 2) as i32).collect::<Vec<_>>(),
            )),
            msg_values,
            None,
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                utf(&|_| long("sorted")),
                utf(&|_| long("bloomed")),
                utf(&|_| long("hot")),
                utf(&|_| long("excluded")),
                utf(&|_| "s".to_owned()),
                utf(&|_| long("top-dotted")),
                strct(&node_fields(&["b"]), vec![utf(&|_| long("nested-dotted"))]),
                strct(&node_fields(&["body"]), vec![utf(&|_| long("ex-body"))]),
                nest_arr,
                Arc::new(msgs) as ArrayRef,
            ],
        )
        .unwrap();

        let mut write = WriteOptions::new(WriteProfile::L1Compact);
        write.sort_cols = vec![0];
        write.bloom_cols = vec!["bloomed".to_owned()];
        write.hot_bloom_col = Some("hot".to_owned());
        let policy = PayloadColumnPolicy::Auto {
            config: PayloadHeuristicConfig {
                sample_rows: 4,
                ..PayloadHeuristicConfig::default()
            },
            include: vec!["short_inc".to_owned()],
            exclude: vec![
                "excluded".to_owned(),
                "ex".to_owned(),
                "nest.meta".to_owned(),
                "msgs".to_owned(),
            ],
        };
        let opts = ArrowWriteOptions {
            write,
            payload_policy: policy,
            write_arrow_schema_ipc: true,
        };
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        let mut resolved = writer.resolved_payload_cols().unwrap().to_vec();
        resolved.sort();
        assert_eq!(
            resolved,
            vec![
                "a.b".to_owned(),
                "nest.body".to_owned(),
                "short_inc".to_owned(),
            ],
            "blocked, excluded, and shadowed paths must not be promoted"
        );
        let (bytes, _stats, _meta) = write_all(writer, &[]);
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &batch);

        // A bloom column that is also explicitly included is rejected eagerly.
        let key_schema: SchemaRef = Arc::new(Schema::new(vec![s("key")]));
        let mut write = WriteOptions::new(WriteProfile::L1Compact);
        write.bloom_cols = vec!["key".to_owned()];
        let opts = ArrowWriteOptions {
            write,
            payload_policy: PayloadColumnPolicy::Auto {
                config: PayloadHeuristicConfig::default(),
                include: vec!["key".to_owned()],
                exclude: Vec::new(),
            },
            write_arrow_schema_ipc: true,
        };
        assert!(matches!(
            ArrowCetraWriter::new(Vec::new(), key_schema, opts, None),
            Err(FormatError::SchemaMismatch { .. })
        ));
    }

    #[test]
    fn arrow_cetra_writer_explicit_none_external_l0_and_edge_modes() {
        let schema = main_schema();
        let batches: Vec<RecordBatch> = (0..3)
            .map(|b| main_batch(&schema, b * ROWS_PER_BATCH))
            .collect();
        let expected = concat(&schema, &batches);
        let pack_id = [0x44u8; 16];

        // Explicit + borrowed external pack.
        let mut opts = ArrowWriteOptions::new(WriteProfile::L1Compact)
            .with_pack_mode(PackMode::External)
            .with_payload_policy(PayloadColumnPolicy::explicit(["prompt"]));
        opts.write.pack_id = Some(pack_id);
        let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, Some(&mut pb)).unwrap();
        assert_eq!(
            writer.resolved_payload_cols().unwrap(),
            ["prompt".to_owned()]
        );
        for batch in &batches {
            writer.write_batch(batch).unwrap();
        }
        let (bytes, stats, meta, owned) = writer.finish_with_meta().unwrap();
        assert!(owned.is_none());
        assert_eq!(stats.embedded_pack_bytes, 0);
        assert!(!meta.has_embedded_pack());
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = Some((pack_id, pack_bytes));
        let got = sync_reader(&bytes, pack_ref(&pack))
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);

        // Owned external pack: pack_id is taken from the pack. `Explicit` starts writing at once,
        // so this set_pack_id reaches the inner writer directly (no sampling; see the Auto test below).
        let mut owned_pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        owned_pb.enable_boundary_tracking();
        let opts = ArrowWriteOptions::new(WriteProfile::L1Compact)
            .with_pack_mode(PackMode::External)
            .with_payload_policy(PayloadColumnPolicy::explicit(["prompt", "stderr"]));
        let mut writer = ArrowCetraWriter::new_with_owned_pack(
            Vec::new(),
            Arc::clone(&schema),
            opts,
            Some(owned_pb),
        )
        .unwrap();
        writer.set_pack_id(pack_id);
        for batch in &batches {
            writer.write_batch(batch).unwrap();
        }
        let (bytes, _stats, owned) = writer.finish_into_inner().unwrap();
        let owned = owned.unwrap();
        assert_eq!(owned.pack_id(), pack_id);
        let mut pack_bytes = Vec::new();
        owned.finish(&mut pack_bytes).unwrap();
        let pack = Some((pack_id, pack_bytes));
        let got = sync_reader(&bytes, pack_ref(&pack))
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);

        // None on the default embedded layout: no payload chunks, so no embedded pack bytes.
        let opts = ArrowWriteOptions::default().with_payload_policy(PayloadColumnPolicy::none());
        let writer = ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        assert_eq!(writer.resolved_payload_cols().unwrap().len(), 0);
        let (bytes, stats, meta) = write_all(writer, &batches);
        assert_eq!(stats.embedded_pack_bytes, 0);
        assert!(!meta.has_embedded_pack());
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);

        // L0Fast keeps payload in local frames and needs no pack resolver.
        let opts = ArrowWriteOptions::new(WriteProfile::L0Fast);
        let writer = ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        let (bytes, _stats, _meta) = write_all(writer, &batches);
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);

        // Pre-populated IPC bytes are cleared when the IPC is disabled: the reader must not try to
        // decode the garbage bytes, and it synthesizes its schema from the format.
        let mut opts = ArrowWriteOptions::default()
            .with_arrow_schema_ipc(false)
            .with_payload_policy(PayloadColumnPolicy::none());
        opts.write.arrow_schema_ipc = Some(vec![1, 2, 3]);
        let writer = ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        let (bytes, _stats, _meta) = write_all(writer, &batches);
        let reader = sync_reader(&bytes, None);
        let names: Vec<&str> = reader
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect();
        let want: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, want);
        assert_eq!(
            count_rows(&reader.scan(&ScanRequest::default()).unwrap()),
            12
        );

        // Zero rows: finish with no batches, and empty batches while sampling change nothing.
        let writer = ArrowCetraWriter::new(
            Vec::new(),
            Arc::clone(&schema),
            ArrowWriteOptions::default(),
            None,
        )
        .unwrap();
        let (bytes, stats, _meta) = write_all(writer, &[]);
        assert_eq!(stats.row_count, 0);
        assert_eq!(
            count_rows(
                &sync_reader(&bytes, None)
                    .scan(&ScanRequest::default())
                    .unwrap()
            ),
            0
        );

        let mut writer = ArrowCetraWriter::new(
            Vec::new(),
            Arc::clone(&schema),
            ArrowWriteOptions::default(),
            None,
        )
        .unwrap();
        writer
            .write_batch(&main_batch(&schema, 0).slice(0, 0))
            .unwrap();
        assert!(writer.resolved_payload_cols().is_none());
        let (bytes, stats, _meta) = write_all(writer, &batches);
        assert_eq!(stats.row_count, 12);
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);
    }

    /// A `Write` sink that accepts `limit` bytes and refuses any write beyond them.
    struct LimitedSink {
        limit: usize,
        written: usize,
    }

    impl Write for LimitedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.written + buf.len() > self.limit {
                return Err(std::io::Error::other("sink full"));
            }
            self.written += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn arrow_cetra_writer_sink_failure_while_draining_marks_the_writer_failed() {
        // The 32-byte header fits in the sink. The first write_batch reaches the sample threshold
        // and drains the buffered batch into the inner writer, whose row group write is refused.
        let schema: SchemaRef =
            Arc::new(Schema::new(vec![Field::new("text", DataType::Utf8, false)]));
        let mut opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 2,
                ..PayloadHeuristicConfig::default()
            }),
        );
        opts.write.row_group_size = 1;
        let mut writer = ArrowCetraWriter::new(
            LimitedSink {
                limit: 32,
                written: 0,
            },
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vec![
                "SECRET-PAYLOAD-VALUE".repeat(200),
                "b".repeat(9000),
            ])) as ArrayRef],
        )
        .unwrap();
        let err = writer.write_batch(&batch).unwrap_err();
        assert!(matches!(err, FormatError::Io(_)), "got {err:?}");
        assert!(writer.resolved_payload_cols().is_none());
        assert!(matches!(
            writer.write_batch(&batch),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!format!("{writer:?}").contains("SECRET-PAYLOAD-VALUE"));
        assert!(matches!(writer.finish(), Err(FormatError::Corrupt { .. })));
    }

    #[test]
    fn arrow_cetra_writer_set_pack_id_while_sampling_reaches_the_file_meta() {
        let schema = main_schema();
        let batches: Vec<RecordBatch> = (0..3)
            .map(|b| main_batch(&schema, b * ROWS_PER_BATCH))
            .collect();
        let expected = concat(&schema, &batches);
        let pack_id = [0x55u8; 16];
        let opts = ArrowWriteOptions::new(WriteProfile::L1Compact)
            .with_pack_mode(PackMode::External)
            .with_payload_policy(PayloadColumnPolicy::auto_with_config(
                PayloadHeuristicConfig {
                    sample_rows: 12,
                    ..PayloadHeuristicConfig::default()
                },
            ));
        let pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut writer =
            ArrowCetraWriter::new_with_owned_pack(Vec::new(), Arc::clone(&schema), opts, Some(pb))
                .unwrap();
        writer.write_batch(&batches[0]).unwrap();
        assert!(writer.resolved_payload_cols().is_none(), "still sampling");
        // Recorded while sampling; applied to the inner writer when the sample is flushed.
        writer.set_pack_id(pack_id);
        writer.write_batch(&batches[1]).unwrap();
        writer.write_batch(&batches[2]).unwrap();
        assert!(writer.resolved_payload_cols().is_some());

        let (bytes, _stats, meta, owned) = writer.finish_with_meta().unwrap();
        assert_eq!(meta.schema_meta.pack_ids, vec![pack_id]);
        let owned = owned.unwrap();
        let mut pack_bytes = Vec::new();
        owned.finish(&mut pack_bytes).unwrap();
        let pack = Some((pack_id, pack_bytes));
        let got = sync_reader(&bytes, pack_ref(&pack))
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);
    }

    #[test]
    fn arrow_cetra_writer_set_pack_id_while_sampling_applies_to_a_borrowed_pack() {
        // A borrowed pack leaves `write.pack_id` unset, so only the recorded override can name
        // the pack in the file meta.
        let schema = main_schema();
        let batches: Vec<RecordBatch> = (0..3)
            .map(|b| main_batch(&schema, b * ROWS_PER_BATCH))
            .collect();
        let expected = concat(&schema, &batches);
        let pack_id = [0x57u8; 16];
        let opts = ArrowWriteOptions::new(WriteProfile::L1Compact)
            .with_pack_mode(PackMode::External)
            .with_payload_policy(PayloadColumnPolicy::auto_with_config(
                PayloadHeuristicConfig {
                    sample_rows: 12,
                    ..PayloadHeuristicConfig::default()
                },
            ));
        let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, Some(&mut pb)).unwrap();
        writer.write_batch(&batches[0]).unwrap();
        assert!(writer.resolved_payload_cols().is_none(), "still sampling");
        writer.set_pack_id(pack_id);
        writer.write_batch(&batches[1]).unwrap();
        writer.write_batch(&batches[2]).unwrap();
        let (bytes, _stats, meta) = {
            let (bytes, stats, meta, owned) = writer.finish_with_meta().unwrap();
            assert!(owned.is_none(), "a borrowed pack is not returned");
            (bytes, stats, meta)
        };
        assert_eq!(meta.schema_meta.pack_ids, vec![pack_id]);
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = Some((pack_id, pack_bytes));
        let got = sync_reader(&bytes, pack_ref(&pack))
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &expected);
    }

    #[test]
    fn arrow_cetra_writer_finish_surfaces_a_failing_sink() {
        let schema = main_schema();
        let batches: Vec<RecordBatch> = (0..2)
            .map(|b| main_batch(&schema, b * ROWS_PER_BATCH))
            .collect();
        let opts = || ArrowWriteOptions::new(WriteProfile::L1Compact);

        // The size of the complete file: `finish` writes its footer last.
        let mut full =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts(), None).unwrap();
        for batch in &batches {
            full.write_batch(batch).unwrap();
        }
        let (bytes, _, _) = full.finish_into_inner().unwrap();
        let total = bytes.len();

        // One byte short: every batch is accepted, and the footer's write fails in `finish`.
        let sink = LimitedSink {
            limit: total - 1,
            written: 0,
        };
        let mut writer = ArrowCetraWriter::new(sink, Arc::clone(&schema), opts(), None).unwrap();
        for batch in &batches {
            writer.write_batch(batch).unwrap();
        }
        assert!(
            writer.finish().is_err(),
            "finish must surface the sink error"
        );
    }

    /// Compile-time check: a writer over a pack sink that is not `'static` still constructs.
    #[allow(dead_code)]
    fn generic_writer_has_no_static_bound<'a, W: Write, PW: Write>(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack: &'a mut ChunkPackBuilder<PW>,
    ) -> Result<ArrowCetraWriter<'a, W, PW>, FormatError> {
        ArrowCetraWriter::new_inner(out, schema, options, Some(PackTarget::Borrowed(pack)))
    }

    #[test]
    fn arrow_cetra_writer_promotes_a_list_struct_leaf_and_honours_exclude() {
        // `x` is a List<Struct<role, content>>; its only long text is the leaf `x.content`.
        let fields = Fields::from(vec![
            Field::new("role", DataType::Utf8, false),
            Field::new("content", DataType::Utf8, true),
        ]);
        let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new(
            "x",
            DataType::List(Arc::new(Field::new(
                "item",
                DataType::Struct(fields.clone()),
                true,
            ))),
            true,
        )]));
        let rows = 4usize;
        let roles = StringArray::from(vec!["user"; rows * 2]);
        let contents = StringArray::from_iter_values(
            (0..rows * 2).map(|i| format!("m{i} {}", "q".repeat(1500))),
        );
        let structs = StructArray::new(
            fields.clone(),
            vec![Arc::new(roles) as ArrayRef, Arc::new(contents) as ArrayRef],
            None,
        );
        let list = ListArray::new(
            Arc::new(Field::new("item", DataType::Struct(fields), true)),
            OffsetBuffer::new(ScalarBuffer::from(
                (0..=rows).map(|r| (r * 2) as i32).collect::<Vec<_>>(),
            )),
            Arc::new(structs),
            None,
        );
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(list) as ArrayRef]).unwrap();
        let sample_once = PayloadHeuristicConfig {
            sample_rows: 1,
            ..PayloadHeuristicConfig::default()
        };

        // Auto promotes the leaf; its bytes land in the embedded pack.
        let opts = ArrowWriteOptions::default()
            .with_payload_policy(PayloadColumnPolicy::auto_with_config(sample_once));
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        assert_eq!(
            writer.resolved_payload_cols(),
            Some(&["x.content".to_owned()][..])
        );
        let (bytes, stats, _meta) = write_all(writer, &[]);
        assert!(stats.embedded_pack_bytes > 0);
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &batch);

        // Excluding the list column `x` keeps the leaf out of the payload columns.
        let opts = ArrowWriteOptions::default().with_payload_policy(PayloadColumnPolicy::Auto {
            config: sample_once,
            include: Vec::new(),
            exclude: vec!["x".to_owned()],
        });
        let mut writer =
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None).unwrap();
        writer.write_batch(&batch).unwrap();
        assert!(
            writer
                .resolved_payload_cols()
                .is_some_and(<[String]>::is_empty)
        );
        let (bytes, stats, meta) = write_all(writer, &[]);
        assert_eq!(stats.embedded_pack_bytes, 0);
        assert!(!meta.has_embedded_pack());
        let got = sync_reader(&bytes, None)
            .scan(&ScanRequest::default())
            .unwrap();
        assert_same_rows(&got, &batch);
    }

    /// A `Write` sink that refuses every byte.
    struct FailingSink;

    impl Write for FailingSink {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("sink refused"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn arrow_cetra_writer_eager_validation_poisoning_and_debug() {
        let schema = main_schema();

        // Zero columns is rejected on `new`.
        assert!(matches!(
            ArrowCetraWriter::new(
                Vec::new(),
                Arc::new(Schema::empty()),
                ArrowWriteOptions::default(),
                None,
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // Embedded packs need L1Compact, even while sampling would defer the inner writer.
        let opts = ArrowWriteOptions::new(WriteProfile::L0Fast)
            .with_pack_mode(PackMode::Embedded(EmbeddedPackOptions::default()));
        assert!(matches!(
            ArrowCetraWriter::new(Vec::new(), Arc::clone(&schema), opts, None),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // An owned pack whose id conflicts with `write.pack_id` is rejected on `new`.
        let mut opts =
            ArrowWriteOptions::new(WriteProfile::L1Compact).with_pack_mode(PackMode::External);
        opts.write.pack_id = Some([9u8; 16]);
        let pb = ChunkPackBuilder::new([1u8; 16], PackWriteOptions::default());
        assert!(matches!(
            ArrowCetraWriter::new_with_owned_pack(Vec::new(), Arc::clone(&schema), opts, Some(pb)),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // A batch whose Arrow type differs from the writer's is rejected even while sampling, and
        // the writer keeps sampling afterwards.
        // A `Utf8` column keeps the writer sampling, so the rejection happens while buffering.
        let dec_schema: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("amount", DataType::Decimal32(9, 2), false),
            Field::new("note", DataType::Utf8, false),
        ]));
        let note = || Arc::new(StringArray::from(vec!["n", "m"])) as ArrayRef;
        let mut writer = ArrowCetraWriter::new(
            Vec::new(),
            Arc::clone(&dec_schema),
            ArrowWriteOptions::default(),
            None,
        )
        .unwrap();
        let wrong = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("amount", DataType::Decimal128(9, 2), false),
                Field::new("note", DataType::Utf8, false),
            ])),
            vec![
                Arc::new(
                    arrow_array::Decimal128Array::from(vec![1i128, 2])
                        .with_precision_and_scale(9, 2)
                        .unwrap(),
                ) as ArrayRef,
                note(),
            ],
        )
        .unwrap();
        assert!(matches!(
            writer.write_batch(&wrong),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(writer.resolved_payload_cols().is_none());
        let good = RecordBatch::try_new(
            Arc::clone(&dec_schema),
            vec![
                Arc::new(
                    arrow_array::Decimal32Array::from(vec![1i32, 2])
                        .with_precision_and_scale(9, 2)
                        .unwrap(),
                ) as ArrayRef,
                note(),
            ],
        )
        .unwrap();
        writer.write_batch(&good).unwrap();
        assert!(writer.finish().is_ok());

        // A failing sink: the flush fails, the writer is Failed, and later calls return errors.
        let text_schema: SchemaRef = Arc::new(Schema::new(vec![Field::new(
            "prompt",
            DataType::Utf8,
            false,
        )]));
        let opts = ArrowWriteOptions::default().with_payload_policy(
            PayloadColumnPolicy::auto_with_config(PayloadHeuristicConfig {
                sample_rows: 2,
                ..PayloadHeuristicConfig::default()
            }),
        );
        let mut writer =
            ArrowCetraWriter::new(FailingSink, Arc::clone(&text_schema), opts, None).unwrap();
        let batch = RecordBatch::try_new(
            Arc::clone(&text_schema),
            vec![Arc::new(StringArray::from(vec![
                "SECRET-PAYLOAD-VALUE".repeat(200),
                "b".repeat(9000),
            ])) as ArrayRef],
        )
        .unwrap();
        let err = writer.write_batch(&batch).unwrap_err();
        assert!(matches!(err, FormatError::Io(_)), "got {err:?}");
        assert!(writer.resolved_payload_cols().is_none());
        assert!(matches!(
            writer.write_batch(&batch),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!format!("{writer:?}").contains("SECRET-PAYLOAD-VALUE"));
        assert!(format!("{writer:?}").contains("Failed"));
        assert!(matches!(writer.finish(), Err(FormatError::Corrupt { .. })));

        // Debug while sampling shows counts only, never payload text.
        let mut writer = ArrowCetraWriter::new(
            Vec::new(),
            Arc::clone(&text_schema),
            ArrowWriteOptions::default(),
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let dbg = format!("{writer:?}");
        assert!(
            dbg.contains("Sampling") && dbg.contains("sampled_rows"),
            "{dbg}"
        );
        assert!(!dbg.contains("SECRET-PAYLOAD-VALUE"), "{dbg}");
        let _ = writer.finish_with_meta().unwrap();
    }
}
