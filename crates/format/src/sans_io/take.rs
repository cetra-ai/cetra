//! Shared Sans-I/O step types and the staged pack resolver used by `TakeRowsMachine` and
//! `ScanMachine`.
//!
//! Two coordinate spaces meet here: `.cetra` file offsets (for the primary file and for an
//! embedded `.ctpk` region) and pack-relative offsets (for every `.ctpk` pack). The helpers below
//! translate between them, and never mix them in one staged buffer.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use bytes::Bytes;

use super::{OpenedPackToc, PackOpenMachine, PackOpenStep};
use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::column::DecodedBatch;
use crate::format::{
    BLOCK_FRAME_HEADER_LEN, BlockEntry, COL_FLAG_HAS_FILE_DICT, Encoding, LocalityGroup,
};
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::{PackLocation, RangeReader, StagedRangeReader, resolve_pack_location};
use crate::parallel::{MAX_PARALLEL_THREADS, TaskExecutor, enter_executor_scope};
use crate::payload::pack::{
    ChunkPackReader, PackCoalesceMode, PackToc, plan_pack_coalesced_ranges,
};
use crate::reader::materialize::mask_from_indices;
use crate::reader::meta::ProjectedStructNode;
use crate::reader::payload::{
    L0PayloadDir, L0PayloadSource, PHASE2_PAYLOAD_WAVE_TARGET_BYTES, ResolvedChunks,
    clone_decoded_p1_for_wave,
};
use crate::reader::plan::{
    ActiveMiniBlock, BlockCacheReader, RgIoPlan, TouchedMbRows, fetch_exact_blocks,
    plan_coalesced_blocks,
};
use crate::reader::{
    CetraFileMeta, CetraReader, IO_WAVE_MAX_BYTES, MapReadMode, PackResolver, ScanRequest,
    TAKE_COALESCE_MAX_BYTES, TAKE_COALESCE_MAX_ROWS, TimeRange, estimate_batch_bytes,
    flush_take_run,
};
use crate::types::FormatSchema;

/// Target file for a Sans-I/O range request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoTarget {
    /// The primary `.cetra` file (also used transparently for embedded `.ctpk` regions).
    Cetra,
    /// An external `.ctpk` pack identified by its 128-bit `pack_id`.
    Pack([u8; 16]),
}

/// One external `.ctpk` pack open request in a [`ScanStep::NeedPackOpen`] or prefetch list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackOpenRequest {
    pub pack_id: [u8; 16],
    /// Validated relative path (`<uuid>.ctpk` or `pack_paths[i]`).
    pub relative_path: String,
}

/// One target's byte-range batch in a [`ScanStep::NeedRanges`] step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRangeRequest {
    pub target: IoTarget,
    pub ranges: Vec<Range<u64>>,
}

/// Step yielded by [`TakeRowsMachine::poll`] and [`ScanMachine::poll`].
#[derive(Debug)]
pub enum ScanStep {
    /// Driver must attempt to open every external `.ctpk` pack in `packs` (concurrently when
    /// async) via [`PackOpenMachine`] and call `feed_pack_opens` with results in the exact same
    /// order (`Some(opened)` or `None` when unavailable). `packs` is always non-empty with
    /// distinct `pack_id`s. Never emitted for embedded `.ctpk` packs.
    NeedPackOpen { packs: Vec<PackOpenRequest> },
    /// Driver must fetch every entry in `requests` (concurrently across targets when async) and
    /// pass `Vec<(IoTarget, Vec<Bytes>)>` matching `requests` 1:1 in order and range length to
    /// `feed_ranges`. `prefetch_packs` lists external packs the driver MAY open speculatively;
    /// prefetch failures are ignored. `requests` is always non-empty with distinct `target`s.
    NeedRanges {
        requests: Vec<TargetRangeRequest>,
        prefetch_packs: Vec<PackOpenRequest>,
    },
    /// One materialized batch (with optional file-global `u64` row IDs).
    Batch {
        batch: DecodedBatch,
        row_ids: Option<Vec<u64>>,
    },
    /// Take or scan complete.
    Done,
}

/// Per-pack state held by [`StagedPackResolver`].
enum StagedPack {
    /// The pack is open; `staged` holds its transient bytes plus its retained tail.
    Open {
        staged: Arc<StagedRangeReader>,
        pack: Arc<ChunkPackReader>,
    },
    /// The driver reported the pack as unavailable.
    Missing,
}

/// Pure-sync staged [`PackResolver`] holding, per pack, an `is_remote = false`
/// [`StagedRangeReader`] (pack-relative coordinates) and the opened [`ChunkPackReader`] built on it,
/// plus `Missing` markers for packs the driver could not open.
pub(super) struct StagedPackResolver {
    packs: Mutex<HashMap<[u8; 16], StagedPack>>,
}

impl StagedPackResolver {
    pub(super) fn new() -> Self {
        Self {
            packs: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 16], StagedPack>> {
        self.packs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether `pack_id` has been opened (`insert_open`).
    pub(super) fn is_known(&self, pack_id: [u8; 16]) -> bool {
        matches!(self.lock().get(&pack_id), Some(StagedPack::Open { .. }))
    }

    /// Whether `pack_id` was marked unavailable (`mark_missing`).
    pub(super) fn is_missing(&self, pack_id: [u8; 16]) -> bool {
        matches!(self.lock().get(&pack_id), Some(StagedPack::Missing))
    }

    /// The staged reader and the opened pack for `pack_id`, when it is open.
    pub(super) fn get_open(
        &self,
        pack_id: [u8; 16],
    ) -> Option<(Arc<StagedRangeReader>, Arc<ChunkPackReader>)> {
        match self.lock().get(&pack_id) {
            Some(StagedPack::Open { staged, pack }) => Some((Arc::clone(staged), Arc::clone(pack))),
            _ => None,
        }
    }

    /// Registers an opened pack. Validates `opened.toc.postscript.pack_id == pack_id` (`Corrupt`
    /// on mismatch, for external and embedded packs alike), rejects a pack that is already
    /// registered (`Corrupt`), normalizes an empty retained tail to `None`, builds the pack over an
    /// `is_remote = false` [`StagedRangeReader`] seeded with that tail, and registers the pack with
    /// `inner_reader` so `CetraReader::resolve_pack` hits its cache.
    pub(super) fn insert_open(
        &self,
        pack_id: [u8; 16],
        opened: OpenedPackToc,
        inner_reader: &CetraReader,
    ) -> Result<(Arc<StagedRangeReader>, Arc<ChunkPackReader>), FormatError> {
        if opened.toc.postscript.pack_id != pack_id {
            return Err(FormatError::Corrupt {
                reason: "opened pack id does not match the requested pack id",
            });
        }
        let mut packs = self.lock();
        if packs.contains_key(&pack_id) {
            return Err(FormatError::Corrupt {
                reason: "pack is already registered in the staged resolver",
            });
        }
        let staged = Arc::new(StagedRangeReader::new(
            opened.file_len,
            false,
            opened.retained_tail.clone(),
        )?);
        let opened = OpenedPackToc {
            retained_tail: opened.retained_tail.filter(|(_, tail)| !tail.is_empty()),
            ..opened
        };
        let reader: Arc<dyn RangeReader> = staged.clone();
        let pack = Arc::new(ChunkPackReader::from_opened_with_reader(reader, opened)?);
        inner_reader.insert_cached_pack(pack_id, Arc::clone(&pack));
        packs.insert(
            pack_id,
            StagedPack::Open {
                staged: Arc::clone(&staged),
                pack: Arc::clone(&pack),
            },
        );
        Ok((staged, pack))
    }

    /// Atomically validates and registers a batch of opened or missing external packs.
    /// Rejects duplicate `pack_id`s, `postscript.pack_id` mismatches, or already-registered packs
    /// (for `Some`) before mutating `self.packs` or `inner_reader`.
    pub(super) fn insert_opens_batch(
        &self,
        entries: Vec<([u8; 16], Option<OpenedPackToc>)>,
        inner_reader: &CetraReader,
    ) -> Result<(), FormatError> {
        let mut seen: HashSet<[u8; 16]> = HashSet::with_capacity(entries.len());
        let mut prepared = Vec::with_capacity(entries.len());
        for (pack_id, opened) in entries {
            if !seen.insert(pack_id) {
                return Err(FormatError::Corrupt {
                    reason: "duplicate pack id in feed_pack_opens batch",
                });
            }
            match opened {
                Some(opened) => {
                    if opened.toc.postscript.pack_id != pack_id {
                        return Err(FormatError::Corrupt {
                            reason: "opened pack id does not match the requested pack id",
                        });
                    }
                    let staged = Arc::new(StagedRangeReader::new(
                        opened.file_len,
                        false,
                        opened.retained_tail.clone(),
                    )?);
                    let opened = OpenedPackToc {
                        retained_tail: opened.retained_tail.filter(|(_, tail)| !tail.is_empty()),
                        ..opened
                    };
                    let reader: Arc<dyn RangeReader> = staged.clone();
                    let pack = Arc::new(ChunkPackReader::from_opened_with_reader(reader, opened)?);
                    prepared.push((pack_id, Some((staged, pack))));
                }
                None => prepared.push((pack_id, None)),
            }
        }
        let mut packs = self.lock();
        for (pack_id, item) in &prepared {
            if item.is_some() && packs.contains_key(pack_id) {
                return Err(FormatError::Corrupt {
                    reason: "pack is already registered in the staged resolver",
                });
            }
        }
        for (pack_id, item) in prepared {
            match item {
                Some((staged, pack)) => {
                    inner_reader.insert_cached_pack(pack_id, Arc::clone(&pack));
                    packs.insert(pack_id, StagedPack::Open { staged, pack });
                }
                None => {
                    packs.entry(pack_id).or_insert(StagedPack::Missing);
                }
            }
        }
        Ok(())
    }

    /// Marks `pack_id` unavailable. Never overwrites an opened pack.
    #[cfg(test)]
    pub(super) fn mark_missing(&self, pack_id: [u8; 16]) {
        self.lock().entry(pack_id).or_insert(StagedPack::Missing);
    }

    /// Evicts transient staged ranges across every opened pack (each retained tail is kept).
    pub(super) fn clear_staged(&self) {
        for entry in self.lock().values() {
            if let StagedPack::Open { staged, .. } = entry {
                staged.clear_staged();
            }
        }
    }
}

impl PackResolver for StagedPackResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        match self.get_open(pack_id) {
            Some((_, pack)) => Ok(pack),
            None => Err(FormatError::MissingPack { pack_id }),
        }
    }

    fn cached_toc(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
        self.get_open(pack_id)
            .map(|(_, pack)| Arc::clone(pack.toc_arc()))
    }
}

/// Returns the part of an embedded pack's tail that is available in `staged_cetra`, rebased to
/// pack-relative coordinates, merged with `opened_tail`.
///
/// `off..off + len` is the embedded pack's span in the `.cetra` file. A staged slice is used only
/// when it reaches the end of that span, because a pack's retained tail is always a suffix
/// (`ChunkPackReader::retained_tail_start`). The longer of the two tails wins; a tie keeps
/// `opened_tail`.
pub(super) fn embedded_pack_tail(
    staged_cetra: &StagedRangeReader,
    off: u64,
    len: u64,
    opened_tail: Option<(u64, Bytes)>,
) -> Option<(u64, Bytes)> {
    let emb_end = off.checked_add(len)?;
    let rebased =
        staged_cetra
            .retained_tail_slice(&(off..emb_end))
            .and_then(|(ov_start, ov_bytes)| {
                let ov_end = ov_start.checked_add(ov_bytes.len() as u64)?;
                let rel_start = ov_start.checked_sub(off)?;
                (ov_end == emb_end).then_some((rel_start, ov_bytes))
            });
    match (opened_tail, rebased) {
        (Some(opened), Some(rebased)) => {
            if rebased.1.len() > opened.1.len() {
                Some(rebased)
            } else {
                Some(opened)
            }
        }
        (Some(opened), None) => Some(opened),
        (None, rebased) => rebased,
    }
}

/// External packs a driver may open speculatively: the deduplicated uncached, non-missing
/// [`PackOpenRequest`]s. Only for a remote query on a file with 1 to 4 external packs
/// and no embedded pack, when `eligible_query` is set.
pub(super) fn eligible_prefetch_packs(
    meta: &CetraFileMeta,
    is_remote: bool,
    eligible_query: bool,
    staged_packs: &StagedPackResolver,
) -> Result<Vec<PackOpenRequest>, FormatError> {
    let pack_count = meta.schema_meta.pack_ids.len();
    if !(eligible_query && is_remote && !meta.has_embedded_pack() && (1..=4).contains(&pack_count))
    {
        return Ok(Vec::new());
    }
    let mut out: Vec<PackOpenRequest> = Vec::with_capacity(pack_count);
    for &pack_id in &meta.schema_meta.pack_ids {
        if out.iter().any(|r| r.pack_id == pack_id)
            || staged_packs.is_known(pack_id)
            || staged_packs.is_missing(pack_id)
        {
            continue;
        }
        match resolve_pack_location(meta, pack_id)? {
            PackLocation::RelativePath(relative_path) => out.push(PackOpenRequest {
                pack_id,
                relative_path,
            }),
            PackLocation::Embedded { .. } => {
                return Err(FormatError::Corrupt {
                    reason: "embedded pack listed as an external prefetch",
                });
            }
        }
    }
    Ok(out)
}

/// Translates pack-relative `ranges` into the target that serves them.
///
/// For an embedded pack (`embedded == Some((off, len))`) each range must satisfy
/// `start <= end <= len` (`Corrupt` otherwise) and is shifted by `off` into `.cetra` coordinates
/// (`BoundsExceeded` on overflow), targeting [`IoTarget::Cetra`]. Otherwise the ranges are returned
/// unchanged for [`IoTarget::Pack`]`(pack_id)`.
pub(super) fn translate_pack_ranges(
    embedded: Option<(u64, u64)>,
    pack_id: [u8; 16],
    ranges: Vec<Range<u64>>,
) -> Result<(IoTarget, Vec<Range<u64>>), FormatError> {
    let Some((off, len)) = embedded else {
        return Ok((IoTarget::Pack(pack_id), ranges));
    };
    let mut translated = Vec::with_capacity(ranges.len());
    for r in ranges {
        if r.start > r.end || r.end > len {
            return Err(FormatError::Corrupt {
                reason: "pack range out of embedded pack bounds",
            });
        }
        let start = off
            .checked_add(r.start)
            .ok_or(FormatError::BoundsExceeded {
                reason: "embedded pack range start overflows u64",
            })?;
        let end = off.checked_add(r.end).ok_or(FormatError::BoundsExceeded {
            reason: "embedded pack range end overflows u64",
        })?;
        translated.push(start..end);
    }
    Ok((IoTarget::Cetra, translated))
}

/// Where the bytes of a [`ScanStep::NeedRanges`] request are staged when fed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// The `.cetra` staging reader (`StagedRangeReader` over `.cetra` coordinates).
    Cetra,
    /// The staging reader of one pack (pack-relative coordinates).
    Pack([u8; 16]),
}

struct AwaitingTarget {
    target: IoTarget,
    /// Ranges in `target` coordinates, sent to the driver.
    wire: Vec<Range<u64>>,
    dest: Dest,
    /// The same ranges in the coordinates of `dest` (equal to `wire` except for embedded packs).
    dest_ranges: Vec<Range<u64>>,
}

/// The I/O request a machine waits on. Polling again while awaiting returns the same request.
enum Awaiting {
    Ranges {
        targets: Vec<AwaitingTarget>,
        prefetch: Vec<PackOpenRequest>,
    },
    PackOpens(Vec<PackOpenRequest>),
}

impl Awaiting {
    fn step(&self) -> ScanStep {
        match self {
            Self::Ranges { targets, prefetch } => ScanStep::NeedRanges {
                requests: targets
                    .iter()
                    .map(|t| TargetRangeRequest {
                        target: t.target,
                        ranges: t.wire.clone(),
                    })
                    .collect(),
                prefetch_packs: prefetch.clone(),
            },
            Self::PackOpens(packs) => ScanStep::NeedPackOpen {
                packs: packs.clone(),
            },
        }
    }
}

/// One touched row group of a take, planned from the metadata alone (no I/O).
struct TouchedRg {
    rg_idx: usize,
    mb_rows: Vec<(usize, Vec<usize>)>,
    plan: Arc<RgIoPlan>,
    ranges: Vec<(u64, u64)>,
    rg_bytes: u64,
    need_l0_payload: bool,
    dict_cols: Vec<usize>,
    /// The mini-blocks with their row masks and decoded payload refs, filled by the first pass of
    /// a wave's payload stage (`decode_rg_refs`) and moved into the `PreparedRg` by `prepare_rg`.
    active_mbs: Vec<ActiveMiniBlock>,
}

/// A row group whose payload references are decoded and whose L0 directory is loaded.
struct PreparedRg {
    rg_idx: usize,
    mb_rows: Vec<(usize, Vec<usize>)>,
    plan: Arc<RgIoPlan>,
    l0_dir: Option<Arc<L0PayloadDir>>,
    active_mbs: Vec<ActiveMiniBlock>,
    ext_by_pack: BTreeMap<u16, BTreeSet<u32>>,
    l0_cids: BTreeSet<u32>,
    l0_chunk_bytes: usize,
    l0_frame_bytes: usize,
}

/// One `.cetra` I/O wave: the row groups whose blocks are fetched together.
struct WaveCtx {
    rgs: VecDeque<TouchedRg>,
    wave_ranges: Vec<(u64, u64)>,
    wave_dict_cols: Vec<usize>,
    eligible_prefetch: bool,
    block_cache: Option<Arc<HashMap<(u64, u64), Bytes>>>,
    prepared: VecDeque<PreparedRg>,
    /// The embedded pack being opened by a [`PackOpenMachine`], with its `pack_id`.
    open: Option<(PackOpenMachine, [u8; 16])>,
    /// Whether the payload refs of every row group of `rgs` are decoded (the first pass of the
    /// payload stage).
    refs_decoded: bool,
    /// The payload units of the wave, planned once its row groups are prepared.
    units: Option<VecDeque<PayloadUnit>>,
    /// The unit being materialized (kept across `Need` requests and yields).
    unit: Option<PayloadUnit>,
}

/// One payload unit of a wave, in `take_rows_inner`'s order: row groups that share one
/// external-pack resolve, or one row group split into payload sub-waves.
enum PayloadUnit {
    Group(GroupUnit),
    Split(Box<SplitUnit>),
}

/// Row groups materialized together after one external-pack resolve (`flush_sub_rgs`).
struct GroupUnit {
    rgs: VecDeque<PreparedRg>,
    ext: BTreeMap<u16, BTreeSet<u32>>,
    ext_bytes: (usize, usize),
    resolved: Option<ResolvedChunks>,
}

/// One row group larger than the payload target, materialized in `pwaves` order.
struct SplitUnit {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    l0_dir: Option<Arc<L0PayloadDir>>,
    /// The row group's mini-blocks, moved out by the last sub-wave that references them.
    slots: Vec<Option<ActiveMiniBlock>>,
    /// For each slot, the index of the last sub-wave that references it.
    last_wave: Vec<usize>,
    pwaves: VecDeque<Vec<(usize, Bitmap)>>,
    /// The index of the next sub-wave in `pwaves`.
    next: usize,
    sub: Option<SubWave>,
}

/// The state of one payload sub-wave of a split row group, kept across `Need` requests.
struct SubWave {
    wave_mbs: Vec<ActiveMiniBlock>,
    ext: BTreeMap<u16, BTreeSet<u32>>,
    ext_bytes: (usize, usize),
    l0_cids: BTreeSet<u32>,
    resolved: Option<ResolvedChunks>,
}

/// Result of advancing one wave: an I/O request, a pause after a payload sub-wave whose batches
/// are already queued on `ready` (the wave resumes on the next advance), or the wave is complete.
enum Progress {
    Need(Awaiting),
    Yield,
    Done,
}

/// Result of preparing one row group.
enum PrepStep {
    Need(Awaiting),
    Ready(PreparedRg),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Done,
    Failed,
}

/// Pure-sync state machine for random-access `take_rows` (also reused by `ScanMachine` for `top_k`).
///
/// Honors `req.projection`, `req.map_projections`, `req.field_paths`, `req.read_threads`, and
/// `req.executor`, and ignores the filter, limit, and `top_k` fields (matching
/// `CetraReader::take_rows_with_limits_and_map_proj`). It never performs I/O: `poll` reports the
/// ranges to read as [`ScanStep::NeedRanges`], and `feed_ranges` takes the bytes back.
///
/// Manual privacy-safe `fmt::Debug` (logs the state, wave count, projection length, and batch counts only).
pub struct TakeRowsMachine {
    meta: Arc<CetraFileMeta>,
    is_remote: bool,
    read_threads: usize,
    executor: Option<Arc<dyn TaskExecutor>>,
    proj_indices: Vec<usize>,
    proj_schema: Arc<FormatSchema>,
    projected_structs: Arc<HashMap<usize, ProjectedStructNode>>,
    map_proj: Arc<HashMap<usize, MapReadMode>>,
    proj_payload_cols: Vec<usize>,
    has_payload_proj: bool,
    staged_cetra: Arc<StagedRangeReader>,
    staged_packs: Arc<StagedPackResolver>,
    inner_reader: Arc<CetraReader>,
    waves: VecDeque<WaveCtx>,
    wave: Option<WaveCtx>,
    awaiting: Option<Awaiting>,
    ready: VecDeque<(DecodedBatch, usize)>,
    ready_reserved: usize,
    run: Vec<DecodedBatch>,
    run_rows: usize,
    run_bytes: usize,
    run_reserved: usize,
    phase: Phase,
}

impl fmt::Debug for TakeRowsMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TakeRowsMachine")
            .field("phase", &self.phase)
            .field("waves_pending", &self.waves.len())
            .field("awaiting", &self.awaiting.is_some())
            .field("projection_len", &self.proj_indices.len())
            .field("ready_batches", &self.ready.len())
            .field("run_batches", &self.run.len())
            .finish()
    }
}

impl TakeRowsMachine {
    /// Plans a take of `row_ids` from `meta` (validating `req` before any early return).
    ///
    /// `retained_tail` is the `.cetra` tail already held by the caller (its start offset and bytes),
    /// and `is_remote` is the reader's remote flag. Stages nothing and performs no I/O.
    pub fn new(
        meta: Arc<CetraFileMeta>,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Self, FormatError> {
        let staged_cetra = Arc::new(StagedRangeReader::new(
            meta.file_len,
            is_remote,
            retained_tail,
        )?);
        let retained_tail_start = staged_cetra.retained_tail_start();
        let reader: Arc<dyn RangeReader> = Arc::clone(&staged_cetra) as Arc<dyn RangeReader>;
        let staged_packs = Arc::new(StagedPackResolver::new());
        let inner_reader = Arc::new(CetraReader::open_with_shared_meta_staged(
            reader,
            meta,
            Some(Arc::clone(&staged_packs) as Arc<dyn PackResolver>),
            retained_tail_start,
            true,
        )?);
        Self::new_with_shared_staged(
            staged_cetra,
            staged_packs,
            inner_reader,
            is_remote,
            row_ids,
            req,
        )
    }

    /// Shared-state constructor called by [`Self::new`] (and by `ScanMachine::TopKTake`) so that
    /// already-opened packs, cached `PackToc`s, dicts, and `L0P2` dirs are reused.
    pub(super) fn new_with_shared_staged(
        staged_cetra: Arc<StagedRangeReader>,
        staged_packs: Arc<StagedPackResolver>,
        inner_reader: Arc<CetraReader>,
        is_remote: bool,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Self, FormatError> {
        let meta = Arc::clone(inner_reader.shared_meta());
        let num_logical = meta.schema_meta.schema.len();
        let proj_indices: Vec<usize> = match req.projection {
            Some(v) => {
                for &idx in &v {
                    if idx >= num_logical {
                        return Err(FormatError::SchemaMismatch {
                            reason: "projection column index out of bounds",
                        });
                    }
                }
                v
            }
            None => (0..num_logical).collect(),
        };
        let (proj_schema, projected_structs) =
            meta.resolve_field_paths_and_proj_schema(&proj_indices, &req.field_paths)?;
        let proj_schema = Arc::new(proj_schema);
        let projected_structs = Arc::new(projected_structs);

        let mut map_proj: HashMap<usize, MapReadMode> = HashMap::new();
        for (col_name, mode) in req.map_projections {
            let cidx =
                meta.schema_meta
                    .schema
                    .index_of(&col_name)
                    .ok_or(FormatError::SchemaMismatch {
                        reason: "map_projections column not found in schema",
                    })?;
            if !meta.schema_meta.schema.fields()[cidx]
                .data_type
                .is_map_utf8()
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_projections specified for non-Map<Utf8, Utf8, nullable> column",
                });
            }
            match mode {
                MapReadMode::Full => {}
                MapReadMode::KeysOnly => {
                    map_proj.insert(cidx, MapReadMode::KeysOnly);
                }
                MapReadMode::Keys(mut keys) => {
                    keys.sort_unstable();
                    keys.dedup();
                    map_proj.insert(cidx, MapReadMode::Keys(keys));
                }
            }
        }
        let map_proj = Arc::new(map_proj);
        let proj_payload_cols = meta.collect_proj_payload_cols(&proj_indices, &projected_structs);
        let has_payload_proj = !proj_payload_cols.is_empty();
        let read_threads = if cfg!(target_arch = "wasm32") {
            1
        } else {
            req.read_threads.clamp(1, MAX_PARALLEL_THREADS)
        };

        let waves = plan_take_waves(
            &meta,
            &inner_reader,
            row_ids,
            &proj_indices,
            &projected_structs,
            &map_proj,
            &proj_payload_cols,
        )?;

        Ok(Self {
            meta,
            is_remote,
            read_threads,
            executor: req.executor,
            proj_indices,
            proj_schema,
            projected_structs,
            map_proj,
            proj_payload_cols,
            has_payload_proj,
            staged_cetra,
            staged_packs,
            inner_reader,
            waves,
            wave: None,
            awaiting: None,
            ready: VecDeque::new(),
            ready_reserved: 0,
            run: Vec::new(),
            run_rows: 0,
            run_bytes: 0,
            run_reserved: 0,
            phase: Phase::Running,
        })
    }

    /// The projected output schema.
    pub fn proj_schema(&self) -> &Arc<FormatSchema> {
        &self.proj_schema
    }

    /// Advances the take. Returns the next [`ScanStep`]: a read request, a batch, or `Done`.
    ///
    /// `budget` reserves each queued batch's bytes; an error rolls the machine into a sticky
    /// `Failed` state and shrinks the reservation it holds.
    pub fn poll(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        let _exec_guard = enter_executor_scope(self.executor.as_ref());
        match self.phase {
            Phase::Failed => {
                self.release_reserved(budget.as_deref_mut());
                return Err(FormatError::Corrupt {
                    reason: "take_rows machine is in a failed state",
                });
            }
            Phase::Done => return Ok(ScanStep::Done),
            Phase::Running => {}
        }
        if let Some(awaiting) = &self.awaiting {
            return Ok(awaiting.step());
        }
        match self.run_steps(cancel, budget.as_deref_mut()) {
            Ok(step) => Ok(step),
            Err(err) => {
                self.fail(budget);
                Err(err)
            }
        }
    }

    /// Supplies the bytes of the pending [`ScanStep::NeedRanges`] request (`responses` must match
    /// its `requests` 1:1 in target order and range lengths). Any mismatch fails atomically before
    /// staging any bytes.
    pub fn feed_ranges(
        &mut self,
        responses: Vec<(IoTarget, Vec<Bytes>)>,
    ) -> Result<(), FormatError> {
        let Some(Awaiting::Ranges { targets, .. }) = &self.awaiting else {
            self.fail_without_budget();
            return Err(FormatError::Corrupt {
                reason: "feed_ranges without a pending range request",
            });
        };
        if responses.len() != targets.len() {
            self.fail_without_budget();
            return Err(FormatError::Corrupt {
                reason: "feed_ranges response count does not match the pending request",
            });
        }
        // Pass 1: validate every target, pack state, and buffer length before mutating any reader.
        let mut staged_readers: Vec<Arc<StagedRangeReader>> = Vec::with_capacity(targets.len());
        for (req, (got_target, bufs)) in targets.iter().zip(&responses) {
            if req.target != *got_target {
                self.fail_without_budget();
                return Err(FormatError::Corrupt {
                    reason: "feed_ranges target does not match the pending request",
                });
            }
            let staged = match req.dest {
                Dest::Cetra => Arc::clone(&self.staged_cetra),
                Dest::Pack(pack_id) => match self.staged_packs.get_open(pack_id) {
                    Some((staged, _)) => staged,
                    None => {
                        self.fail_without_budget();
                        return Err(FormatError::MissingPack { pack_id });
                    }
                },
            };
            if let Err(err) = staged.validate_ranges(&req.dest_ranges, bufs) {
                self.fail_without_budget();
                return Err(err);
            }
            staged_readers.push(staged);
        }
        // Pass 2: insert all validated buffers and clear `awaiting`.
        let Some(Awaiting::Ranges { targets, .. }) = self.awaiting.take() else {
            self.fail_without_budget();
            return Err(FormatError::Corrupt {
                reason: "feed_ranges without a pending range request",
            });
        };
        for ((req, (_, bufs)), staged) in targets.into_iter().zip(responses).zip(staged_readers) {
            if let Err(err) = staged.insert_ranges(&req.dest_ranges, bufs) {
                self.fail_without_budget();
                return Err(err);
            }
        }
        Ok(())
    }

    /// Supplies opened external packs (`Some`, validated and registered by
    /// `StagedPackResolver::insert_opens_batch`) or reports them unavailable (`None`, which makes
    /// the next `poll` fail with `FormatError::MissingPack`).
    pub fn feed_pack_opens(
        &mut self,
        opened: Vec<([u8; 16], Option<OpenedPackToc>)>,
    ) -> Result<(), FormatError> {
        let valid = match &self.awaiting {
            Some(Awaiting::PackOpens(expected)) if opened.len() == expected.len() => opened
                .iter()
                .zip(expected)
                .all(|((got_id, _), req)| *got_id == req.pack_id),
            _ => false,
        };
        if !valid {
            self.fail_without_budget();
            return Err(FormatError::Corrupt {
                reason: "feed_pack_opens without a matching pending pack open",
            });
        }
        if let Err(err) = self
            .staged_packs
            .insert_opens_batch(opened, &self.inner_reader)
        {
            self.fail_without_budget();
            return Err(err);
        }
        self.awaiting = None;
        Ok(())
    }

    /// Runs the steps until an I/O request, a batch, or the end of the take.
    fn run_steps(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        loop {
            check_cancel(cancel)?;
            if let Some(batch) = self.emit_ready(budget.as_deref_mut())? {
                return Ok(ScanStep::Batch {
                    batch,
                    row_ids: None,
                });
            }
            if self.wave.is_none()
                && let Some(next) = self.waves.pop_front()
            {
                self.wave = Some(next);
            }
            let Some(mut wave) = self.wave.take() else {
                if let Some(batch) = self.flush_run(budget.as_deref_mut())? {
                    return Ok(ScanStep::Batch {
                        batch,
                        row_ids: None,
                    });
                }
                self.phase = Phase::Done;
                return Ok(ScanStep::Done);
            };
            match self.advance_wave(&mut wave, cancel, budget.as_deref_mut())? {
                Progress::Need(awaiting) => {
                    let step = awaiting.step();
                    self.wave = Some(wave);
                    self.awaiting = Some(awaiting);
                    return Ok(step);
                }
                // Batches already sit on `ready`: keep the wave and emit them at the top of the loop.
                Progress::Yield => self.wave = Some(wave),
                Progress::Done => self.evict_staged(),
            }
        }
    }

    /// Advances one wave as far as its staged bytes allow. Each row group's (or payload sub-wave's)
    /// batches are reserved on `budget` right after they are materialized.
    fn advance_wave(
        &mut self,
        wave: &mut WaveCtx,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Progress, FormatError> {
        if wave.block_cache.is_none() {
            if let Some(awaiting) = self.stage_blocks(wave)? {
                return Ok(Progress::Need(awaiting));
            }
            let fetched = self.inner_reader.fetch_blocks_and_lazy(
                &wave.wave_ranges,
                &[],
                &[],
                &wave.wave_dict_cols,
            )?;
            wave.block_cache = Some(Arc::new(fetched));
        }
        let primary = wave
            .block_cache
            .as_ref()
            .map(Arc::clone)
            .ok_or(FormatError::Corrupt {
                reason: "missing take_rows block cache",
            })?;
        let block_reader = BlockCacheReader::Map {
            primary,
            fallback: None,
            missing_reason: "missing take_rows fetched block",
            overflow_reason: "take_rows block key overflow",
        };

        if !self.has_payload_proj {
            let empty_chunks = ResolvedChunks::empty();
            while let Some(rg) = wave.rgs.pop_front() {
                check_cancel(cancel)?;
                let take_mbs = rg
                    .mb_rows
                    .into_iter()
                    .map(|(mb_idx, local)| (mb_idx, local, None, HashMap::new()))
                    .collect();
                let batches = self.inner_reader.materialize_take_mbs(
                    rg.rg_idx,
                    take_mbs,
                    &rg.plan,
                    &self.proj_indices,
                    &self.proj_schema,
                    &self.map_proj,
                    &self.projected_structs,
                    &empty_chunks,
                    &block_reader,
                    self.read_threads,
                )?;
                self.reserve_into(batches, budget.as_deref_mut())?;
            }
            return Ok(Progress::Done);
        }

        // Payload stage. Pass one decodes the payload references of every row group of the wave
        // (no I/O: the blocks are already fetched), as `take_rows_inner` does.
        if !wave.refs_decoded {
            for rg in wave.rgs.iter_mut() {
                check_cancel(cancel)?;
                self.decode_rg_refs(rg, &block_reader)?;
            }
            wave.refs_decoded = true;
        }
        // Pass two collects the chunk refs and loads the L0 directories, RG by RG.
        while let Some(rg) = wave.rgs.front_mut() {
            check_cancel(cancel)?;
            match self.prepare_rg(rg, &block_reader)? {
                PrepStep::Need(awaiting) => return Ok(Progress::Need(awaiting)),
                PrepStep::Ready(prepared) => {
                    wave.rgs.pop_front();
                    wave.prepared.push_back(prepared);
                }
            }
        }

        // Open every external pack the wave references (embedded packs are staged in `.cetra`).
        let merged = merged_ext_by_pack(&wave.prepared);
        let mut to_open: Vec<PackOpenRequest> = Vec::new();
        for &pidx in merged.keys() {
            let pack_id = self.pack_id(pidx)?;
            if self.staged_packs.is_missing(pack_id) {
                return Err(FormatError::MissingPack { pack_id });
            }
            if self.staged_packs.is_known(pack_id) {
                continue;
            }
            match resolve_pack_location(&self.meta, pack_id)? {
                PackLocation::RelativePath(relative_path) => {
                    if !to_open.iter().any(|r| r.pack_id == pack_id) {
                        to_open.push(PackOpenRequest {
                            pack_id,
                            relative_path,
                        });
                    }
                }
                PackLocation::Embedded { offset, len } => {
                    if let Some(awaiting) = self.embedded_open_need(wave, pack_id, offset, len)? {
                        return Ok(Progress::Need(awaiting));
                    }
                }
            }
        }
        if !to_open.is_empty() {
            return Ok(Progress::Need(Awaiting::PackOpens(to_open)));
        }

        if wave.units.is_none() {
            // Measured after the pack opens, like `take_rows_inner`: `max_mb_col_decoded_bytes` resolves packs.
            let units = self.plan_payload_units(&mut wave.prepared, &block_reader)?;
            wave.units = Some(units);
        }

        loop {
            if wave.unit.is_none() {
                let Some(next) = wave.units.as_mut().and_then(|units| units.pop_front()) else {
                    return Ok(Progress::Done);
                };
                wave.unit = Some(next);
            }
            let Some(mut unit) = wave.unit.take() else {
                return Err(FormatError::Corrupt {
                    reason: "missing take payload unit",
                });
            };
            match self.advance_unit(&mut unit, &block_reader, cancel, budget.as_deref_mut())? {
                Progress::Need(awaiting) => {
                    wave.unit = Some(unit);
                    return Ok(Progress::Need(awaiting));
                }
                Progress::Yield => {
                    wave.unit = Some(unit);
                    return Ok(Progress::Yield);
                }
                // Each unit stages its own bytes: evict the finished unit's transient ranges.
                Progress::Done => self.evict_staged(),
            }
        }
    }

    /// Splits the prepared row groups of a wave into payload units, as `take_rows_inner` does:
    /// one group when the wave fits in 128 MiB, otherwise groups of row groups that fit together
    /// and one split unit per row group larger than the target. Drains `prepared`.
    fn plan_payload_units(
        &self,
        prepared: &mut VecDeque<PreparedRg>,
        block_reader: &BlockCacheReader,
    ) -> Result<VecDeque<PayloadUnit>, FormatError> {
        let merged = merged_ext_by_pack(prepared);
        let (ext_c, ext_f) = self.inner_reader.measure_external_pack_bytes(&merged)?;
        let mut total_c = ext_c;
        let mut total_f = ext_f;
        let mut max_mbs = Vec::with_capacity(prepared.len());
        for prep in prepared.iter() {
            total_c = total_c.saturating_add(prep.l0_chunk_bytes);
            total_f = total_f.saturating_add(prep.l0_frame_bytes);
            let l0_src = prep.l0_dir.as_deref().map(|dir| L0PayloadSource::DirOnly {
                dir,
                rg_idx: prep.rg_idx,
                l0_offset: self.meta.rg_dir[prep.rg_idx].l0_payload_offset,
            });
            max_mbs.push(self.inner_reader.max_mb_col_decoded_bytes(
                prep.rg_idx,
                &prep.active_mbs,
                &self.proj_payload_cols,
                l0_src,
                block_reader,
            )?);
        }
        let max_col = max_mbs.iter().copied().max().unwrap_or(0);

        let mut units = VecDeque::new();
        if total_c <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
            && total_f <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
            && max_col <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
        {
            units.push_back(PayloadUnit::Group(GroupUnit {
                rgs: std::mem::take(prepared),
                ext: merged,
                ext_bytes: (ext_c, ext_f),
                resolved: None,
            }));
            return Ok(units);
        }

        // Wave-bounded fallback: row groups that fit together share a group; a row group that
        // does not fit alone is split into sub-waves.
        let mut sub_rgs: VecDeque<PreparedRg> = VecDeque::new();
        let mut sub_ext: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
        let mut sub_l0_c = 0usize;
        let mut sub_l0_f = 0usize;
        for (prep, max_mb) in std::mem::take(prepared).into_iter().zip(max_mbs) {
            let (rg_ext_c, rg_ext_f) = self
                .inner_reader
                .measure_external_pack_bytes(&prep.ext_by_pack)?;
            let rg_total_c = rg_ext_c.saturating_add(prep.l0_chunk_bytes);
            let rg_total_f = rg_ext_f.saturating_add(prep.l0_frame_bytes);
            if rg_total_c > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                || rg_total_f > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                || max_mb > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
            {
                self.flush_sub_group(&mut sub_rgs, &mut sub_ext, &mut units)?;
                sub_l0_c = 0;
                sub_l0_f = 0;
                units.push_back(PayloadUnit::Split(Box::new(
                    self.split_unit(prep, block_reader)?,
                )));
                continue;
            }
            if !sub_rgs.is_empty() {
                let mut trial = sub_ext.clone();
                for (&pidx, cids) in &prep.ext_by_pack {
                    trial.entry(pidx).or_default().extend(cids);
                }
                let (tc, tf) = self.inner_reader.measure_external_pack_bytes(&trial)?;
                let trial_c = tc
                    .saturating_add(sub_l0_c)
                    .saturating_add(prep.l0_chunk_bytes);
                let trial_f = tf
                    .saturating_add(sub_l0_f)
                    .saturating_add(prep.l0_frame_bytes);
                if trial_c > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                    || trial_f > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                {
                    self.flush_sub_group(&mut sub_rgs, &mut sub_ext, &mut units)?;
                    sub_l0_c = 0;
                    sub_l0_f = 0;
                }
            }
            for (&pidx, cids) in &prep.ext_by_pack {
                sub_ext.entry(pidx).or_default().extend(cids);
            }
            sub_l0_c = sub_l0_c.saturating_add(prep.l0_chunk_bytes);
            sub_l0_f = sub_l0_f.saturating_add(prep.l0_frame_bytes);
            sub_rgs.push_back(prep);
        }
        self.flush_sub_group(&mut sub_rgs, &mut sub_ext, &mut units)?;
        Ok(units)
    }

    /// Queues the pending row groups as one group unit, if there are any.
    fn flush_sub_group(
        &self,
        rgs: &mut VecDeque<PreparedRg>,
        ext: &mut BTreeMap<u16, BTreeSet<u32>>,
        units: &mut VecDeque<PayloadUnit>,
    ) -> Result<(), FormatError> {
        if rgs.is_empty() {
            return Ok(());
        }
        let ext = std::mem::take(ext);
        let ext_bytes = self.inner_reader.measure_external_pack_bytes(&ext)?;
        units.push_back(PayloadUnit::Group(GroupUnit {
            rgs: std::mem::take(rgs),
            ext,
            ext_bytes,
            resolved: None,
        }));
        Ok(())
    }

    /// Builds the split unit of one row group: its sub-waves come from `split_payload_waves_multi`.
    fn split_unit(
        &self,
        prep: PreparedRg,
        block_reader: &BlockCacheReader,
    ) -> Result<SplitUnit, FormatError> {
        let l0_offset = self.meta.rg_dir[prep.rg_idx].l0_payload_offset;
        let l0_src = prep.l0_dir.as_deref().map(|dir| L0PayloadSource::DirOnly {
            dir,
            rg_idx: prep.rg_idx,
            l0_offset,
        });
        let pwaves: VecDeque<Vec<(usize, Bitmap)>> = self
            .inner_reader
            .split_payload_waves_multi(
                prep.rg_idx,
                &prep.active_mbs,
                &self.proj_payload_cols,
                l0_src,
                block_reader,
            )?
            .into();
        let mut last_wave = vec![0usize; prep.active_mbs.len()];
        for (wi, pw) in pwaves.iter().enumerate() {
            for &(pos, _) in pw {
                last_wave[pos] = wi;
            }
        }
        Ok(SplitUnit {
            rg_idx: prep.rg_idx,
            plan: prep.plan,
            l0_dir: prep.l0_dir,
            slots: prep.active_mbs.into_iter().map(Some).collect(),
            last_wave,
            pwaves,
            next: 0,
            sub: None,
        })
    }

    /// Advances one payload unit; `Done` means its batches are in `out`.
    fn advance_unit(
        &mut self,
        unit: &mut PayloadUnit,
        block_reader: &BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Progress, FormatError> {
        match unit {
            PayloadUnit::Group(group) => self.advance_group(group, block_reader, cancel, budget),
            PayloadUnit::Split(split) => self.advance_split(split, block_reader, cancel, budget),
        }
    }

    /// Stages and resolves a group's external packs, then materializes its row groups.
    fn advance_group(
        &mut self,
        group: &mut GroupUnit,
        block_reader: &BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Progress, FormatError> {
        if group.resolved.is_none() {
            if let Some(awaiting) = self.stage_ext_packs(&group.ext)? {
                return Ok(Progress::Need(awaiting));
            }
            group.resolved = Some(self.inner_reader.resolve_external_pack_chunks(
                group.ext.clone(),
                self.read_threads,
                PackCoalesceMode::Point,
            )?);
        }
        match self.materialize_prepared(group, block_reader, cancel, budget)? {
            Some(awaiting) => Ok(Progress::Need(awaiting)),
            None => Ok(Progress::Done),
        }
    }

    /// Materializes a split row group one payload sub-wave at a time, as `take_rows_inner` does.
    /// Each sub-wave's batches are queued on `ready` and the unit yields after it, so the caller
    /// emits them before the next sub-wave is materialized.
    fn advance_split(
        &mut self,
        split: &mut SplitUnit,
        block_reader: &BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Progress, FormatError> {
        if split.sub.is_none() {
            let Some(pw) = split.pwaves.pop_front() else {
                return Ok(Progress::Done);
            };
            check_cancel(cancel)?;
            let wi = split.next;
            split.next += 1;
            let mut wave_mbs: Vec<ActiveMiniBlock> = Vec::with_capacity(pw.len());
            for (pos, sub_mask) in pw {
                if split.last_wave[pos] == wi {
                    if let Some((mb_idx, _, p1)) = split.slots[pos].take() {
                        wave_mbs.push((mb_idx, sub_mask, p1));
                    }
                } else if let Some((mb_idx, _, p1)) = split.slots[pos].as_ref() {
                    wave_mbs.push((*mb_idx, sub_mask, clone_decoded_p1_for_wave(p1)));
                }
            }
            self.inner_reader.ensure_rg_payload_refs_decoded(
                split.rg_idx,
                &mut wave_mbs,
                &self.proj_payload_cols,
                block_reader,
                self.read_threads,
            )?;
            let (ext, l0_cids) = self.inner_reader.collect_chunk_refs_for_mbs(
                split.rg_idx,
                &wave_mbs,
                &self.proj_payload_cols,
                block_reader,
            )?;
            let ext_bytes = self.inner_reader.measure_external_pack_bytes(&ext)?;
            split.sub = Some(SubWave {
                wave_mbs,
                ext,
                ext_bytes,
                l0_cids,
                resolved: None,
            });
        }
        let Some(sub) = split.sub.as_mut() else {
            return Err(FormatError::Corrupt {
                reason: "missing take sub-wave",
            });
        };
        if sub.resolved.is_none() {
            if let Some(awaiting) = self.stage_ext_packs(&sub.ext)? {
                return Ok(Progress::Need(awaiting));
            }
            sub.resolved = Some(self.inner_reader.resolve_external_pack_chunks(
                sub.ext.clone(),
                self.read_threads,
                PackCoalesceMode::Point,
            )?);
        }
        if !sub.l0_cids.is_empty() {
            let l0 = split.l0_dir.as_deref().ok_or(FormatError::Corrupt {
                reason: "missing L0 local payload region",
            })?;
            let ext = sub.resolved.as_mut().ok_or(FormatError::Corrupt {
                reason: "missing resolved external chunks",
            })?;
            if let Some(awaiting) =
                self.stage_l0_into(split.rg_idx, l0, &sub.l0_cids, sub.ext_bytes, ext)?
            {
                return Ok(Progress::Need(awaiting));
            }
        }
        let Some(SubWave {
            wave_mbs, resolved, ..
        }) = split.sub.take()
        else {
            return Err(FormatError::Corrupt {
                reason: "missing take sub-wave",
            });
        };
        let ext = resolved.ok_or(FormatError::Corrupt {
            reason: "missing resolved external chunks",
        })?;
        let take_mbs = wave_mbs
            .into_iter()
            .map(|(mb_idx, sub_mask, p1)| {
                let idxs: Vec<usize> = sub_mask.iter_ones().collect();
                (mb_idx, idxs, Some(sub_mask), p1)
            })
            .collect();
        let batches = self.inner_reader.materialize_take_mbs(
            split.rg_idx,
            take_mbs,
            &split.plan,
            &self.proj_indices,
            &self.proj_schema,
            &self.map_proj,
            &self.projected_structs,
            &ext,
            block_reader,
            self.read_threads,
        )?;
        self.reserve_into(batches, budget)?;
        self.evict_staged();
        Ok(Progress::Yield)
    }

    /// Stages the uncovered pack ranges of every pack in `ext`, or `None` when all are staged.
    fn stage_ext_packs(
        &self,
        ext: &BTreeMap<u16, BTreeSet<u32>>,
    ) -> Result<Option<Awaiting>, FormatError> {
        // Pass 1: validate every pack and the cumulative decode budget across all of them
        // before any pack GET is issued.
        let (mut total_chunk_bytes, mut total_frame_bytes) = (0usize, 0usize);
        let mut opened = Vec::with_capacity(ext.len());
        for (&pidx, cids) in ext {
            let pack_id = self.pack_id(pidx)?;
            let (staged, pack) = self
                .staged_packs
                .get_open(pack_id)
                .ok_or(FormatError::MissingPack { pack_id })?;
            let cids: Vec<u32> = cids.iter().copied().collect();
            pack.check_chunks_budget(&cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            opened.push((pack_id, staged, pack, cids));
        }
        // Pass 2: collect all uncovered targets across `opened`.
        let mut targets: Vec<AwaitingTarget> = Vec::new();
        for (pack_id, staged, pack, cids) in opened {
            let (_, ranges, _, _) = pack.prepare_frame_chunk_groups(&cids)?;
            if let Some(entry) = self.pack_need_target(pack_id, &staged, &pack, ranges)?
                && !targets.iter().any(|t| t.target == entry.target)
            {
                targets.push(entry);
            }
        }
        if targets.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Awaiting::Ranges {
                targets,
                prefetch: Vec::new(),
            }))
        }
    }

    /// Stages the missing L0 frames of `l0_cids`, installs them, and sets them on `ext`.
    /// Returns the pending request, or `None` once the L0 chunks are installed.
    fn stage_l0_into(
        &self,
        rg_idx: usize,
        l0: &L0PayloadDir,
        l0_cids: &BTreeSet<u32>,
        ext_bytes: (usize, usize),
        ext: &mut ResolvedChunks,
    ) -> Result<Option<Awaiting>, FormatError> {
        let rg_entry = &self.meta.rg_dir[rg_idx];
        let l0_vec: Vec<u32> = l0_cids.iter().copied().collect();
        let (mut combined_c, mut combined_f) = ext_bytes;
        l0.check_chunks_budget(&l0_vec, &mut combined_c, &mut combined_f)?;
        let plan = l0.plan_missing_frame_ranges(
            &self.inner_reader.caches,
            rg_idx,
            rg_entry.l0_payload_offset,
            &l0_vec,
        )?;
        let raw: Vec<(u64, u64)> = plan
            .missing
            .iter()
            .map(|&(_, start, end, _)| (start, end))
            .collect();
        if !raw.is_empty() {
            let (spans, _) = plan_coalesced_blocks(
                &raw,
                self.is_remote,
                self.staged_cetra.retained_tail_start(),
            )?;
            if let Some(awaiting) = self.cetra_need(&spans, Vec::new())? {
                return Ok(Some(awaiting));
            }
        }
        let fetched = fetch_exact_blocks(self.staged_cetra.as_ref(), &raw)?;
        let entries =
            l0.install_fetched_frames(&self.inner_reader.caches, rg_idx, plan, &fetched)?;
        ext.set_l0(entries);
        Ok(None)
    }

    /// Stages the `.cetra` blocks and lazy indexes of a wave (coalesced like `fetch_blocks_and_lazy`).
    fn stage_blocks(&self, wave: &WaveCtx) -> Result<Option<Awaiting>, FormatError> {
        let lazy =
            self.inner_reader
                .collect_missing_lazy_entries(&[], &[], &wave.wave_dict_cols)?;
        let mut all: Vec<(u64, u64)> = wave.wave_ranges.clone();
        for entry in &lazy {
            let end = entry.offset.checked_add(u64::from(entry.len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "lazy index end offset overflow",
                },
            )?;
            all.push((entry.offset, end));
        }
        if all.is_empty() {
            return Ok(None);
        }
        let (spans, _) = plan_coalesced_blocks(
            &all,
            self.is_remote,
            self.staged_cetra.retained_tail_start(),
        )?;
        let prefetch = eligible_prefetch_packs(
            &self.meta,
            self.is_remote,
            wave.eligible_prefetch,
            &self.staged_packs,
        )?;
        self.cetra_need(&spans, prefetch)
    }

    /// First pass of a wave's payload stage: builds the row masks of one row group and decodes its
    /// payload references into `rg.active_mbs`. No I/O: the blocks are already fetched.
    fn decode_rg_refs(
        &self,
        rg: &mut TouchedRg,
        block_reader: &BlockCacheReader,
    ) -> Result<(), FormatError> {
        let rg_idx = rg.rg_idx;
        let mut active_mbs: Vec<ActiveMiniBlock> = Vec::with_capacity(rg.mb_rows.len());
        for (mb_idx, local_indices) in &rg.mb_rows {
            let mb_row_count = self
                .meta
                .rg_blocks(0, rg_idx)
                .get(*mb_idx)
                .ok_or(FormatError::Corrupt {
                    reason: "mini-block index out of bounds",
                })?
                .row_count as usize;
            let mask = mask_from_indices(mb_row_count, local_indices);
            active_mbs.push((*mb_idx, mask, HashMap::new()));
        }
        self.inner_reader.ensure_rg_payload_refs_decoded(
            rg_idx,
            &mut active_mbs,
            &self.proj_payload_cols,
            block_reader,
            self.read_threads,
        )?;
        rg.active_mbs = active_mbs;
        Ok(())
    }

    /// Second pass of a wave's payload stage: collects the chunk refs of one row group, loads its
    /// L0 directory when needed, and measures its L0 chunks. Moves `rg.active_mbs` out when ready.
    fn prepare_rg(
        &self,
        rg: &mut TouchedRg,
        block_reader: &BlockCacheReader,
    ) -> Result<PrepStep, FormatError> {
        let rg_idx = rg.rg_idx;
        let (ext_by_pack, l0_cids) = self.inner_reader.collect_chunk_refs_for_mbs(
            rg_idx,
            &rg.active_mbs,
            &self.proj_payload_cols,
            block_reader,
        )?;
        let l0_dir = if rg.need_l0_payload && !l0_cids.is_empty() {
            if let Some(awaiting) = self.l0_header_need(rg_idx)? {
                return Ok(PrepStep::Need(awaiting));
            }
            Some(self.inner_reader.load_l0_dir(rg_idx)?)
        } else {
            None
        };
        let rg_entry = &self.meta.rg_dir[rg_idx];
        let l0_src = l0_dir.as_deref().map(|dir| L0PayloadSource::DirOnly {
            dir,
            rg_idx,
            l0_offset: rg_entry.l0_payload_offset,
        });
        let (l0_chunk_bytes, l0_frame_bytes) = if l0_cids.is_empty() {
            (0, 0)
        } else {
            let l0 = l0_src.ok_or(FormatError::Corrupt {
                reason: "missing L0 local payload region",
            })?;
            l0.measure_chunks_bytes(&l0_cids)?
        };
        Ok(PrepStep::Ready(PreparedRg {
            rg_idx,
            mb_rows: rg.mb_rows.clone(),
            plan: Arc::clone(&rg.plan),
            l0_dir,
            active_mbs: std::mem::take(&mut rg.active_mbs),
            ext_by_pack,
            l0_cids,
            l0_chunk_bytes,
            l0_frame_bytes,
        }))
    }

    /// Stages the `.cetra` directory bytes that `load_l0_dir` reads in one wave, unless it is cached.
    fn l0_header_need(&self, rg_idx: usize) -> Result<Option<Awaiting>, FormatError> {
        let cached = self
            .inner_reader
            .caches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .l0_dirs
            .contains_key(&rg_idx);
        if cached {
            return Ok(None);
        }
        let rg = &self.meta.rg_dir[rg_idx];
        let region_len = u64::from(rg.l0_payload_len);
        if region_len < 16 {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload header",
            });
        }
        let init_len = u64::from(rg.l0_dir_len);
        if init_len < 16 || init_len > region_len {
            return Err(FormatError::Corrupt {
                reason: "invalid l0_dir_len for L0 payload",
            });
        }
        let init_end =
            rg.l0_payload_offset
                .checked_add(init_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 dir init range overflow",
                })?;
        let init_range = rg.l0_payload_offset..init_end;
        if let Some(awaiting) = self.cetra_need(std::slice::from_ref(&init_range), Vec::new())? {
            return Ok(Some(awaiting));
        }
        Ok(None)
    }

    /// Opens an embedded pack with a [`PackOpenMachine`] over `.cetra` bytes staged in `staged_cetra`
    /// (Rule A). Returns the pending request, or `None` once the pack is registered.
    fn embedded_open_need(
        &self,
        wave: &mut WaveCtx,
        pack_id: [u8; 16],
        off: u64,
        len: u64,
    ) -> Result<Option<Awaiting>, FormatError> {
        if wave.open.is_none() {
            wave.open = Some((PackOpenMachine::new(len, self.is_remote, None)?, pack_id));
        }
        loop {
            let Some((machine, open_id)) = wave.open.as_mut() else {
                return Err(FormatError::Corrupt {
                    reason: "missing embedded pack open",
                });
            };
            if *open_id != pack_id {
                return Err(FormatError::Corrupt {
                    reason: "embedded pack open does not match the pack being opened",
                });
            }
            match machine.poll()? {
                PackOpenStep::NeedRange(range) => {
                    let (_, mut translated) =
                        translate_pack_ranges(Some((off, len)), pack_id, vec![range])?;
                    let cetra_range = translated.pop().ok_or(FormatError::Corrupt {
                        reason: "embedded pack range translation is empty",
                    })?;
                    if let Some(awaiting) =
                        self.cetra_need(std::slice::from_ref(&cetra_range), Vec::new())?
                    {
                        return Ok(Some(awaiting));
                    }
                    let buf = self.staged_cetra.read_range(cetra_range)?;
                    machine.feed(buf)?;
                }
                PackOpenStep::Done(opened) => {
                    wave.open = None;
                    let opened = OpenedPackToc {
                        retained_tail: embedded_pack_tail(
                            &self.staged_cetra,
                            off,
                            len,
                            opened.retained_tail.clone(),
                        ),
                        ..opened
                    };
                    self.staged_packs
                        .insert_open(pack_id, opened, &self.inner_reader)?;
                    return Ok(None);
                }
            }
        }
    }

    /// Stages the pack-relative frame ranges of one external or embedded pack (Rule B).
    fn pack_need_target(
        &self,
        pack_id: [u8; 16],
        staged: &StagedRangeReader,
        pack: &ChunkPackReader,
        ranges: Vec<Range<u64>>,
    ) -> Result<Option<AwaitingTarget>, FormatError> {
        if ranges.is_empty() {
            return Ok(None);
        }
        // Mirrors `ChunkPackReader`'s remote coalescing: only a remote reader with several ranges
        // coalesces, and the staged bytes cover the coalesced spans the pack then reads exactly.
        let spans = if self.is_remote && ranges.len() > 1 {
            plan_pack_coalesced_ranges(
                &ranges,
                pack.retained_tail_start(),
                PackCoalesceMode::Point,
            )?
            .spans
        } else {
            ranges
        };
        let missing = staged.missing_subranges(&spans)?;
        if missing.is_empty() {
            return Ok(None);
        }
        let (target, wire) =
            translate_pack_ranges(self.meta.embedded_pack(), pack_id, missing.clone())?;
        Ok(Some(AwaitingTarget {
            target,
            wire,
            dest: Dest::Pack(pack_id),
            dest_ranges: missing,
        }))
    }

    /// Reads the missing L0 frames, installs them, and materializes every prepared row group of the
    /// wave in order. Returns the pending request, or `None` once every row group is materialized.
    fn materialize_prepared(
        &mut self,
        group: &mut GroupUnit,
        block_reader: &BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<Awaiting>, FormatError> {
        let ext_bytes = group.ext_bytes;
        let ext = group.resolved.as_mut().ok_or(FormatError::Corrupt {
            reason: "missing resolved external chunks",
        })?;
        while let Some(prep) = group.rgs.front() {
            check_cancel(cancel)?;
            ext.clear_l0();
            if !prep.l0_cids.is_empty() {
                let l0 = prep.l0_dir.as_deref().ok_or(FormatError::Corrupt {
                    reason: "missing L0 local payload region",
                })?;
                if let Some(awaiting) =
                    self.stage_l0_into(prep.rg_idx, l0, &prep.l0_cids, ext_bytes, ext)?
                {
                    return Ok(Some(awaiting));
                }
            }
            let prep = group.rgs.pop_front().ok_or(FormatError::Corrupt {
                reason: "missing prepared take row group",
            })?;
            let take_mbs = prep
                .mb_rows
                .into_iter()
                .zip(prep.active_mbs)
                .map(|((mb_idx, local), (_, mask, p1))| (mb_idx, local, Some(mask), p1))
                .collect();
            let batches = self.inner_reader.materialize_take_mbs(
                prep.rg_idx,
                take_mbs,
                &prep.plan,
                &self.proj_indices,
                &self.proj_schema,
                &self.map_proj,
                &self.projected_structs,
                ext,
                block_reader,
                self.read_threads,
            )?;
            ext.clear_l0();
            self.reserve_into(batches, budget.as_deref_mut())?;
        }
        Ok(None)
    }

    /// Stages the uncovered `.cetra` spans of `spans` as one request, or `None` when all are staged.
    /// A span with several missing pieces is requested whole, as `fetch_coalesced_blocks` does:
    /// cutting it around staged bytes would split one GET. A span with exactly one missing piece
    /// requests only that piece, so a retained tail is not downloaded again. scan.rs `cetra_wave`
    /// requests the whole span in that single-gap case, so the byte ranges differ from it there
    /// (one GET either way).
    fn cetra_need(
        &self,
        spans: &[Range<u64>],
        prefetch: Vec<PackOpenRequest>,
    ) -> Result<Option<Awaiting>, FormatError> {
        let mut needed: Vec<Range<u64>> = Vec::new();
        for span in spans {
            let missing = self
                .staged_cetra
                .missing_subranges(std::slice::from_ref(span))?;
            match missing.as_slice() {
                [] => {}
                [single] => needed.push(single.clone()),
                _ => needed.push(span.clone()),
            }
        }
        if needed.is_empty() {
            return Ok(None);
        }
        Ok(Some(Awaiting::Ranges {
            targets: vec![AwaitingTarget {
                target: IoTarget::Cetra,
                wire: needed.clone(),
                dest: Dest::Cetra,
                dest_ranges: needed,
            }],
            prefetch,
        }))
    }

    fn pack_id(&self, pidx: u16) -> Result<[u8; 16], FormatError> {
        self.meta
            .schema_meta
            .pack_ids
            .get(usize::from(pidx))
            .copied()
            .ok_or(FormatError::Corrupt {
                reason: "payload ref pack_idx out of bounds",
            })
    }

    /// Reserves the bytes of the batches one row group (or payload sub-wave) just materialized,
    /// as `reserve_batches` does in `take_rows_inner` right after each one, and queues them on
    /// `ready` with the bytes they hold. A failed reservation queues nothing for these batches.
    fn reserve_into(
        &mut self,
        batches: Vec<DecodedBatch>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<(), FormatError> {
        let budgeted = budget.is_some();
        let sizes: Vec<usize> = batches.iter().map(DecodedBatch::memory_bytes).collect();
        let bytes = sizes.iter().copied().fold(0usize, usize::saturating_add);
        if let Some(bud) = budget
            && bytes > 0
        {
            bud.try_grow(bytes)
                .map_err(|_| FormatError::MemoryExceeded)?;
        }
        if budgeted {
            self.ready_reserved = self.ready_reserved.saturating_add(bytes);
        }
        self.ready.extend(
            batches
                .into_iter()
                .zip(sizes)
                .map(|(batch, size)| (batch, if budgeted { size } else { 0 })),
        );
        Ok(())
    }

    /// Moves ready batches into the coalescing run; returns a merged batch when the run is full.
    fn emit_ready(
        &mut self,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<DecodedBatch>, FormatError> {
        loop {
            let Some((front, _)) = self.ready.front() else {
                return Ok(None);
            };
            let rows = front.num_rows();
            let bytes = estimate_batch_bytes(front);
            let exceeds = !self.run.is_empty()
                && !self.proj_indices.is_empty()
                && (self
                    .run_rows
                    .checked_add(rows)
                    .is_none_or(|r| r > TAKE_COALESCE_MAX_ROWS)
                    || self
                        .run_bytes
                        .checked_add(bytes)
                        .is_none_or(|n| n > TAKE_COALESCE_MAX_BYTES));
            if exceeds {
                return self.flush_run(budget);
            }
            let Some((batch, reserved)) = self.ready.pop_front() else {
                return Ok(None);
            };
            self.ready_reserved = self.ready_reserved.saturating_sub(reserved);
            self.run_reserved = self.run_reserved.saturating_add(reserved);
            self.run_rows = self.run_rows.saturating_add(rows);
            self.run_bytes = self.run_bytes.saturating_add(bytes);
            self.run.push(batch);
        }
    }

    /// Merges the coalescing run into one batch (`coalesce_take_batches`'s rule) and resizes its
    /// reservation to the merged batch's bytes.
    fn flush_run(
        &mut self,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<DecodedBatch>, FormatError> {
        if self.run.is_empty() {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(1);
        flush_take_run(&self.proj_schema, &mut self.run, self.run_rows, &mut out)?;
        let merged = out.pop().ok_or(FormatError::Corrupt {
            reason: "take run produced no batch",
        })?;
        if let Some(bud) = budget {
            let final_bytes = merged.memory_bytes();
            if final_bytes > self.run_reserved {
                bud.try_grow(final_bytes - self.run_reserved)
                    .map_err(|_| FormatError::MemoryExceeded)?;
            } else {
                bud.shrink(self.run_reserved - final_bytes);
            }
        }
        self.run_rows = 0;
        self.run_bytes = 0;
        self.run_reserved = 0;
        Ok(Some(merged))
    }

    /// Drops the transient staged bytes of `.cetra` and of every pack (retained tails are kept).
    fn evict_staged(&self) {
        self.staged_cetra.clear_staged();
        self.staged_packs.clear_staged();
    }

    /// Drops every queued batch and makes the machine sticky-`Failed`; the reservation is kept
    /// until the next `poll` (or `release_reserved`) gives it back.
    fn fail_without_budget(&mut self) {
        self.phase = Phase::Failed;
        self.ready.clear();
        self.run.clear();
        self.run_rows = 0;
        self.run_bytes = 0;
        self.wave = None;
        self.waves.clear();
        self.awaiting = None;
    }

    fn fail(&mut self, budget: Option<&mut (dyn MemoryBudget + '_)>) {
        self.fail_without_budget();
        self.release_reserved(budget);
    }

    /// Gives back every byte this machine still holds on `budget`.
    fn release_reserved(&mut self, budget: Option<&mut (dyn MemoryBudget + '_)>) {
        let total = self.run_reserved.saturating_add(self.ready_reserved);
        if let Some(bud) = budget
            && total > 0
        {
            bud.shrink(total);
        }
        self.run_reserved = 0;
        self.ready_reserved = 0;
    }
}

fn check_cancel(cancel: Option<&Arc<dyn CancelFlag>>) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        Err(FormatError::Cancelled)
    } else {
        Ok(())
    }
}

/// External pack reads of every prepared row group of a wave, merged per pack index.
fn merged_ext_by_pack(prepared: &VecDeque<PreparedRg>) -> BTreeMap<u16, BTreeSet<u32>> {
    let mut merged: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
    for prep in prepared {
        for (&pidx, cids) in &prep.ext_by_pack {
            merged.entry(pidx).or_default().extend(cids);
        }
    }
    merged
}

/// Partitions the touched row groups of `row_ids` into `.cetra` I/O waves of at most
/// [`IO_WAVE_MAX_BYTES`] each, following `CetraReader::take_rows_inner`.
/// The mini-block entry `mb` of one column's row group, or `Corrupt` when the index is out of
/// bounds (the index comes from the file's directories, so it is checked rather than trusted).
fn mini_block_at(blks: &[BlockEntry], mb: usize) -> Result<&BlockEntry, FormatError> {
    blks.get(mb).ok_or(FormatError::Corrupt {
        reason: "mini-block index out of bounds",
    })
}

/// Whether any projected payload column of any row group of `group` has a non-null mini-block
/// among the touched ones (`eligible_prefetch` of a wave). False without projected payload columns.
fn any_non_null_payload(
    meta: &CetraFileMeta,
    group: &[TouchedRg],
    proj_payload_cols: &[usize],
) -> Result<bool, FormatError> {
    for item in group {
        for &cidx in proj_payload_cols {
            let blks = meta.rg_blocks(cidx, item.rg_idx);
            for (mb_idx, _) in &item.mb_rows {
                if mini_block_at(blks, *mb_idx)?.encoding != Encoding::ConstNull {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn plan_take_waves(
    meta: &CetraFileMeta,
    inner: &CetraReader,
    row_ids: &[u64],
    proj_indices: &[usize],
    projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
    map_proj: &Arc<HashMap<usize, MapReadMode>>,
    proj_payload_cols: &[usize],
) -> Result<VecDeque<WaveCtx>, FormatError> {
    let total_rows = meta.postscript.row_count;
    if row_ids.is_empty() || total_rows == 0 || meta.col_dir.is_empty() || meta.rg_dir.is_empty() {
        return Ok(VecDeque::new());
    }
    let mut sorted_rows: Vec<u64> = row_ids
        .iter()
        .copied()
        .filter(|&r| r < total_rows)
        .collect();
    sorted_rows.sort_unstable();
    sorted_rows.dedup();

    // Map each sorted global row index -> (rg_idx, mb_idx, local_row) via binary search.
    let mut touched_rgs: Vec<(usize, Vec<TouchedMbRows>)> = Vec::new();
    for row_idx in sorted_rows {
        let rg_idx = meta
            .rg_dir
            .partition_point(|rg| u64::from(rg.first_row) <= row_idx)
            .saturating_sub(1);
        let mb_blks = meta.rg_blocks(0, rg_idx);
        let mb_idx = mb_blks
            .partition_point(|b| u64::from(b.first_row) <= row_idx)
            .saturating_sub(1);
        let mb_blk = mb_blks.get(mb_idx).ok_or(FormatError::Corrupt {
            reason: "mini-block index out of bounds during take_rows",
        })?;
        let local_row = row_idx
            .checked_sub(u64::from(mb_blk.first_row))
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(FormatError::Corrupt {
                reason: "row index precedes mini-block first_row",
            })?;
        if local_row >= mb_blk.row_count as usize {
            return Err(FormatError::Corrupt {
                reason: "row index exceeds mini-block row_count",
            });
        }
        if touched_rgs.last().is_none_or(|(r, _)| *r != rg_idx) {
            touched_rgs.push((rg_idx, Vec::new()));
        }
        let Some((_, mb_list)) = touched_rgs.last_mut() else {
            return Err(FormatError::Corrupt {
                reason: "missing touched row group entry",
            });
        };
        if mb_list.last().is_none_or(|(m, _)| *m != mb_idx) {
            mb_list.push((mb_idx, Vec::new()));
        }
        let Some((_, local_indices)) = mb_list.last_mut() else {
            return Err(FormatError::Corrupt {
                reason: "missing touched mini-block entry",
            });
        };
        local_indices.push(local_row);
    }

    let mut touched_with_plans: Vec<TouchedRg> = Vec::with_capacity(touched_rgs.len());
    for (rg_idx, mb_rows) in touched_rgs {
        let surviving_mbs: Vec<usize> = mb_rows.iter().map(|(mb, _)| *mb).collect();
        let plan = Arc::new(inner.build_rg_io_plan(
            rg_idx,
            &surviving_mbs,
            proj_indices,
            projected_structs,
            map_proj,
            None,
            &TimeRange::unbounded(),
            &[],
            &[],
            &[],
            &[],
        ));
        let mut dict_cols = Vec::new();
        for &pidx in plan.all_phys_cols() {
            if (meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0 {
                let blks = meta.rg_blocks(pidx, rg_idx);
                let mut any_dict = false;
                for &mb in &surviving_mbs {
                    if mini_block_at(blks, mb)?.encoding == Encoding::Dict {
                        any_dict = true;
                        break;
                    }
                }
                if any_dict {
                    dict_cols.push(pidx);
                }
            }
        }

        let rg = &meta.rg_dir[rg_idx];
        let mut ranges = Vec::new();
        let mut rg_bytes = 0u64;
        let mut need_l0_payload = false;
        for &mb_idx in &surviving_mbs {
            for &pidx in plan.all_phys_cols() {
                let blk = mini_block_at(meta.rg_blocks(pidx, rg_idx), mb_idx)?;
                if blk.stored_len > 0 {
                    let total = (BLOCK_FRAME_HEADER_LEN as u64)
                        .checked_add(u64::from(blk.stored_len))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "take_rows block length overflow",
                        })?;
                    let end = blk
                        .offset
                        .checked_add(total)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "take_rows block end overflow",
                        })?;
                    ranges.push((blk.offset, end));
                    rg_bytes = rg_bytes.saturating_add(total);
                }
                if meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload
                    && rg.l0_payload_len > 0
                {
                    need_l0_payload = true;
                }
            }
        }
        let _ = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "take_rows L0 payload end overflow",
            })?;

        touched_with_plans.push(TouchedRg {
            rg_idx,
            mb_rows,
            plan,
            ranges,
            rg_bytes,
            need_l0_payload,
            dict_cols,
            active_mbs: Vec::new(),
        });
    }

    let mut groups: Vec<Vec<TouchedRg>> = Vec::new();
    let mut cur_wave: Vec<TouchedRg> = Vec::new();
    let mut cur_wave_bytes = 0u64;
    for item in touched_with_plans {
        if !cur_wave.is_empty() && cur_wave_bytes.saturating_add(item.rg_bytes) > IO_WAVE_MAX_BYTES
        {
            groups.push(std::mem::take(&mut cur_wave));
            cur_wave_bytes = 0;
        }
        cur_wave_bytes = cur_wave_bytes.saturating_add(item.rg_bytes);
        cur_wave.push(item);
    }
    if !cur_wave.is_empty() {
        groups.push(cur_wave);
    }

    let mut waves = VecDeque::with_capacity(groups.len());
    for group in groups {
        let mut wave_ranges = Vec::new();
        let mut wave_dict_cols = Vec::new();
        for item in &group {
            wave_ranges.extend_from_slice(&item.ranges);
            wave_dict_cols.extend_from_slice(&item.dict_cols);
        }
        let eligible_prefetch = any_non_null_payload(meta, &group, proj_payload_cols)?;
        waves.push_back(WaveCtx {
            rgs: group.into(),
            wave_ranges,
            wave_dict_cols,
            eligible_prefetch,
            block_cache: None,
            prepared: VecDeque::new(),
            open: None,
            refs_decoded: false,
            units: None,
            unit: None,
        });
    }
    Ok(waves)
}

/// Drives a [`TakeRowsMachine`] to completion over a [`RangeReader`] and an optional
/// [`PackResolver`] of already-opened packs.
///
/// `NeedRanges` reads `Cetra` ranges from `reader` and `Pack` ranges from the pack (opened earlier
/// through `packs`). `NeedPackOpen` takes the pack from `packs` (`MissingPack` or no resolver means
/// unavailable). Non-`MissingPack` errors propagate. On any error the collected batches are dropped
/// and `budget` shrinks back to its size on entry. Zero async, zero `block_on`.
pub fn drive_take_sync(
    machine: &mut TakeRowsMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    mut budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError> {
    let res_before = budget.as_ref().map(|b| b.size());
    let outcome = drive_take_loop(machine, reader, packs, cancel, budget.as_deref_mut());
    if outcome.is_err() {
        // Fail the machine first: it releases the bytes it still reserves (and turns sticky
        // `Failed`), so the shrink below only returns what the driver left on the budget and
        // a later `poll` cannot release the same bytes twice.
        machine.fail(budget.as_deref_mut());
        if let (Some(bud), Some(before)) = (budget, res_before)
            && bud.size() > before
        {
            bud.shrink(bud.size() - before);
        }
    }
    outcome
}

fn drive_take_loop(
    machine: &mut TakeRowsMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    mut budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError> {
    let mut batches = Vec::new();
    let mut opened: HashMap<[u8; 16], Arc<ChunkPackReader>> = HashMap::new();
    loop {
        match machine.poll(cancel, budget.as_deref_mut())? {
            ScanStep::NeedPackOpen { packs: to_open } => {
                let mut results = Vec::with_capacity(to_open.len());
                for req in to_open {
                    let resolved = match packs {
                        Some(resolver) => match resolver
                            .resolve_with_hint(req.pack_id, machine.meta.pack_hint(req.pack_id))
                        {
                            Ok(pack) => Some(pack),
                            Err(FormatError::MissingPack { .. }) => None,
                            Err(err) => return Err(err),
                        },
                        None => None,
                    };
                    match resolved {
                        Some(pack) => {
                            results.push((req.pack_id, Some(pack.opened_pack_toc())));
                            opened.insert(req.pack_id, pack);
                        }
                        None => results.push((req.pack_id, None)),
                    }
                }
                machine.feed_pack_opens(results)?;
            }
            ScanStep::NeedRanges { requests, .. } => {
                let mut responses = Vec::with_capacity(requests.len());
                for req in requests {
                    let bufs = match req.target {
                        IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                        IoTarget::Pack(pack_id) => {
                            let pack = match opened.get(&pack_id) {
                                Some(pack) => Arc::clone(pack),
                                None => match packs {
                                    Some(resolver) => resolver.resolve_with_hint(
                                        pack_id,
                                        machine.meta.pack_hint(pack_id),
                                    )?,
                                    None => return Err(FormatError::MissingPack { pack_id }),
                                },
                            };
                            pack.read_pack_ranges_raw(&req.ranges)?
                        }
                    };
                    responses.push((req.target, bufs));
                }
                machine.feed_ranges(responses)?;
            }
            ScanStep::Batch { batch, .. } => batches.push(batch),
            ScanStep::Done => return Ok(batches),
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::single_range_in_vec_init,
    reason = "the range helpers take slices of ranges; single-range calls are the point"
)]
mod tests {
    use super::*;
    use crate::hooks::{AtomicCancelFlag, FixedMemoryBudget};
    use crate::io::{SliceReader, format_pack_uuid};
    use crate::payload::pack::tests::pass13a_style_pack_bytes;
    use crate::sans_io::{PackOpenMachine, PackOpenStep};

    /// Drives a [`PackOpenMachine`] over `bytes` and returns the opened TOC.
    fn open_pack_toc(bytes: &[u8], is_remote: bool) -> OpenedPackToc {
        open_pack_toc_hinted(bytes, is_remote, None)
    }

    /// Like [`open_pack_toc`], with an explicit tail-read hint.
    fn open_pack_toc_hinted(
        bytes: &[u8],
        is_remote: bool,
        tail_hint: Option<u32>,
    ) -> OpenedPackToc {
        let reader = SliceReader::new(bytes.to_vec());
        let mut machine =
            PackOpenMachine::new(bytes.len() as u64, is_remote, tail_hint).expect("machine");
        loop {
            match machine.poll().expect("poll") {
                PackOpenStep::NeedRange(range) => {
                    let buf = reader.read_range(range).expect("read");
                    machine.feed(buf).expect("feed");
                }
                PackOpenStep::Done(opened) => return opened,
            }
        }
    }

    fn bytes_of(data: &[u8], r: Range<u64>) -> Bytes {
        Bytes::copy_from_slice(&data[r.start as usize..r.end as usize])
    }

    #[test]
    fn staged_pack_resolver_missing_and_unknown_packs_resolve_to_missing_pack() {
        let resolver = StagedPackResolver::new();
        let id = [7u8; 16];
        assert!(!resolver.is_known(id));
        assert!(!resolver.is_missing(id));
        assert!(resolver.get_open(id).is_none());
        assert!(matches!(
            resolver.resolve(id),
            Err(FormatError::MissingPack { pack_id }) if pack_id == id
        ));
        assert!(resolver.cached_toc(id).is_none());

        resolver.mark_missing(id);
        assert!(resolver.is_missing(id));
        assert!(!resolver.is_known(id));
        assert!(matches!(
            resolver.resolve(id),
            Err(FormatError::MissingPack { pack_id }) if pack_id == id
        ));
        // Clearing staged bytes with no open pack is a no-op.
        resolver.clear_staged();
        assert!(resolver.is_missing(id));
    }

    #[cfg(feature = "write")]
    fn small_cetra_reader() -> CetraReader {
        let bytes = crate::sans_io::tests::small_cetra_bytes();
        CetraReader::open(Arc::new(SliceReader::new(bytes)), None).expect("open cetra")
    }

    #[cfg(feature = "write")]
    #[test]
    fn staged_pack_resolver_insert_open_registers_pack_and_rejects_id_mismatch() {
        let pack_bytes = pass13a_style_pack_bytes();
        let pack_id = [0xA5u8; 16];
        let inner = small_cetra_reader();
        let resolver = StagedPackResolver::new();

        // A mismatched id is rejected before anything is registered.
        let opened = open_pack_toc(&pack_bytes, false);
        assert!(matches!(
            resolver.insert_open([0x11u8; 16], opened.clone(), &inner),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!resolver.is_known([0x11u8; 16]));

        let (staged, pack) = resolver
            .insert_open(pack_id, opened.clone(), &inner)
            .expect("insert");
        assert!(resolver.is_known(pack_id));
        assert_eq!(staged.file_len(), pack_bytes.len() as u64);
        assert!(!staged.is_remote());
        assert!(Arc::ptr_eq(
            &resolver.resolve(pack_id).expect("resolve"),
            &pack
        ));
        // The cetra reader serves the pack from its cache with zero I/O.
        assert!(Arc::ptr_eq(
            &inner.resolve_pack(pack_id).expect("cached pack"),
            &pack
        ));
        assert!(resolver.cached_toc(pack_id).is_some());

        // Registering the same pack again is rejected.
        assert!(matches!(
            resolver.insert_open(pack_id, opened, &inner),
            Err(FormatError::Corrupt { .. })
        ));
        // A later mark_missing never overwrites an opened pack.
        resolver.mark_missing(pack_id);
        assert!(resolver.is_known(pack_id));
        assert!(!resolver.is_missing(pack_id));
    }

    #[cfg(feature = "write")]
    #[test]
    fn staged_pack_resolver_normalizes_empty_retained_tail() {
        let pack_bytes = pass13a_style_pack_bytes();
        let file_len = pack_bytes.len() as u64;
        let inner = small_cetra_reader();
        let resolver = StagedPackResolver::new();
        let mut opened = open_pack_toc(&pack_bytes, false);
        // An empty tail at file_len is valid to validate but must normalize to no tail.
        opened.retained_tail = Some((file_len, Bytes::new()));
        let (staged, pack) = resolver
            .insert_open([0xA5u8; 16], opened, &inner)
            .expect("insert");
        assert_eq!(staged.retained_tail_start(), None);
        assert_eq!(pack.retained_tail_start(), None);

        // An empty tail that is out of bounds is still rejected.
        let resolver = StagedPackResolver::new();
        let mut bad = open_pack_toc(&pack_bytes, false);
        bad.retained_tail = Some((file_len + 1, Bytes::new()));
        assert!(matches!(
            resolver.insert_open([0xA5u8; 16], bad, &inner),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn staged_pack_resolver_clear_staged_keeps_retained_tail() {
        let pack_bytes = pass13a_style_pack_bytes();
        let file_len = pack_bytes.len() as u64;
        let inner = small_cetra_reader();
        let resolver = StagedPackResolver::new();
        // A small hint keeps the pack's head outside the retained tail.
        let opened = open_pack_toc_hinted(&pack_bytes, true, Some(4096));
        let tail_start = opened.retained_tail.as_ref().expect("remote tail").0;
        let (staged, pack) = resolver
            .insert_open([0xA5u8; 16], opened, &inner)
            .expect("insert");
        assert_eq!(staged.retained_tail_start(), Some(tail_start));
        assert_eq!(pack.retained_tail_start(), Some(tail_start));

        assert!(
            tail_start > 16,
            "the head must lie outside the retained tail"
        );
        // The pack's own view carries the same retained tail and file length.
        let view = pack.opened_pack_toc();
        assert_eq!(view.file_len, file_len);
        assert_eq!(
            view.retained_tail.as_ref().map(|(s, _)| *s),
            Some(tail_start)
        );

        assert!(
            tail_start > 16,
            "the head must lie outside the retained tail"
        );
        staged
            .insert_ranges(&[0..16], vec![bytes_of(&pack_bytes, 0..16)])
            .expect("stage head");
        assert_eq!(
            staged.read_range(0..16).expect("staged head"),
            bytes_of(&pack_bytes, 0..16)
        );

        resolver.clear_staged();
        assert!(matches!(
            staged.read_range(0..16),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));
        assert_eq!(
            staged.read_range(tail_start..file_len).expect("tail"),
            bytes_of(&pack_bytes, tail_start..file_len)
        );
        assert_eq!(staged.retained_tail_start(), Some(tail_start));
    }

    #[test]
    fn embedded_pack_tail_without_any_tail_is_none() {
        let staged = StagedRangeReader::new(1000, false, None).expect("staged");
        assert_eq!(embedded_pack_tail(&staged, 100, 50, None), None);
    }

    #[test]
    fn embedded_pack_tail_rebases_a_suffix_slice() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        // The `.cetra` tail covers 120..150, which is the suffix of the embedded span 100..150.
        let staged = StagedRangeReader::new(1000, false, Some((120, bytes_of(&data, 120..150))))
            .expect("staged");
        let (start, tail) = embedded_pack_tail(&staged, 100, 50, None).expect("tail");
        assert_eq!(start, 20);
        assert_eq!(tail, bytes_of(&data, 120..150));
    }

    #[test]
    fn embedded_pack_tail_rejects_a_slice_that_is_not_a_suffix() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        // The staged tail ends at 140, before the embedded span ends at 150.
        let staged = StagedRangeReader::new(1000, false, Some((120, bytes_of(&data, 120..140))))
            .expect("staged");
        assert_eq!(embedded_pack_tail(&staged, 100, 50, None), None);
        // A non-suffix staged slice never replaces an opened tail either.
        let opened = Some((5u64, bytes_of(&data, 5..10)));
        assert_eq!(embedded_pack_tail(&staged, 100, 50, opened.clone()), opened);
    }

    #[test]
    fn embedded_pack_tail_clips_to_the_embedded_span() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        // The staged tail starts before the embedded span and runs past its end.
        let staged = StagedRangeReader::new(1000, false, Some((90, bytes_of(&data, 90..160))))
            .expect("staged");
        let (start, tail) = embedded_pack_tail(&staged, 100, 50, None).expect("tail");
        assert_eq!(start, 0);
        assert_eq!(tail, bytes_of(&data, 100..150));
    }

    #[test]
    fn embedded_pack_tail_prefers_the_strictly_longer_tail() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        // The rebased staged tail is 30 bytes starting at pack offset 20.
        let staged = StagedRangeReader::new(1000, false, Some((120, bytes_of(&data, 120..150))))
            .expect("staged");

        // An opened tail that is longer wins.
        let longer = Some((5u64, bytes_of(&data, 5..45)));
        assert_eq!(embedded_pack_tail(&staged, 100, 50, longer.clone()), longer);
        // A shorter opened tail loses to the rebased staged tail.
        let (start, tail) =
            embedded_pack_tail(&staged, 100, 50, Some((5, bytes_of(&data, 5..15)))).expect("tail");
        assert_eq!(start, 20);
        assert_eq!(tail.len(), 30);
        // A tie keeps the opened tail.
        let tie = Some((7u64, bytes_of(&data, 7..37)));
        assert_eq!(embedded_pack_tail(&staged, 100, 50, tie.clone()), tie);
    }

    #[test]
    fn embedded_pack_tail_returns_none_when_the_span_overflows() {
        let staged = StagedRangeReader::new(1000, false, None).expect("staged");
        assert_eq!(embedded_pack_tail(&staged, u64::MAX, 1, None), None);
    }

    #[test]
    fn scan_step_names_the_io_target_and_ranges() {
        let step = ScanStep::NeedRanges {
            requests: vec![TargetRangeRequest {
                target: IoTarget::Pack([1u8; 16]),
                ranges: vec![0..4],
            }],
            prefetch_packs: Vec::new(),
        };
        let ScanStep::NeedRanges {
            requests,
            prefetch_packs,
        } = step
        else {
            panic!("expected NeedRanges");
        };
        assert_eq!(
            requests,
            vec![TargetRangeRequest {
                target: IoTarget::Pack([1u8; 16]),
                ranges: vec![0..4],
            }]
        );
        assert!(prefetch_packs.is_empty());
        assert_eq!(format!("{:?}", ScanStep::Done), "Done");

        let pack_open = ScanStep::NeedPackOpen {
            packs: vec![PackOpenRequest {
                pack_id: [2u8; 16],
                relative_path: "pack.ctpk".to_owned(),
            }],
        };
        let ScanStep::NeedPackOpen { packs } = pack_open else {
            panic!("expected NeedPackOpen");
        };
        assert_eq!(
            packs,
            vec![PackOpenRequest {
                pack_id: [2u8; 16],
                relative_path: "pack.ctpk".to_owned(),
            }]
        );
        let schema = Arc::new(FormatSchema::try_new(Vec::new()).expect("schema"));
        let batch = DecodedBatch::try_new(schema, Vec::new(), 0, crate::column::Selection::All)
            .expect("batch");
        let ScanStep::Batch { batch, row_ids } = (ScanStep::Batch {
            batch,
            row_ids: None,
        }) else {
            panic!("expected Batch");
        };
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(row_ids, None);
    }

    #[test]
    fn translate_pack_ranges_shifts_embedded_ranges_into_cetra_coordinates() {
        let id = [3u8; 16];
        let (target, ranges) =
            translate_pack_ranges(Some((100, 50)), id, vec![0..10, 40..50]).expect("translate");
        assert_eq!(target, IoTarget::Cetra);
        assert_eq!(ranges, vec![100..110, 140..150]);

        let (target, ranges) =
            translate_pack_ranges(Some((100, 50)), id, vec![0..0]).expect("empty");
        assert_eq!(target, IoTarget::Cetra);
        assert_eq!(ranges, vec![100..100]);
    }

    #[test]
    fn translate_pack_ranges_keeps_external_ranges_for_the_pack() {
        let id = [3u8; 16];
        let (target, ranges) =
            translate_pack_ranges(None, id, vec![5..9, 0..2]).expect("translate");
        assert_eq!(target, IoTarget::Pack(id));
        assert_eq!(ranges, vec![5..9, 0..2]);
    }

    #[test]
    fn translate_pack_ranges_rejects_out_of_bounds_ranges_as_corrupt() {
        let id = [3u8; 16];
        // Built at run time so the reversed range is not a literal the lints reject.
        let reversed = (5u64, 3u64);
        assert!(matches!(
            translate_pack_ranges(Some((100, 50)), id, vec![45..51]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            translate_pack_ranges(Some((100, 50)), id, vec![reversed.0..reversed.1]),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn translate_pack_ranges_reports_offset_overflow_as_bounds_exceeded() {
        let id = [3u8; 16];
        assert!(matches!(
            translate_pack_ranges(Some((u64::MAX - 5, 100)), id, vec![0..10]),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[cfg(feature = "write")]
    /// Reads `meta` from a small `.cetra` file with no packs, then adds the given pack ids.
    fn meta_with_packs(pack_ids: Vec<[u8; 16]>, embedded: Option<(u64, u64)>) -> CetraFileMeta {
        let bytes = crate::sans_io::tests::small_cetra_bytes();
        let (mut meta, _, _) =
            CetraFileMeta::read_from_with_tail(&SliceReader::new(bytes), None).expect("meta");
        meta.schema_meta.pack_ids = pack_ids;
        meta.schema_meta.embedded_pack = embedded;
        meta
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_machine_hands_the_reader_its_staged_pack_resolver() {
        use crate::format::FLAG_HAS_PACK_PATHS;
        // A file with external packs (pack paths flagged) must give the inner reader a pack
        // resolver, so `has_pack_source` holds and external packs stay reachable.
        let mut meta = meta_with_packs(vec![[1u8; 16]], None);
        meta.postscript.flags |= FLAG_HAS_PACK_PATHS;
        let machine = TakeRowsMachine::new(Arc::new(meta), true, None, &[], ScanRequest::default())
            .expect("machine");
        assert!(machine.inner_reader.has_pack_source());
    }

    /// Drives `machine` over `reader` (a file without packs), recording every `.cetra` range it asks
    /// for and the batches it yields.
    #[cfg(feature = "write")]
    fn drive_recording(
        machine: &mut TakeRowsMachine,
        reader: &dyn RangeReader,
    ) -> (Vec<Range<u64>>, Vec<DecodedBatch>) {
        let mut emitted = Vec::new();
        let mut batches = Vec::new();
        loop {
            match machine.poll(None, None).expect("poll") {
                ScanStep::NeedRanges { requests, .. } => {
                    assert_eq!(requests.len(), 1);
                    let req = &requests[0];
                    assert_eq!(req.target, IoTarget::Cetra);
                    let bufs = reader.read_ranges(&req.ranges).expect("read ranges");
                    emitted.extend(req.ranges.iter().cloned());
                    machine
                        .feed_ranges(vec![(IoTarget::Cetra, bufs)])
                        .expect("feed ranges");
                }
                ScanStep::Batch { batch, .. } => batches.push(batch),
                ScanStep::Done => return (emitted, batches),
                _ => panic!("a file without packs reads only .cetra ranges"),
            }
        }
    }

    /// A remote take whose retained tail starts inside a range the take reads: the request for
    /// that range covers only the bytes before the tail, and the batches match the sync reader.
    #[cfg(feature = "write")]
    #[test]
    fn take_machine_requests_only_the_prefix_of_a_span_over_the_retained_tail() {
        let file = write_l0(|_| {});
        let file_len = file.len() as u64;
        let read = |hint: Option<u32>| {
            CetraFileMeta::read_from_with_tail(&SliceReader::new(file.clone()), hint).expect("meta")
        };
        let reader = SliceReader::new(file.clone());

        // Pass one, no retained tail: pick a range the take reads that is not the file's end.
        let (meta, _, _) = read(None);
        let mut plain = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let (emitted, _) = drive_recording(&mut plain, &reader);
        let cut = emitted
            .iter()
            .find(|r| r.end < file_len && r.end - r.start >= 2)
            .map(|r| r.start + (r.end - r.start) / 2)
            .expect("the take reads a range of at least two bytes");

        // Pass two: the retained tail is `file[cut..]`, so the range is cut in the middle.
        let (meta, tail_start, tail) = read(Some((file_len - cut) as u32));
        assert_eq!(tail_start, cut);
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            Some((tail_start, tail)),
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let (requested, batches) = drive_recording(&mut machine, &reader);

        assert!(
            requested.iter().all(|r| r.end <= cut),
            "no request may run into the retained tail: {requested:?} (cut {cut})"
        );
        assert!(
            requested.iter().any(|r| r.end == cut),
            "a request must end at the tail start: {requested:?} (cut {cut})"
        );
        let reference = reference_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            1,
            None,
            None,
        );
        let expected = reference.result.expect("reference take");
        assert_eq!(batches, expected, "batches must match the sync reader");
    }

    /// Two external packs whose chunk bytes each stay under `MAX_BATCH_DECODED_BYTES` but exceed it
    /// together: the machine's pass-one budget check fails before any pack range GET.
    #[cfg(feature = "write")]
    #[test]
    fn take_machine_budgets_the_chunks_of_all_packs_together() {
        use crate::format::MAX_BATCH_DECODED_BYTES;
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use std::collections::BTreeSet;

        // The packs must hold more than 256 MiB (MAX_BATCH_DECODED_BYTES) of raw chunks in total to
        // reach the cap, and chunks are capped at MAX_FRAME_RAW_BYTES (16 MiB), so ~17 chunks are needed.
        // Each chunk starts with its own index,
        // so no two chunks dedup, and the rest is zeros, which compress to almost nothing.
        const CHUNK: usize = 16 * 1024 * 1024;
        let build = |pack_id: [u8; 16], first: u64, count: usize| -> Vec<u8> {
            let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
            let mut chunk = vec![0u8; CHUNK];
            for i in 0..count {
                chunk[..8].copy_from_slice(&(first + i as u64).to_le_bytes());
                builder.intern_chunk(&chunk).expect("intern chunk");
            }
            let mut bytes = Vec::new();
            builder.finish(&mut bytes).expect("finish pack");
            bytes
        };
        let pack_a = [0xA1u8; 16];
        let pack_b = [0xB2u8; 16];
        // 15 chunks (240 MiB) and 2 chunks (32 MiB): each pack is under the cap, together 272 MiB.
        let bytes_a = build(pack_a, 0, 15);
        let bytes_b = build(pack_b, 15, 2);
        const _: () = assert!(15 * CHUNK <= MAX_BATCH_DECODED_BYTES);
        const _: () = assert!(15 * CHUNK + 2 * CHUNK > MAX_BATCH_DECODED_BYTES);

        let (_, reader_a) = s3_pair(&bytes_a);
        let (_, reader_b) = s3_pair(&bytes_b);
        let open_a = Arc::new(ChunkPackReader::open(reader_a).expect("open a"));
        let open_b = Arc::new(ChunkPackReader::open(reader_b).expect("open b"));
        let meta = meta_with_packs(vec![pack_a, pack_b], None);
        let machine = TakeRowsMachine::new(Arc::new(meta), true, None, &[], ScanRequest::default())
            .expect("machine");
        machine
            .staged_packs
            .insert_open(pack_a, open_a.opened_pack_toc(), &machine.inner_reader)
            .expect("register a");
        machine
            .staged_packs
            .insert_open(pack_b, open_b.opened_pack_toc(), &machine.inner_reader)
            .expect("register b");

        // Pack 0 alone is within the budget and yields a request without any GET.
        let mut only_a = BTreeMap::new();
        only_a.insert(0u16, (0..15u32).collect::<BTreeSet<u32>>());
        assert!(
            machine
                .stage_ext_packs(&only_a)
                .expect("pack a alone")
                .is_some()
        );

        let mut both = only_a;
        both.insert(1u16, (0..2u32).collect::<BTreeSet<u32>>());
        let Err(err) = machine.stage_ext_packs(&both) else {
            panic!("cumulative chunk bytes over the cap must fail");
        };
        assert!(
            matches!(
                err,
                FormatError::BoundsExceeded {
                    reason: "requested pack chunk bytes exceed MAX_BATCH_DECODED_BYTES"
                }
            ),
            "{err:?}"
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn eligible_prefetch_packs_requires_a_remote_external_query() {
        let resolver = StagedPackResolver::new();
        let ids = vec![[1u8; 16], [2u8; 16]];
        let external = meta_with_packs(ids, None);

        // Not an eligible query, not remote, no packs, too many packs, and embedded packs.
        assert!(
            eligible_prefetch_packs(&external, true, false, &resolver)
                .expect("ok")
                .is_empty()
        );
        assert!(
            eligible_prefetch_packs(&external, false, true, &resolver)
                .expect("ok")
                .is_empty()
        );
        let none = meta_with_packs(Vec::new(), None);
        assert!(
            eligible_prefetch_packs(&none, true, true, &resolver)
                .expect("ok")
                .is_empty()
        );
        let five = meta_with_packs((0..5u8).map(|i| [i; 16]).collect(), None);
        assert!(
            eligible_prefetch_packs(&five, true, true, &resolver)
                .expect("ok")
                .is_empty()
        );
        let embedded = meta_with_packs(vec![[9u8; 16]], Some((0, 10)));
        assert!(
            eligible_prefetch_packs(&embedded, true, true, &resolver)
                .expect("ok")
                .is_empty()
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn eligible_prefetch_packs_deduplicates_and_skips_missing_packs() {
        let resolver = StagedPackResolver::new();
        let a = [1u8; 16];
        let b = [2u8; 16];
        let meta = meta_with_packs(vec![a, b, a], None);

        let packs = eligible_prefetch_packs(&meta, true, true, &resolver).expect("ok");
        assert_eq!(
            packs,
            vec![
                PackOpenRequest {
                    pack_id: a,
                    relative_path: format!("{}.ctpk", format_pack_uuid(a)),
                },
                PackOpenRequest {
                    pack_id: b,
                    relative_path: format!("{}.ctpk", format_pack_uuid(b)),
                },
            ]
        );

        resolver.mark_missing(a);
        let packs = eligible_prefetch_packs(&meta, true, true, &resolver).expect("ok");
        assert_eq!(
            packs,
            vec![PackOpenRequest {
                pack_id: b,
                relative_path: format!("{}.ctpk", format_pack_uuid(b)),
            }]
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn eligible_prefetch_packs_skips_opened_packs() {
        let pack_bytes = pass13a_style_pack_bytes();
        let inner = small_cetra_reader();
        let resolver = StagedPackResolver::new();
        let a = [0xA5u8; 16];
        let b = [2u8; 16];
        resolver
            .insert_open(a, open_pack_toc(&pack_bytes, false), &inner)
            .expect("insert");
        let meta = meta_with_packs(vec![a, b], None);
        let packs = eligible_prefetch_packs(&meta, true, true, &resolver).expect("ok");
        assert_eq!(
            packs,
            vec![PackOpenRequest {
                pack_id: b,
                relative_path: format!("{}.ctpk", format_pack_uuid(b)),
            }]
        );
    }

    /// Incompressible bytes for `seed`, so the file and the packs exceed the 1 MiB retained tail
    /// and the GET counts measure real reads (a compressible payload would shrink under zstd).
    #[cfg(feature = "write")]
    fn noise_bytes(seed: usize, len: usize) -> Vec<u8> {
        let mut state = (seed as u64).wrapping_mul(0x2545_F491_4F6C_DD1D);
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            // splitmix64
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            out.extend_from_slice(&z.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    /// Fixture shape. `big_blobs` sizes the non-null blobs so the file and its packs exceed the 1 MiB
    /// retained tail (about 2 MiB of incompressible bytes); the small shape keeps every blob at 16
    /// bytes, so the whole file is retained and the take issues no GETs.
    #[cfg(feature = "write")]
    #[derive(Clone, Copy)]
    struct Shape {
        big_blobs: bool,
        /// Adds a nullable `meta` Map<Utf8, Utf8> column (a non-payload column).
        with_map: bool,
        row_group_size: Option<usize>,
        spill_threshold: Option<usize>,
    }

    #[cfg(feature = "write")]
    const DEFAULT_SHAPE: Shape = Shape {
        big_blobs: true,
        with_map: false,
        row_group_size: None,
        spill_threshold: None,
    };

    /// A 40-row file: `id` Int64, `uid` Utf8, `blob` Binary (nullable, mixed sizes incl. NULL and empty).
    #[cfg(feature = "write")]
    fn take_fixture(shape: Shape) -> (Arc<FormatSchema>, DecodedBatch) {
        use crate::bitmap::Bitmap;
        use crate::column::{
            BinaryBuffer, DecodedColumn, DecodedFlat, DecodedFlatColumn, MapUtf8Buffer,
            RawUtf8Buffer, Utf8Buffer,
        };
        use crate::types::{FormatField, PhysicalType};

        let (small_len, big_len) = if shape.big_blobs {
            (12 * 1024, 200 * 1024)
        } else {
            (16, 16)
        };
        let mut fields = vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("uid", PhysicalType::Utf8, false),
            FormatField::new("blob", PhysicalType::Binary, true),
        ];
        if shape.with_map {
            fields.push(FormatField::new("meta", PhysicalType::map_utf8(), true));
        }
        let schema = Arc::new(FormatSchema::try_new(fields).expect("schema"));
        let rows = 40usize;
        let mut ids = Vec::with_capacity(rows);
        let mut uid_offs = vec![0u32];
        let mut uid_bytes = Vec::new();
        let mut blob_offs = vec![0u32];
        let mut blob_bytes = Vec::new();
        let mut blob_nulls = Bitmap::new_ones(rows);
        for r in 0..rows {
            ids.push(r as i64);
            let uid = if r % 2 == 0 { "u_keep" } else { "u_erase" };
            uid_bytes.extend_from_slice(uid.as_bytes());
            uid_offs.push(uid_bytes.len() as u32);
            match r % 4 {
                0 => blob_bytes.extend(noise_bytes(r, small_len)),
                1 => {}
                2 => {
                    let _ = blob_nulls.set(r, false);
                }
                _ => blob_bytes.extend(noise_bytes(r, big_len)),
            }
            blob_offs.push(blob_bytes.len() as u32);
        }
        let mut columns = vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).expect("ids"),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(uid_offs, uid_bytes).expect("uid")),
                    None,
                )
                .expect("uid column"),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_new(blob_offs, blob_bytes).expect("blob"),
                    ),
                    Some(blob_nulls),
                )
                .expect("blob column"),
            ),
        ];
        if shape.with_map {
            // Rows carry `env` and `region`, and every tenth row also a `rare` key.
            let mut offsets = vec![0u32];
            let mut keys: Vec<String> = Vec::new();
            let mut vals: Vec<String> = Vec::new();
            for r in 0..rows {
                keys.push("env".to_owned());
                vals.push(if r % 2 == 0 { "prod" } else { "dev" }.to_owned());
                keys.push("region".to_owned());
                vals.push(format!("r{}", r % 4));
                if r % 10 == 0 {
                    keys.push("rare".to_owned());
                    vals.push(format!("v_{r}"));
                }
                offsets.push(keys.len() as u32);
            }
            let kd = RawUtf8Buffer::try_from_slices(keys.iter().map(String::as_str)).expect("keys");
            let vd = RawUtf8Buffer::try_from_slices(vals.iter().map(String::as_str)).expect("vals");
            columns.push(DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(offsets, kd, vd, None).expect("map"),
                    )),
                    None,
                )
                .expect("map column"),
            ));
        }
        let batch = DecodedBatch::try_new_all(Arc::clone(&schema), columns, rows).expect("batch");
        (schema, batch)
    }

    /// Writes an `L1Compact` `.cetra` with `blob` in the external pack `pack_id`; returns both files.
    #[cfg(feature = "write")]
    fn write_l1_external_with(pack_id: [u8; 16], shape: Shape) -> (Vec<u8>, Vec<u8>) {
        use crate::WriteProfile;
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::writer::{CetraWriter, WriteOptions};
        let (schema, batch) = take_fixture(shape);
        let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.payload_cols = vec!["blob".to_owned()];
        opts.pack_id = Some(pack_id);
        if let Some(rg) = shape.row_group_size {
            opts.row_group_size = rg;
        }
        let mut file = Vec::new();
        {
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file),
                schema,
                opts,
                Some(&mut pack_builder),
            )
            .expect("writer");
            writer.write_batch(&batch).expect("write");
            writer.finish().expect("finish");
        }
        let mut pack = Vec::new();
        pack_builder.finish(&mut pack).expect("pack");
        (file, pack)
    }

    #[cfg(feature = "write")]
    fn write_l1_external(pack_id: [u8; 16]) -> (Vec<u8>, Vec<u8>) {
        write_l1_external_with(pack_id, DEFAULT_SHAPE)
    }

    /// Writes an `L1Compact` `.cetra` with `blob` in an embedded `.ctpk` region.
    #[cfg(feature = "write")]
    fn write_l1_embedded_with(pack_id: [u8; 16], shape: Shape) -> Vec<u8> {
        use crate::WriteProfile;
        use crate::payload::pack::PackWriteOptions;
        use crate::writer::{CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions};
        let (schema, batch) = take_fixture(shape);
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.payload_cols = vec!["blob".to_owned()];
        opts.pack_id = Some(pack_id);
        if let Some(rg) = shape.row_group_size {
            opts.row_group_size = rg;
        }
        opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
            pack_options: PackWriteOptions::default(),
            spill_threshold_bytes: shape.spill_threshold.unwrap_or(32 * 1024 * 1024),
        });
        let mut file = Vec::new();
        {
            let mut writer = CetraWriter::new(std::io::Cursor::new(&mut file), schema, opts, None)
                .expect("writer");
            writer.write_batch(&batch).expect("write");
            writer.finish().expect("finish");
        }
        file
    }

    #[cfg(feature = "write")]
    fn write_l1_embedded(pack_id: [u8; 16]) -> Vec<u8> {
        write_l1_embedded_with(pack_id, DEFAULT_SHAPE)
    }

    /// Writes an `L0Fast` `.cetra` with `blob` in local `L0P2` frames.
    #[cfg(feature = "write")]
    fn write_l0_with(shape: Shape, opts_fn: fn(&mut crate::writer::WriteOptions)) -> Vec<u8> {
        use crate::WriteProfile;
        use crate::writer::{CetraWriter, WriteOptions};
        let (schema, batch) = take_fixture(shape);
        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.payload_cols = vec!["blob".to_owned()];
        if let Some(rg) = shape.row_group_size {
            opts.row_group_size = rg;
        }
        opts_fn(&mut opts);
        let mut file = Vec::new();
        {
            let mut writer = CetraWriter::new(std::io::Cursor::new(&mut file), schema, opts, None)
                .expect("writer");
            writer.write_batch(&batch).expect("write");
            writer.finish().expect("finish");
        }
        file
    }

    #[cfg(feature = "write")]
    fn write_l0(opts_fn: fn(&mut crate::writer::WriteOptions)) -> Vec<u8> {
        write_l0_with(DEFAULT_SHAPE, opts_fn)
    }

    /// Writes an `L0Fast` `.cetra` of `rows` rows, each with a 1 KiB nullable `blob`, so that the
    /// L0 payload directory grows past 64 KiB (its tables are per frame and per chunk).
    #[cfg(feature = "write")]
    fn write_l0_wide(rows: usize) -> Vec<u8> {
        use crate::WriteProfile;
        use crate::column::{BinaryBuffer, DecodedColumn, DecodedFlat, DecodedFlatColumn};
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("blob", PhysicalType::Binary, true),
            ])
            .expect("schema"),
        );
        let ids: Vec<i64> = (0..rows as i64).collect();
        let mut blob_offs = vec![0u32];
        let mut blob_bytes = Vec::new();
        for r in 0..rows {
            blob_bytes.extend(noise_bytes(r, 1024));
            blob_offs.push(blob_bytes.len() as u32);
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).expect("ids"),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            BinaryBuffer::try_new(blob_offs, blob_bytes).expect("blob"),
                        ),
                        Some(Bitmap::new_ones(rows)),
                    )
                    .expect("blob column"),
                ),
            ],
            rows,
        )
        .expect("batch");
        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.payload_cols = vec!["blob".to_owned()];
        let mut file = Vec::new();
        {
            let mut writer = CetraWriter::new(std::io::Cursor::new(&mut file), schema, opts, None)
                .expect("writer");
            writer.write_batch(&batch).expect("write");
            writer.finish().expect("finish");
        }
        file
    }

    /// Opens a remote-hinted [`SimulatedS3Reader`] over `bytes` and the pack over `pack_bytes`.
    #[cfg(feature = "write")]
    fn s3_pair(bytes: &[u8]) -> (Arc<crate::io::SimulatedS3Reader>, Arc<dyn RangeReader>) {
        let s3 = Arc::new(
            crate::io::SimulatedS3Reader::from_bytes(
                bytes.to_vec(),
                crate::io::SimulatedS3Config {
                    mode: crate::io::SimulatedS3Mode::Direct {
                        coalesce_gap_bytes: 0,
                    },
                    ..crate::io::SimulatedS3Config::default()
                },
            )
            .with_remote_hint(true),
        );
        let dyn_reader: Arc<dyn RangeReader> = Arc::clone(&s3) as Arc<dyn RangeReader>;
        (s3, dyn_reader)
    }

    /// One side of a parity pair: the take's outcome and the GETs it issued (data and pack reads).
    #[cfg(feature = "write")]
    struct Side {
        result: Result<Vec<DecodedBatch>, FormatError>,
        gets: u64,
        budget_after: Option<usize>,
    }

    /// Opens a counted pack reader over `bytes` and registers it as `pack_id` in a fresh resolver.
    #[cfg(feature = "write")]
    fn open_pack_side(
        pack_id: [u8; 16],
        bytes: &[u8],
    ) -> (
        Arc<crate::io::SimulatedS3Reader>,
        Arc<crate::reader::InMemoryPackResolver>,
    ) {
        use crate::reader::InMemoryPackResolver;
        let (s3, reader) = s3_pair(bytes);
        let pack = Arc::new(ChunkPackReader::open(reader).expect("open pack"));
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(pack_id, pack);
        (s3, Arc::new(resolver))
    }

    /// Runs one take through `CetraReader::take_rows_with_limits_and_map_proj` (the reference).
    #[cfg(feature = "write")]
    fn reference_side(
        file: &[u8],
        pack: Option<([u8; 16], &[u8])>,
        rows: &[u64],
        req: &ScanRequest,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget_limit: Option<usize>,
    ) -> Side {
        use crate::io::SimulatedS3Reader;
        use crate::reader::CetraReader;
        let (ref_s3, ref_dyn) = s3_pair(file);
        let ref_pack = pack.map(|(id, bytes)| (id, open_pack_side(id, bytes)));
        let ref_packs: Option<Arc<dyn PackResolver>> = ref_pack
            .as_ref()
            .map(|(_, (_, resolver))| Arc::clone(resolver) as Arc<dyn PackResolver>);
        let reader = CetraReader::open(ref_dyn, ref_packs).expect("open reader");
        let ref_pack_s3: Option<Arc<SimulatedS3Reader>> =
            ref_pack.as_ref().map(|(_, (s3, _))| Arc::clone(s3));
        ref_s3.reset_counters();
        if let Some(s3) = &ref_pack_s3 {
            s3.reset_counters();
        }
        let schema = &reader.shared_meta().schema_meta.schema;
        let map_proj: HashMap<usize, MapReadMode> = req
            .map_projections
            .iter()
            .map(|(name, mode)| {
                let cidx = schema.index_of(name).expect("map_projections column");
                (cidx, mode.clone())
            })
            .collect();
        let mut budget = budget_limit.map(FixedMemoryBudget::new);
        let result = reader.take_rows_with_limits_and_map_proj(
            rows,
            req.projection.as_deref(),
            &Arc::new(map_proj),
            &req.field_paths,
            read_threads,
            cancel,
            budget.as_mut().map(|b| b as &mut dyn MemoryBudget),
        );
        Side {
            result,
            gets: ref_s3.counters().gets + ref_pack_s3.as_ref().map_or(0, |s3| s3.counters().gets),
            budget_after: budget.as_ref().map(MemoryBudget::size),
        }
    }

    /// Runs one take through `TakeRowsMachine` + `drive_take_sync` over fresh counted readers.
    /// `retain_tail` hands the machine the `.cetra` tail the way `CetraReader` retains it on remote.
    #[cfg(feature = "write")]
    fn machine_side(
        file: &[u8],
        pack: Option<([u8; 16], &[u8])>,
        rows: &[u64],
        req: &ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget_limit: Option<usize>,
        retain_tail: bool,
    ) -> Side {
        use crate::io::SimulatedS3Reader;
        let (m_s3, m_dyn) = s3_pair(file);
        let (meta, tail_start, tail) =
            CetraFileMeta::read_from_with_tail(m_dyn.as_ref(), None).expect("meta");
        let retained = (retain_tail
            && m_s3.is_remote()
            && tail_start < meta.hot_tail_start
            && tail.len() <= crate::io::MAX_RETAINED_TAIL_BYTES)
            .then_some((tail_start, tail));
        let m_pack = pack.map(|(id, bytes)| (id, open_pack_side(id, bytes)));
        let m_packs: Option<Arc<dyn PackResolver>> = m_pack
            .as_ref()
            .map(|(_, (_, resolver))| Arc::clone(resolver) as Arc<dyn PackResolver>);
        let m_pack_s3: Option<Arc<SimulatedS3Reader>> =
            m_pack.as_ref().map(|(_, (s3, _))| Arc::clone(s3));
        m_s3.reset_counters();
        if let Some(s3) = &m_pack_s3 {
            s3.reset_counters();
        }
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            m_s3.is_remote(),
            retained,
            rows,
            req.clone(),
        )
        .expect("machine");
        let mut budget = budget_limit.map(FixedMemoryBudget::new);
        let result = drive_take_sync(
            &mut machine,
            m_s3.as_ref(),
            m_packs.as_deref(),
            cancel,
            budget.as_mut().map(|b| b as &mut dyn MemoryBudget),
        );
        Side {
            result,
            gets: m_s3.counters().gets + m_pack_s3.as_ref().map_or(0, |s3| s3.counters().gets),
            budget_after: budget.as_ref().map(MemoryBudget::size),
        }
    }

    /// Asserts that the machine and the reference have the same outcome: bit-identical batches,
    /// or the same error, and that the machine issues no more GETs than the reference.
    #[cfg(feature = "write")]
    fn assert_same_outcome(machine: &Side, reference: &Side) {
        match (&machine.result, &reference.result) {
            (Ok(m), Ok(r)) => assert_eq!(m, r, "machine batches must equal the reader's"),
            (Err(m), Err(r)) => assert_eq!(
                format!("{m:?}"),
                format!("{r:?}"),
                "machine error must equal the reader's"
            ),
            (m, r) => panic!("outcomes differ: machine {m:?} vs reader {r:?}"),
        }
        assert!(
            machine.gets <= reference.gets,
            "machine GETs ({}) must not exceed the reader's ({})",
            machine.gets,
            reference.gets
        );
    }

    /// Runs `rows` through both sides with `req` and `read_threads`, asserts the same outcome, and
    /// returns the pair `(machine, reference)` for further checks. `pack` is the `(pack_id, bytes)`
    /// of an external pack.
    #[cfg(feature = "write")]
    fn run_parity(
        file: &[u8],
        pack: Option<([u8; 16], &[u8])>,
        rows: &[u64],
        req: ScanRequest,
        read_threads: usize,
    ) -> (Side, Side) {
        let mut reference = reference_side(file, pack, rows, &req, read_threads, None, None);
        let mut machine_req = req;
        machine_req.read_threads = read_threads;
        let machine = machine_side(file, pack, rows, &machine_req, None, None, true);
        assert_same_outcome(&machine, &reference);
        let _ = &mut reference;
        (machine, reference)
    }

    /// Runs `rows` through both sides with the default request and one read thread, asserts the same
    /// outcome, and that the reference issued GETs (the fixture reads payload).
    #[cfg(feature = "write")]
    fn assert_take_machine_parity(file: &[u8], pack: Option<([u8; 16], &[u8])>, rows: &[u64]) {
        let (machine, reference) = run_parity(file, pack, rows, ScanRequest::default(), 1);
        assert!(
            reference.result.as_ref().is_ok_and(|b| !b.is_empty()),
            "the fixture take must return rows"
        );
        assert!(reference.gets > 0, "the reference must issue GETs");
        assert!(machine.gets > 0, "the machine must issue GETs");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_matches_cetra_reader_for_l1_external_pack() {
        let pack_id = [0xB1u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        assert_take_machine_parity(
            &file,
            Some((pack_id, &pack)),
            &[39, 3, 17, 3, 0, 8, 25, 31, 12],
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_matches_cetra_reader_for_l0_payload() {
        let file = write_l0(|_| {});
        assert_take_machine_parity(&file, None, &[39, 3, 17, 3, 0, 8, 25, 31, 12]);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_matches_cetra_reader_for_embedded_pack() {
        let file = write_l1_embedded([0xE7u8; 16]);
        assert_take_machine_parity(&file, None, &[39, 3, 17, 3, 0, 8, 25, 31, 12]);
    }

    /// The machine is `Send` on native targets, and its manual `Debug` names its state and sizes only,
    /// never the payload bytes.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_is_send_and_debug_is_privacy_safe() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            fn assert_send<T: Send>() {}
            assert_send::<TakeRowsMachine>();
        }
        let file = write_l0(|_| {});
        let (s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let machine = TakeRowsMachine::new(
            Arc::new(meta),
            s3.is_remote(),
            None,
            &[0, 1, 2],
            ScanRequest::default(),
        )
        .expect("machine");
        let debug = format!("{machine:?}");
        assert!(debug.starts_with("TakeRowsMachine"), "{debug}");
        assert!(!debug.contains("u_keep"), "{debug}");
    }

    /// Every row of the fixture, in the mixed order the smoke tests use.
    #[cfg(feature = "write")]
    const MIXED_ROWS: [u64; 9] = [39, 3, 17, 3, 0, 8, 25, 31, 12];

    /// A cancel flag that is cancelled by the test, shared with the reader side as a trait object.
    #[cfg(feature = "write")]
    fn cancelled_flag() -> Arc<dyn CancelFlag> {
        let flag = Arc::new(AtomicCancelFlag::new());
        flag.cancel();
        flag
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_matches_cetra_reader_with_four_read_threads() {
        let pack_id = [0xB1u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        let (m, r) = run_parity(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            ScanRequest::default(),
            4,
        );
        assert!(r.result.as_ref().is_ok_and(|b| !b.is_empty()));
        assert!(m.gets > 0 && r.gets > 0, "the take must read the pack");
        let (m, r) = run_parity(&file, None, &MIXED_ROWS, ScanRequest::default(), 4);
        assert!(m.result.is_err() && r.result.is_err());
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_zero_columns_issues_no_data_gets() {
        let pack_id = [0xB2u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        let req = ScanRequest {
            projection: Some(Vec::new()),
            ..ScanRequest::default()
        };
        let (m, r) = run_parity(&file, Some((pack_id, &pack)), &MIXED_ROWS, req.clone(), 1);
        assert_eq!((m.gets, r.gets), (0, 0), "a 0-column take reads no data");
        let rows: usize = m.result.expect("ok").iter().map(|b| b.num_rows()).sum();
        // The take drops duplicate row ids, so the 9 requested rows hold 8 distinct rows.
        let distinct: BTreeSet<u64> = MIXED_ROWS.iter().copied().collect();
        assert_eq!(rows, distinct.len());
        let file_l0 = write_l0(|_| {});
        let (m, r) = run_parity(&file_l0, None, &MIXED_ROWS, req, 1);
        assert_eq!((m.gets, r.gets), (0, 0));
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_empty_row_ids_issue_no_gets() {
        let file = write_l0(|_| {});
        let (m, r) = run_parity(&file, None, &[], ScanRequest::default(), 1);
        assert_eq!((m.gets, r.gets), (0, 0));
        assert!(m.result.is_ok_and(|b| b.is_empty()));
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_out_of_bounds_row_ids_are_dropped_like_the_reader() {
        // The reader drops row ids past the file's row count and reads nothing when none is left.
        let file = write_l0(|_| {});
        let (m, r) = run_parity(&file, None, &[5, 40], ScanRequest::default(), 1);
        let rows: usize = m
            .result
            .as_ref()
            .expect("ok")
            .iter()
            .map(|b| b.num_rows())
            .sum();
        assert_eq!(rows, 1, "only row 5 is in the file");
        assert!(r.gets > 0);
        let (m, r) = run_parity(&file, None, &[40, 1000], ScanRequest::default(), 1);
        assert!(m.result.is_ok_and(|b| b.is_empty()) && r.result.is_ok_and(|b| b.is_empty()));
        assert_eq!((m.gets, r.gets), (0, 0), "no in-range row, no read");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_duplicate_and_unsorted_row_ids_match_the_reader() {
        let file = write_l0(|_| {});
        let (m, r) = run_parity(
            &file,
            None,
            &[39, 3, 3, 17, 0, 39],
            ScanRequest::default(),
            1,
        );
        assert!(m.result.is_ok() && r.result.is_ok());
        assert!(r.gets > 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_duplicate_projection_indices_match_the_reader() {
        let pack_id = [0xB3u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        let req = ScanRequest {
            projection: Some(vec![2, 2, 1]),
            ..ScanRequest::default()
        };
        let (m, r) = run_parity(&file, Some((pack_id, &pack)), &MIXED_ROWS, req, 1);
        assert!(m.result.is_ok() && r.result.is_ok());
        assert!(r.gets > 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_all_null_payload_rows_read_no_payload() {
        // Rows 2 mod 4 have a NULL blob, so their L0P2 frames are never read.
        let file = write_l0(|_| {});
        let null_rows: Vec<u64> = (0..40).filter(|r| r % 4 == 2).collect();
        let (m, r) = run_parity(&file, None, &null_rows, ScanRequest::default(), 1);
        assert!(m.result.is_ok() && r.result.is_ok());
        let ids_only = ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        };
        let with_blob = machine_side(
            &file,
            None,
            &null_rows,
            &ScanRequest::default(),
            None,
            None,
            true,
        );
        let without_blob = machine_side(&file, None, &null_rows, &ids_only, None, None, true);
        assert_eq!(
            with_blob.gets, without_blob.gets,
            "a take of NULL blobs must read no L0P2 frames"
        );
    }

    /// The budget is checked after each row group, as `take_rows_inner` does. A budget that the
    /// first row group's batches exceed makes both sides fail with `MemoryExceeded` before the
    /// later row groups are read, so the machine issues no more GETs than the reader.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_budget_is_checked_after_each_row_group() {
        let shape = Shape {
            row_group_size: Some(8),
            ..DEFAULT_SHAPE
        };
        let file = write_l0_with(shape, |_| {});
        let m = machine_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            None,
            Some(1),
            true,
        );
        let r = reference_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            1,
            None,
            Some(1),
        );
        assert_same_outcome(&m, &r);
        assert!(
            matches!(m.result, Err(FormatError::MemoryExceeded)),
            "{:?}",
            m.result
        );
        assert_eq!(
            m.budget_after,
            Some(0),
            "the budget returns to its start size"
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_multi_row_group_takes_match_the_reader() {
        let shape = Shape {
            row_group_size: Some(8),
            ..DEFAULT_SHAPE
        };
        let file_l0 = write_l0_with(shape, |_| {});
        let (m, r) = run_parity(&file_l0, None, &MIXED_ROWS, ScanRequest::default(), 1);
        assert!(m.result.is_ok() && r.gets > 0);

        let pack_id = [0xB4u8; 16];
        let (file, pack) = write_l1_external_with(pack_id, shape);
        let (m, r) = run_parity(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            ScanRequest::default(),
            1,
        );
        assert!(m.result.is_ok() && r.gets > 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_two_step_l0_directory_matches_the_reader() {
        let file = write_l0_wide(6000);
        // The directory header points past 64 KiB; using `rg.l0_dir_len`, both the reader and the
        // machine fetch the entire directory in one exact GET and read the same bytes.
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(&SliceReader::new(file.clone()), None)
                .expect("meta");
        let rg = &meta.rg_dir[0];
        let start = rg.l0_payload_offset as usize;
        let len = rg.l0_payload_len as usize;
        let info =
            L0PayloadDir::parse_header(&file[start..start + (64 * 1024).min(len)], len as u64)
                .expect("header");
        assert!(
            info.frame_blooms_off > 64 * 1024,
            "the directory must exceed 64 KiB"
        );
        let (m, r) = run_parity(
            &file,
            None,
            &[5999, 0, 4096, 65, 3000],
            ScanRequest::default(),
            1,
        );
        assert!(m.result.is_ok() && r.gets > 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_embedded_pack_inside_retained_tail_costs_no_gets() {
        // A small file is retained whole, so the embedded pack is covered by the tail.
        let file = write_l1_embedded_with(
            [0xE8u8; 16],
            Shape {
                big_blobs: false,
                ..DEFAULT_SHAPE
            },
        );
        let (m, r) = run_parity(&file, None, &MIXED_ROWS, ScanRequest::default(), 1);
        assert!(m.result.is_ok());
        assert_eq!((m.gets, r.gets), (0, 0), "covered by the retained tail");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_map_projections_match_the_reader() {
        use crate::reader::MapReadMode;
        let shape = Shape {
            with_map: true,
            ..DEFAULT_SHAPE
        };
        let file = write_l0_with(shape, |_| {});
        for mode in [
            MapReadMode::KeysOnly,
            MapReadMode::Keys(vec!["region".to_owned()]),
            MapReadMode::Full,
        ] {
            let mut req = ScanRequest {
                projection: Some(vec![0, 3]),
                ..ScanRequest::default()
            };
            req.map_projections.insert("meta".to_owned(), mode);
            let (m, r) = run_parity(&file, None, &MIXED_ROWS, req, 1);
            assert!(m.result.is_ok_and(|b| !b.is_empty()));
            assert!(r.gets > 0, "the Map column is read from the file");
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_retained_tail_never_adds_gets_to_an_embedded_pack() {
        let file = write_l1_embedded([0xE9u8; 16]);
        let with_tail = machine_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            None,
            None,
            true,
        );
        let without_tail = machine_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            None,
            None,
            false,
        );
        assert!(with_tail.result.is_ok() && without_tail.result.is_ok());
        assert_eq!(
            with_tail.result.as_ref().ok(),
            without_tail.result.as_ref().ok()
        );
        assert!(
            with_tail.gets <= without_tail.gets,
            "the retained tail ({}) must not add GETs over no tail ({})",
            with_tail.gets,
            without_tail.gets
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_spilled_embedded_pack_matches_the_reader() {
        let shape = Shape {
            spill_threshold: Some(1024),
            ..DEFAULT_SHAPE
        };
        let file = write_l1_embedded_with([0xEAu8; 16], shape);
        let (m, r) = run_parity(&file, None, &MIXED_ROWS, ScanRequest::default(), 1);
        assert!(m.result.is_ok() && r.gets > 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_embedded_pack_id_mismatch_is_corrupt() {
        let file = write_l1_embedded([0xE7u8; 16]);
        let (s3, dyn_reader) = s3_pair(&file);
        let (mut meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        // The embedded pack's own postscript says E7; the metadata now claims another id.
        for id in meta.schema_meta.pack_ids.iter_mut() {
            *id = [0x11u8; 16];
        }
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let err = drive_take_sync(&mut machine, s3.as_ref(), None, None, None)
            .expect_err("mismatched pack id");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
    }

    /// A reader that fails the `fail_at`-th `read_ranges` call, either with an I/O error or by
    /// returning one buffer too short (a bad feed, caught by `feed_ranges`).
    struct FaultyReader {
        inner: SliceReader,
        fail_at: usize,
        short_feed: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl RangeReader for FaultyReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.inner.read_range(range)
        }

        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            let call = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if call != self.fail_at {
                return ranges
                    .iter()
                    .map(|r| self.inner.read_range(r.clone()))
                    .collect();
            }
            if !self.short_feed {
                return Err(FormatError::Io(std::io::Error::other(
                    "injected read failure",
                )));
            }
            let mut bufs = ranges
                .iter()
                .map(|r| self.inner.read_range(r.clone()))
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(last) = bufs.last_mut() {
                *last = last.slice(..last.len().saturating_sub(1));
            }
            Ok(bufs)
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn drive_take_sync_failure_leaves_the_budget_at_its_entry_size() {
        const RES_BEFORE: usize = 4096;
        let file = write_l1_embedded([0xD3u8; 16]);
        // Fail each read in turn, with an I/O error and with a bad feed, until a run gets past
        // every read. The budget must end at its entry size after the error and stay there after
        // a later poll on the failed machine.
        let mut failures = 0usize;
        for short_feed in [false, true] {
            for fail_at in 1..=64 {
                let meta =
                    CetraFileMeta::read_from(&SliceReader::new(file.clone()), None).expect("meta");
                let mut machine = TakeRowsMachine::new(
                    Arc::new(meta),
                    false,
                    None,
                    &MIXED_ROWS,
                    ScanRequest::default(),
                )
                .expect("machine");
                let reader = FaultyReader {
                    inner: SliceReader::new(file.clone()),
                    fail_at,
                    short_feed,
                    calls: std::sync::atomic::AtomicUsize::new(0),
                };
                let mut budget = FixedMemoryBudget::new(usize::MAX);
                budget.try_grow(RES_BEFORE).expect("seed");
                let outcome = drive_take_sync(
                    &mut machine,
                    &reader,
                    None,
                    None,
                    Some(&mut budget as &mut dyn MemoryBudget),
                );
                if outcome.is_ok() {
                    break;
                }
                failures += 1;
                assert_eq!(
                    budget.size(),
                    RES_BEFORE,
                    "budget after a failed drive (fail_at {fail_at}, short_feed {short_feed})"
                );
                assert!(
                    machine
                        .poll(None, Some(&mut budget as &mut dyn MemoryBudget))
                        .is_err(),
                    "a failed machine stays failed"
                );
                assert_eq!(
                    budget.size(),
                    RES_BEFORE,
                    "budget after a poll on the failed machine (fail_at {fail_at})"
                );
            }
        }
        assert!(failures > 0, "some read must fail");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_missing_pack_fails_like_the_reader() {
        let pack_id = [0xB5u8; 16];
        let (file, _pack) = write_l1_external(pack_id);
        let (m, r) = (
            machine_side(
                &file,
                None,
                &MIXED_ROWS,
                &ScanRequest::default(),
                None,
                None,
                true,
            ),
            reference_side(
                &file,
                None,
                &MIXED_ROWS,
                &ScanRequest::default(),
                1,
                None,
                None,
            ),
        );
        assert_same_outcome(&m, &r);
        assert!(
            format!("{:?}", m.result).contains("MissingPack"),
            "{:?}",
            m.result
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_cancelled_at_start_reads_nothing() {
        let pack_id = [0xB6u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        let cancel = cancelled_flag();
        let m = machine_side(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            &ScanRequest::default(),
            Some(&cancel),
            None,
            true,
        );
        let r = reference_side(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            &ScanRequest::default(),
            1,
            Some(&cancel),
            None,
        );
        assert_same_outcome(&m, &r);
        assert!(matches!(m.result, Err(FormatError::Cancelled)));
        assert_eq!(m.gets, 0);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_cancelled_between_waves_stops_before_the_next_wave() {
        let shape = Shape {
            row_group_size: Some(8),
            ..DEFAULT_SHAPE
        };
        let file = write_l0_with(shape, |_| {});
        let (s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let flag = Arc::new(AtomicCancelFlag::new());
        let cancel: Arc<dyn CancelFlag> = Arc::clone(&flag) as Arc<dyn CancelFlag>;
        let mut fed = 0usize;
        let err = loop {
            match machine.poll(Some(&cancel), None) {
                Ok(ScanStep::NeedRanges { requests, .. }) => {
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs: Vec<Bytes> = req
                                .ranges
                                .iter()
                                .map(|r| dyn_reader.read_range(r.clone()).expect("read"))
                                .collect();
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed");
                    fed += 1;
                    if fed == 1 {
                        flag.cancel();
                    }
                }
                Ok(ScanStep::Batch { .. }) => {}
                Ok(other) => panic!("the take finished before the cancel: {other:?}"),
                Err(err) => break err,
            }
        };
        assert!(matches!(err, FormatError::Cancelled), "{err:?}");
        assert_eq!(fed, 1, "no wave is read after the cancel");
        let full = machine_side(
            &file,
            None,
            &MIXED_ROWS,
            &ScanRequest::default(),
            None,
            None,
            true,
        );
        assert!(full.result.is_ok());
        assert!(
            s3.counters().gets < full.gets,
            "the cancelled take ({}) must read less than the whole take ({})",
            s3.counters().gets,
            full.gets
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_budget_exhaustion_rolls_back_the_reservation() {
        let pack_id = [0xB7u8; 16];
        let (file, pack) = write_l1_external(pack_id);
        let m = machine_side(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            &ScanRequest::default(),
            None,
            Some(16),
            true,
        );
        let r = reference_side(
            &file,
            Some((pack_id, &pack)),
            &MIXED_ROWS,
            &ScanRequest::default(),
            1,
            None,
            Some(16),
        );
        assert_same_outcome(&m, &r);
        assert!(
            matches!(m.result, Err(FormatError::MemoryExceeded)),
            "{:?}",
            m.result
        );
        assert_eq!(
            m.budget_after,
            Some(0),
            "the budget returns to its start size"
        );
        assert_eq!(r.budget_after, Some(0));
    }

    /// Drives `machine` to its end with the sync driver's rules, returning the batches.
    #[cfg(feature = "write")]
    fn drive_by_hand(machine: &mut TakeRowsMachine, reader: &dyn RangeReader) -> Vec<DecodedBatch> {
        let mut batches = Vec::new();
        loop {
            match machine.poll(None, None).expect("poll") {
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs: Vec<Bytes> = req
                                .ranges
                                .iter()
                                .map(|r| reader.read_range(r.clone()).expect("read"))
                                .collect();
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed");
                }
                ScanStep::Batch { batch, .. } => batches.push(batch),
                ScanStep::Done => return batches,
                ScanStep::NeedPackOpen { .. } => panic!("the L0 take opens no pack"),
            }
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_polls_are_idempotent_while_awaiting_and_after_done() {
        let file = write_l0(|_| {});
        let (s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let first = machine.poll(None, None).expect("poll");
        let again = machine.poll(None, None).expect("re-poll");
        assert_eq!(
            format!("{first:?}"),
            format!("{again:?}"),
            "a pending request is re-reported"
        );
        let ScanStep::NeedRanges { requests, .. } = first else {
            panic!("the first step must request ranges");
        };
        let responses = requests
            .into_iter()
            .map(|req| {
                let bufs: Vec<Bytes> = req
                    .ranges
                    .iter()
                    .map(|r| dyn_reader.read_range(r.clone()).expect("read"))
                    .collect();
                (req.target, bufs)
            })
            .collect();
        machine.feed_ranges(responses).expect("feed");
        let batches = drive_by_hand(&mut machine, dyn_reader.as_ref());
        assert!(!batches.is_empty());
        assert!(matches!(machine.poll(None, None), Ok(ScanStep::Done)));
        assert!(matches!(machine.poll(None, None), Ok(ScanStep::Done)));
        assert!(s3.counters().gets > 0);
    }

    /// A machine polled to its first `NeedRanges` over the L0 fixture.
    #[cfg(feature = "write")]
    fn l0_machine_awaiting() -> (
        TakeRowsMachine,
        Arc<dyn RangeReader>,
        IoTarget,
        Vec<Range<u64>>,
    ) {
        let file = write_l0(|_| {});
        let (_s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let ScanStep::NeedRanges { mut requests, .. } = machine.poll(None, None).expect("poll")
        else {
            panic!("the first step must request ranges");
        };
        assert_eq!(requests.len(), 1);
        let req = requests.pop().expect("one request");
        (machine, dyn_reader, req.target, req.ranges)
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_mismatched_feeds_are_corrupt_and_then_the_machine_fails() {
        let (mut machine, reader, target, ranges) = l0_machine_awaiting();
        let bufs: Vec<Bytes> = ranges
            .iter()
            .map(|r| reader.read_range(r.clone()).expect("read"))
            .collect();
        let wrong_target = IoTarget::Pack([0x77u8; 16]);
        assert_ne!(wrong_target, target);
        let err = machine
            .feed_ranges(vec![(wrong_target, bufs)])
            .expect_err("wrong target");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let err = machine.poll(None, None).expect_err("post-failure poll");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_feeds_with_wrong_count_or_length_are_corrupt() {
        let (mut machine, reader, target, ranges) = l0_machine_awaiting();
        let mut bufs: Vec<Bytes> = ranges
            .iter()
            .map(|r| reader.read_range(r.clone()).expect("read"))
            .collect();
        bufs.pop();
        let err = machine
            .feed_ranges(vec![(target, bufs)])
            .expect_err("missing buffer");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");

        let (mut machine, reader, target, ranges) = l0_machine_awaiting();
        let mut bufs: Vec<Bytes> = ranges
            .iter()
            .map(|r| reader.read_range(r.clone()).expect("read"))
            .collect();
        bufs[0] = bufs[0].slice(..bufs[0].len() - 1);
        let err = machine
            .feed_ranges(vec![(target, bufs)])
            .expect_err("short buffer");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_feed_without_a_request_is_corrupt() {
        let file = write_l0(|_| {});
        let (_s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        let err = machine
            .feed_ranges(vec![(IoTarget::Cetra, Vec::new())])
            .expect_err("no request");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let err = machine.poll(None, None).expect_err("failed");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let err = machine
            .feed_pack_opens(vec![([0u8; 16], None)])
            .expect_err("no open");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_wrong_pack_open_id_is_corrupt() {
        let pack_id = [0xB8u8; 16];
        let (file, _pack) = write_l1_external(pack_id);
        let (_s3, dyn_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(dyn_reader.as_ref(), None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            None,
            &MIXED_ROWS,
            ScanRequest::default(),
        )
        .expect("machine");
        // Step until the machine asks for the external pack, then answer with another id.
        loop {
            match machine.poll(None, None).expect("poll") {
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs: Vec<Bytes> = req
                                .ranges
                                .iter()
                                .map(|r| dyn_reader.read_range(r.clone()).expect("read"))
                                .collect();
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed");
                }
                ScanStep::NeedPackOpen { packs } => {
                    assert_eq!(packs.len(), 1);
                    assert_eq!(packs[0].pack_id, pack_id);
                    let err = machine
                        .feed_pack_opens(vec![([0x42u8; 16], None)])
                        .expect_err("wrong pack id");
                    assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
                    break;
                }
                other => panic!("unexpected step {other:?}"),
            }
        }
    }

    /// Builds a `(id: Int64, input: Utf8?)` batch, the shape the reference's large-payload tests use.
    #[cfg(feature = "write")]
    fn id_input_batch(schema: &Arc<FormatSchema>, payloads: &[&str]) -> DecodedBatch {
        use crate::column::{DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
        let n = payloads.len();
        DecodedBatch::try_new_all(
            Arc::clone(schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .expect("id column"),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().copied())
                                .expect("utf8 buffer"),
                        ),
                        None,
                    )
                    .expect("input column"),
                ),
            ],
            n,
        )
        .expect("batch")
    }

    /// Port of `pass13_fix_n2_take_rows_cdc_dedup_over_128_mib_splits_waves`: 160 rows of one
    /// 1 MiB payload dedup to a tiny pack, but the logical column is over the 128 MiB target.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_cdc_dedup_over_128_mib_splits_waves() {
        use crate::WriteProfile;
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, test_spans_write_options};

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .expect("schema");
        let base = "The quick brown fox jumps over the lazy dog in a structured observability span trace payload. ";
        let mut one_mb = String::with_capacity(1024 * 1024 + 128);
        let mut seq = 0u32;
        while one_mb.len() < 1024 * 1024 {
            one_mb.push_str(base);
            one_mb.push_str(&format!("seg_{seq:05} "));
            seq += 1;
        }
        one_mb.truncate(1024 * 1024);
        let n_rows = 160usize;
        let pack_id = [0x92u8; 16];
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.row_group_size = n_rows;
        opts.mini_block_size = n_rows;
        opts.pack_id = Some(pack_id);
        let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut file = Vec::new();
        {
            let payloads: Vec<&str> = vec![one_mb.as_str(); n_rows];
            let batch = id_input_batch(&schema, &payloads);
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file),
                Arc::clone(&schema),
                opts,
                Some(&mut pack_builder),
            )
            .expect("writer");
            w.write_batch(&batch).expect("write");
            w.finish().expect("finish");
        }
        let mut pack = Vec::new();
        pack_builder.finish(&mut pack).expect("pack");
        assert!(
            pack.len() < 4 * 1024 * 1024,
            "expected a CDC-deduplicated pack, got {} bytes",
            pack.len()
        );

        let row_ids: Vec<u64> = (0..n_rows as u64).collect();
        let (machine, reference) = run_parity(
            &file,
            Some((pack_id, &pack)),
            &row_ids,
            ScanRequest::default(),
            1,
        );
        let waves = reference.result.as_ref().map_or(0, Vec::len);
        assert!(waves >= 2, "expected a split take, got {waves} batch(es)");
        // The tiny pack and file are cached whole on both sides: 0 GETs each, so compare exactly.
        assert_eq!(machine.gets, reference.gets, "GETs must match the reader");
    }

    /// The file of `take_rows_machine_large_l0_payload_splits_waves`: ~288 MiB of L0 payload in one
    /// row group of 180 rows, with the row ids `0..180`.
    #[cfg(feature = "write")]
    fn large_l0_split_fixture() -> (Vec<u8>, Vec<u64>) {
        use crate::WriteProfile;
        use crate::format::MAX_BATCH_DECODED_BYTES;
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, test_spans_write_options};

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .expect("schema");
        let n_rows = 180usize;
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut seed_block = String::with_capacity(32 * 1024);
        for _ in 0..(32 * 1024) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed_block.push((b'a' + ((rng >> 56) as u8 % 26)) as char);
        }
        let payload_body = seed_block.repeat(50);
        let payloads: Vec<String> = (0..n_rows)
            .map(|i| format!("L0_ROW_{i:04}_{payload_body}"))
            .collect();
        let mut opts = test_spans_write_options(WriteProfile::L0Fast);
        opts.row_group_size = 256;
        opts.mini_block_size = 256;
        opts.max_row_group_bytes = MAX_BATCH_DECODED_BYTES / 2;
        let mut file = Vec::new();
        {
            let refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = id_input_batch(&schema, &refs);
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file),
                Arc::clone(&schema),
                opts,
                None,
            )
            .expect("writer");
            w.write_batch(&batch).expect("write");
            w.finish().expect("finish");
        }
        let row_ids: Vec<u64> = (0..n_rows as u64).collect();
        (file, row_ids)
    }

    /// Port of `pass13_fix_m3_take_rows_large_l0_payload_splits_waves`: ~288 MiB of L0 payload in
    /// one row group must split into sub-waves with the same batches and GETs as the reader.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_large_l0_payload_splits_waves() {
        let (file, row_ids) = large_l0_split_fixture();
        let (machine, reference) = run_parity(&file, None, &row_ids, ScanRequest::default(), 1);
        let waves = reference.result.as_ref().map_or(0, Vec::len);
        assert!(waves >= 2, "expected a split take, got {waves} batch(es)");
        assert!(reference.gets > 0, "the reference must issue GETs");
        assert!(
            machine.gets <= reference.gets,
            "the machine must not add GETs"
        );
    }

    /// A failed feed keeps the machine's reservation on the budget until the next `poll`, and that
    /// `poll` releases it exactly once. The failing read comes after a batch, so the machine holds
    /// a reservation then (the drive-level failure test cannot reach that: its fixture reads
    /// everything before its first reservation).
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_failed_feed_releases_its_reservation_once() {
        const RES_BEFORE: usize = 4096;
        let (file, row_ids) = large_l0_split_fixture();
        let reader = SliceReader::new(file);
        let meta = CetraFileMeta::read_from(&reader, None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            false,
            None,
            &row_ids,
            ScanRequest::default(),
        )
        .expect("machine");
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        budget.try_grow(RES_BEFORE).expect("seed");
        let mut handed = 0usize;
        let mut emitted = false;
        loop {
            let step = machine
                .poll(None, Some(&mut budget as &mut dyn MemoryBudget))
                .expect("poll");
            match step {
                ScanStep::Batch { batch, .. } => {
                    handed += batch.memory_bytes();
                    emitted = true;
                }
                ScanStep::NeedRanges { requests, .. } if emitted => {
                    assert_eq!(requests.len(), 1);
                    let req = &requests[0];
                    let mut bufs = reader.read_ranges(&req.ranges).expect("read ranges");
                    let held = budget.size().saturating_sub(RES_BEFORE + handed);
                    assert!(held > 0, "the machine must hold a reservation at this read");
                    // One byte short in the last buffer: `feed_ranges` rejects the mismatch.
                    let last = bufs.last_mut().expect("a non-empty read");
                    *last = last.slice(..last.len() - 1);
                    assert!(
                        machine.feed_ranges(vec![(req.target, bufs)]).is_err(),
                        "short feed"
                    );
                    assert_eq!(
                        budget.size(),
                        RES_BEFORE + handed + held,
                        "a failed feed keeps the reservation until the next poll"
                    );
                    assert!(
                        machine
                            .poll(None, Some(&mut budget as &mut dyn MemoryBudget))
                            .is_err(),
                        "a failed machine stays failed"
                    );
                    assert_eq!(
                        budget.size(),
                        RES_BEFORE + handed,
                        "the poll releases the machine's reservation"
                    );
                    assert!(
                        machine
                            .poll(None, Some(&mut budget as &mut dyn MemoryBudget))
                            .is_err()
                    );
                    assert_eq!(
                        budget.size(),
                        RES_BEFORE + handed,
                        "a later poll releases nothing more"
                    );
                    return;
                }
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs = reader.read_ranges(&req.ranges).expect("read ranges");
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed ranges");
                }
                ScanStep::NeedPackOpen { .. } => panic!("the fixture has no external pack"),
                ScanStep::Done => panic!("the take must read again after its first batch"),
            }
        }
    }

    /// Split units stream: a sub-wave's batches leave the machine before the last sub-wave is read,
    /// so the take does not reserve the whole output at once. The bound checked is
    /// `peak_held < total`, where `peak_held` is the machine's own reservation. That is the batches
    /// of one sub-wave not yet moved into the coalescing run, plus the run, which is flushed once
    /// the next batch would push it past `TAKE_COALESCE_MAX_BYTES` (64 MiB). Buffering every
    /// sub-wave before the first batch would hold all `total` bytes.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_split_unit_streams_batches_between_sub_waves() {
        let (file, row_ids) = large_l0_split_fixture();
        let reader = SliceReader::new(file.clone());
        let meta = CetraFileMeta::read_from(&reader, None).expect("meta");
        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            false,
            None,
            &row_ids,
            ScanRequest::default(),
        )
        .expect("machine");
        let mut budget = FixedMemoryBudget::new(usize::MAX);
        let mut events: Vec<&'static str> = Vec::new();
        let mut batches = Vec::new();
        // Bytes of the batches handed out so far. The consumer holds them, so the budget keeps
        // counting them; the machine's own reservation is the rest.
        let mut handed = 0usize;
        let mut peak_held = 0usize;
        loop {
            match machine
                .poll(None, Some(&mut budget as &mut dyn MemoryBudget))
                .expect("poll")
            {
                ScanStep::NeedRanges { requests, .. } => {
                    events.push("read");
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs = reader.read_ranges(&req.ranges).expect("read ranges");
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed ranges");
                }
                ScanStep::Batch { batch, .. } => {
                    events.push("batch");
                    handed += batch.memory_bytes();
                    batches.push(batch);
                }
                ScanStep::NeedPackOpen { .. } => panic!("the fixture has no external pack"),
                ScanStep::Done => break,
            }
            peak_held = peak_held.max(budget.size().saturating_sub(handed));
        }

        let first_batch = events
            .iter()
            .position(|e| *e == "batch")
            .expect("a batch is emitted");
        let last_read = events
            .iter()
            .rposition(|e| *e == "read")
            .expect("a read is issued");
        assert!(
            first_batch < last_read,
            "a batch must leave before the last read: {events:?}"
        );
        assert!(
            peak_held < handed,
            "the machine's peak reservation {peak_held} must stay below the whole output {handed}"
        );
        let reference = reference_side(
            &file,
            None,
            &row_ids,
            &ScanRequest::default(),
            1,
            None,
            None,
        );
        assert_eq!(
            batches,
            reference.result.expect("reference take"),
            "batches must match the sync reader"
        );
    }

    /// Port of `field_paths_prunes_unreferenced_struct_children_io`: `messages` is a
    /// `List<Struct<role, content>>` whose `content` is an external payload. The take matches the
    /// reader with the full projection and with `field_paths` pruning `content`.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_nested_list_struct_payload_matches_reader_with_field_paths() {
        use crate::WriteProfile;
        use crate::bitmap::Bitmap;
        use crate::column::{DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};

        let msg_fields = vec![
            FormatField::new("role", PhysicalType::Utf8, false),
            FormatField::new("content", PhysicalType::Utf8, true),
        ];
        let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new(
                "messages",
                PhysicalType::List(Box::new(msg_struct_dt.clone())),
                true,
            ),
        ])
        .expect("schema");

        // Rows 0..16 are NULL lists, rows 16..32 are empty lists, rows 32..48 hold one message each.
        let n = 48usize;
        let mut list_nulls = Bitmap::new_ones(n);
        for r in 0..16 {
            list_nulls.set(r, false).expect("null bit");
        }
        let mut offsets = Vec::with_capacity(n + 1);
        offsets.push(0u32);
        let mut roles: Vec<&str> = Vec::new();
        let mut contents: Vec<String> = Vec::new();
        for r in 0..n {
            if r >= 32 {
                roles.push(if r % 2 == 0 { "user" } else { "assistant" });
                // 160 KiB of pseudo-random letters per row: compressed pack exceeds `S3_CACHE_BLOCK_BYTES` (1 MiB) so chunks lie outside the pack's retained tail.
                let body: String = noise_bytes(r, 160 * 1024)
                    .iter()
                    .map(|b| char::from(b'a' + b % 26))
                    .collect();
                contents.push(format!("LARGE_PAYLOAD_BODY_{r}_{body}"));
            }
            offsets.push(roles.len() as u32);
        }
        let content_refs: Vec<&str> = contents.iter().map(String::as_str).collect();
        let content_nulls = Bitmap::new_ones(contents.len());
        let struct_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                    fields: msg_fields,
                    columns: vec![
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(roles).expect("role buffer"),
                                ),
                                None,
                            )
                            .expect("role column"),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(content_refs)
                                        .expect("content buffer"),
                                ),
                                Some(content_nulls),
                            )
                            .expect("content column"),
                        ),
                    ],
                    row_count: contents.len(),
                })),
                None,
            )
            .expect("struct column"),
        );
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .expect("id column"),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::List(Box::new(crate::column::DecodedList {
                            item_type: msg_struct_dt,
                            offsets,
                            values: Box::new(struct_col),
                        })),
                        Some(list_nulls),
                    )
                    .expect("list column"),
                ),
            ],
            n,
        )
        .expect("batch");

        let pack_id = [0x51u8; 16];
        let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.mini_block_size = 16;
        opts.row_group_size = n;
        opts.payload_cols = vec!["messages.content".to_owned()];
        let mut file = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file),
                Arc::clone(&schema),
                opts,
                Some(&mut pack_builder),
            )
            .expect("writer");
            w.write_batch(&batch).expect("write");
            w.finish().expect("finish");
        }
        let mut pack = Vec::new();
        pack_builder.finish(&mut pack).expect("pack");
        let rows: Vec<u64> = vec![40, 3, 20, 33, 47, 0, 16, 45];

        let (machine, reference) = run_parity(
            &file,
            Some((pack_id, &pack)),
            &rows,
            ScanRequest::default(),
            1,
        );
        assert!(reference.result.as_ref().is_ok_and(|b| !b.is_empty()));
        assert!(reference.gets > 0, "the reference must read the payload");
        assert!(machine.gets > 0, "the machine must read the payload");

        let pruned = ScanRequest {
            field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
            ..ScanRequest::default()
        };
        let (machine, reference) = run_parity(&file, Some((pack_id, &pack)), &rows, pruned, 1);
        assert!(reference.result.as_ref().is_ok_and(|b| !b.is_empty()));
        assert!(
            machine.gets <= reference.gets,
            "the machine must not add GETs"
        );
    }

    /// Port of the writer's spilled-lazy-index layout (writer/tests.rs, the prefetch-floor case): a
    /// `Dict` index spills before the tail prefetch floor and a `NarrowTrigram` index lies inside it.
    /// The take projects the dict-encoded column and must match the reader with the same GETs.
    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_spilled_lazy_dict_matches_reader() {
        use crate::WriteProfile;
        use crate::column::{DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
        use crate::format::{DEFAULT_TAIL_HINT, LazyIndexKind};
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("big_dict", PhysicalType::Utf8, false),
            FormatField::new("trigram_col", PhysicalType::Utf8, false),
        ])
        .expect("schema");
        // 7,500 distinct incompressible 60-character strings, each repeated 4 times.
        let distinct_count = 7_500usize;
        let rows_count = distinct_count * 4;
        let distinct: Vec<String> = (0..distinct_count)
            .map(|i| {
                noise_bytes(i, 30)
                    .iter()
                    .flat_map(|b| {
                        [b >> 4, b & 0xF].map(|d| char::from_digit(u32::from(d), 16).unwrap_or('0'))
                    })
                    .collect()
            })
            .collect();
        let dict_vals: Vec<&str> = (0..rows_count)
            .map(|i| distinct[i % distinct_count].as_str())
            .collect();
        let trigram_vals: Vec<String> = (0..rows_count)
            .map(|i| {
                format!(
                    "worker.op_{i}_svc_{}_reg_{}_xyz",
                    i.wrapping_mul(2_654_435_761) % 1_000,
                    i % 37
                )
            })
            .collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dict_vals).expect("dict")),
                        None,
                    )
                    .expect("dict column"),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(trigram_vals.iter().map(String::as_str))
                                .expect("trigram"),
                        ),
                        None,
                    )
                    .expect("trigram column"),
                ),
            ],
            rows_count,
        )
        .expect("batch");

        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.bloom_cols.clear();
        opts.hot_bloom_col = None;
        opts.narrow_trigram_cols = vec!["trigram_col".to_owned()];
        let mut file = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut file),
            Arc::clone(&schema),
            opts,
            None,
        )
        .expect("writer");
        writer.write_batch(&batch).expect("write");
        let (_, stats, written_meta, _) = writer.finish_with_meta().expect("finish");

        // The placement facts of the writer's prefetch-floor case.
        assert!(stats.lazy_index_bytes > u64::from(DEFAULT_TAIL_HINT));
        let floor = written_meta
            .file_len
            .saturating_sub(u64::from(DEFAULT_TAIL_HINT));
        let dict_idx = written_meta
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::Dict)
            .expect("spilled Dict entry");
        let trigram_idx = written_meta
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::NarrowTrigram)
            .expect("NarrowTrigram entry");
        assert!(written_meta.lazy_dir[dict_idx].offset < floor);
        assert!(written_meta.lazy_dir[trigram_idx].offset >= floor);
        assert!(!written_meta.inline_lazy.contains_key(&dict_idx));

        let rows: Vec<u64> = (0..rows_count as u64)
            .step_by(997)
            .chain([5, 7, 5])
            .collect();
        let (machine, reference) = run_parity(&file, None, &rows, ScanRequest::default(), 1);
        assert!(reference.result.as_ref().is_ok_and(|b| !b.is_empty()));
        assert!(reference.gets > 0, "the reference must read the blocks");
        assert_eq!(
            machine.gets, reference.gets,
            "the dict bytes must ride the same waves as the blocks"
        );
    }

    #[cfg(feature = "write")]
    type MultiPackFixture = (Vec<u8>, Vec<([u8; 16], Vec<u8>)>);

    #[cfg(feature = "write")]
    fn multi_pack_external_fixture() -> MultiPackFixture {
        use crate::WriteProfile;
        use crate::bitmap::Bitmap;
        use crate::column::{BinaryBuffer, DecodedColumn, DecodedFlat, DecodedFlatColumn};
        use crate::payload::PayloadRefRow;
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::types::{FormatField, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};

        let pack_ids = [[0xD1u8; 16], [0xD2u8; 16], [0xD3u8; 16]];
        let mut packs = Vec::with_capacity(pack_ids.len());
        for (p_idx, &pack_id) in pack_ids.iter().enumerate() {
            let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
            // 7 x 200 KiB incompressible chunks (~1.4 MiB > 1 MiB retained tail) so chunk 0
            // sits outside the pack's retained tail and triggers a real `NeedRanges` read.
            for c_idx in 0..7usize {
                let bytes = noise_bytes(p_idx * 100 + c_idx + 1, 200 * 1024);
                let cid = builder.intern_chunk(&bytes).expect("intern chunk");
                assert_eq!(cid, c_idx as u32);
            }
            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).expect("finish pack");
            packs.push((pack_id, pack_bytes));
        }

        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("blob", PhysicalType::Binary, true),
            ])
            .expect("schema"),
        );
        let n = 3usize;
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1, 2]), None)
                        .expect("ids"),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            BinaryBuffer::try_new(vec![0, 0, 0, 0], Vec::new()).expect("blob"),
                        ),
                        Some(Bitmap::new_ones(n)),
                    )
                    .expect("blob col"),
                ),
            ],
            n,
        )
        .expect("batch");

        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.payload_cols = vec!["blob".to_owned()];
        let mut file = Vec::new();
        {
            let mut w = CetraWriter::new_with_owned_pack(
                std::io::Cursor::new(&mut file),
                schema,
                opts,
                None::<ChunkPackBuilder>,
            )
            .expect("writer");
            w.set_pack_ids(pack_ids.to_vec());
            let mut prechunked = HashMap::new();
            prechunked.insert(
                1usize,
                vec![
                    PayloadRefRow::Chunks(vec![(0, 0)]),
                    PayloadRefRow::Chunks(vec![(1, 0)]),
                    PayloadRefRow::Chunks(vec![(2, 0)]),
                ],
            );
            w.write_batch_with_prechunked_refs(&batch, &prechunked, None)
                .expect("write");
            w.finish().expect("finish");
        }
        (file, packs)
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_batches_multi_pack_opens_and_reads_into_single_steps() {
        use crate::io::format_pack_uuid;
        use crate::reader::{CetraReader, InMemoryPackResolver};

        let (file, pack_blobs) = multi_pack_external_fixture();
        let pack_ids: Vec<[u8; 16]> = pack_blobs.iter().map(|(id, _)| *id).collect();
        let (_, cetra_reader) = s3_pair(&file);
        let (meta, tail_start, tail) =
            CetraFileMeta::read_from_with_tail(cetra_reader.as_ref(), None).expect("meta");
        let mut resolver = InMemoryPackResolver::new();
        let mut pack_readers = HashMap::new();
        for (id, bytes) in &pack_blobs {
            let (_, r) = s3_pair(bytes);
            let pack = Arc::new(ChunkPackReader::open(r).expect("open pack"));
            resolver.insert(*id, Arc::clone(&pack));
            pack_readers.insert(*id, pack);
        }
        let ref_reader =
            CetraReader::open(Arc::clone(&cetra_reader), Some(Arc::new(resolver))).expect("ref");
        let ref_batches = ref_reader
            .take_rows(&[0, 1, 2], None, 1)
            .expect("reference take");

        let mut machine = TakeRowsMachine::new(
            Arc::new(meta),
            true,
            Some((tail_start, tail)),
            &[0, 1, 2],
            ScanRequest::default(),
        )
        .expect("machine");

        let mut pack_open_steps = 0usize;
        let mut pack_range_steps = 0usize;
        let mut batches = Vec::new();
        loop {
            match machine.poll(None, None).expect("poll") {
                ScanStep::NeedPackOpen { packs } => {
                    pack_open_steps += 1;
                    let expected: Vec<PackOpenRequest> = pack_ids
                        .iter()
                        .map(|&pack_id| PackOpenRequest {
                            pack_id,
                            relative_path: format!("{}.ctpk", format_pack_uuid(pack_id)),
                        })
                        .collect();
                    assert_eq!(packs, expected);
                    let opened = packs
                        .iter()
                        .map(|req| {
                            let toc = pack_readers[&req.pack_id].opened_pack_toc();
                            (req.pack_id, Some(toc))
                        })
                        .collect();
                    machine.feed_pack_opens(opened).expect("feed_pack_opens");
                }
                ScanStep::NeedRanges { requests, .. } => {
                    if requests
                        .iter()
                        .any(|r| matches!(r.target, IoTarget::Pack(_)))
                    {
                        pack_range_steps += 1;
                        let targets: Vec<IoTarget> = requests.iter().map(|r| r.target).collect();
                        assert_eq!(
                            targets,
                            pack_ids
                                .iter()
                                .copied()
                                .map(IoTarget::Pack)
                                .collect::<Vec<_>>()
                        );
                    }
                    let responses = requests
                        .into_iter()
                        .map(|req| {
                            let bufs = match req.target {
                                IoTarget::Cetra => {
                                    cetra_reader.read_ranges(&req.ranges).expect("read cetra")
                                }
                                IoTarget::Pack(pack_id) => pack_readers[&pack_id]
                                    .read_pack_ranges_raw(&req.ranges)
                                    .expect("read pack"),
                            };
                            (req.target, bufs)
                        })
                        .collect();
                    machine.feed_ranges(responses).expect("feed_ranges");
                }
                ScanStep::Batch { batch, .. } => batches.push(batch),
                ScanStep::Done => break,
            }
        }
        assert_eq!(pack_open_steps, 1);
        assert_eq!(pack_range_steps, 1);
        assert_eq!(batches, ref_batches);
    }

    #[cfg(feature = "write")]
    #[test]
    fn take_rows_machine_multi_pack_feed_validation_is_atomic() {
        let (file, pack_blobs) = multi_pack_external_fixture();
        let pack_ids: Vec<[u8; 16]> = pack_blobs.iter().map(|(id, _)| *id).collect();
        let (_, cetra_reader) = s3_pair(&file);
        let (meta, _, _) =
            CetraFileMeta::read_from_with_tail(cetra_reader.as_ref(), None).expect("meta");
        let meta = Arc::new(meta);
        let mut pack_readers = HashMap::new();
        for (id, bytes) in &pack_blobs {
            let (_, r) = s3_pair(bytes);
            let pack = Arc::new(ChunkPackReader::open(r).expect("open pack"));
            pack_readers.insert(*id, pack);
        }

        let awaiting_pack_opens = || -> (TakeRowsMachine, Vec<PackOpenRequest>) {
            let mut machine = TakeRowsMachine::new(
                Arc::clone(&meta),
                true,
                None,
                &[0, 1, 2],
                ScanRequest::default(),
            )
            .expect("machine");
            loop {
                match machine.poll(None, None).expect("poll") {
                    ScanStep::NeedPackOpen { packs } => {
                        assert_eq!(packs.len(), 3);
                        return (machine, packs);
                    }
                    ScanStep::NeedRanges { requests, .. } => {
                        let responses = requests
                            .into_iter()
                            .map(|req| {
                                (
                                    req.target,
                                    cetra_reader.read_ranges(&req.ranges).expect("read cetra"),
                                )
                            })
                            .collect();
                        machine.feed_ranges(responses).expect("feed_ranges");
                    }
                    other => panic!("unexpected step {other:?}"),
                }
            }
        };

        // 1. Mismatched length in `feed_pack_opens`.
        let (mut m, packs) = awaiting_pack_opens();
        let mut short_opens: Vec<_> = packs[..2]
            .iter()
            .map(|r| (r.pack_id, Some(pack_readers[&r.pack_id].opened_pack_toc())))
            .collect();
        let err = m
            .feed_pack_opens(std::mem::take(&mut short_opens))
            .expect_err("short opens");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        assert!(!m.staged_packs.is_known(pack_ids[0]));
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 2a. Bad requested `pack_id` in second element of `feed_pack_opens`.
        let (mut m, packs) = awaiting_pack_opens();
        let bad_req_opens = vec![
            (
                packs[0].pack_id,
                Some(pack_readers[&packs[0].pack_id].opened_pack_toc()),
            ),
            (
                [0xFFu8; 16],
                Some(pack_readers[&packs[1].pack_id].opened_pack_toc()),
            ),
            (
                packs[2].pack_id,
                Some(pack_readers[&packs[2].pack_id].opened_pack_toc()),
            ),
        ];
        let err = m
            .feed_pack_opens(bad_req_opens)
            .expect_err("wrong pack_id in second entry");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        assert!(
            !m.staged_packs.is_known(pack_ids[0]),
            "entry 0 must not be registered when entry 1 fails"
        );
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 2b. TOC `postscript.pack_id` mismatch in second element of `feed_pack_opens`.
        let (mut m, packs) = awaiting_pack_opens();
        let bad_toc_opens = vec![
            (
                packs[0].pack_id,
                Some(pack_readers[&packs[0].pack_id].opened_pack_toc()),
            ),
            (
                packs[1].pack_id,
                Some(pack_readers[&packs[0].pack_id].opened_pack_toc()),
            ),
            (
                packs[2].pack_id,
                Some(pack_readers[&packs[2].pack_id].opened_pack_toc()),
            ),
        ];
        let err = m
            .feed_pack_opens(bad_toc_opens)
            .expect_err("mismatched toc pack_id in second entry");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        assert!(
            !m.staged_packs.is_known(pack_ids[0]),
            "entry 0 must not be registered when entry 1 TOC fails"
        );
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));

        let awaiting_pack_ranges = || -> (TakeRowsMachine, Vec<TargetRangeRequest>) {
            let (mut m, packs) = awaiting_pack_opens();
            let opens = packs
                .into_iter()
                .map(|r| (r.pack_id, Some(pack_readers[&r.pack_id].opened_pack_toc())))
                .collect();
            m.feed_pack_opens(opens).expect("feed_pack_opens");
            let ScanStep::NeedRanges { requests, .. } = m.poll(None, None).expect("poll") else {
                panic!("expected multi-pack NeedRanges");
            };
            assert_eq!(requests.len(), 3);
            (m, requests)
        };

        let read_pack_responses = |requests: &[TargetRangeRequest]| -> Vec<(IoTarget, Vec<Bytes>)> {
            requests
                .iter()
                .map(|req| {
                    let IoTarget::Pack(pack_id) = req.target else {
                        panic!("expected IoTarget::Pack");
                    };
                    let bufs = pack_readers[&pack_id]
                        .read_pack_ranges_raw(&req.ranges)
                        .expect("read pack");
                    (req.target, bufs)
                })
                .collect()
        };

        // 3. Mismatched length in `feed_ranges`.
        let (mut m, requests) = awaiting_pack_ranges();
        let mut responses = read_pack_responses(&requests);
        responses.pop();
        let err = m.feed_ranges(responses).expect_err("short responses");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let (staged0, _) = m.staged_packs.get_open(pack_ids[0]).expect("pack 0 open");
        assert!(staged0.read_range(requests[0].ranges[0].clone()).is_err());
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. Swapped target order in `feed_ranges`.
        let (mut m, requests) = awaiting_pack_ranges();
        let mut responses = read_pack_responses(&requests);
        responses.swap(0, 1);
        let err = m.feed_ranges(responses).expect_err("swapped targets");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let (staged0, _) = m.staged_packs.get_open(pack_ids[0]).expect("pack 0 open");
        let (staged1, _) = m.staged_packs.get_open(pack_ids[1]).expect("pack 1 open");
        assert!(staged0.read_range(requests[0].ranges[0].clone()).is_err());
        assert!(staged1.read_range(requests[1].ranges[0].clone()).is_err());
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. Wrong buffer length in second target of `feed_ranges` leaves target 0 unstaged.
        let (mut m, requests) = awaiting_pack_ranges();
        let mut responses = read_pack_responses(&requests);
        let buf = &mut responses[1].1[0];
        *buf = buf.slice(..buf.len() - 1);
        let err = m
            .feed_ranges(responses)
            .expect_err("short buffer in second target");
        assert!(matches!(err, FormatError::Corrupt { .. }), "{err:?}");
        let (staged0, _) = m.staged_packs.get_open(pack_ids[0]).expect("pack 0 open");
        assert!(
            staged0.read_range(requests[0].ranges[0].clone()).is_err(),
            "target 0 must remain unstaged when target 1 fails validation"
        );
        assert!(matches!(
            m.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn sync_take_rows_and_drive_loops_pass_pack_hint_for_zero_tail_open() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::codec::WriteProfile;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::format::ExternalPackHint;
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::reader::InMemoryPackResolver;
        use crate::sans_io::{ScanMachine, drive_scan_sync};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::writer::{CetraWriter, PackMode, WriteOptions};

        struct RecordingRangeReader {
            inner: SliceReader,
            reads: Mutex<Vec<Range<u64>>>,
        }

        impl RecordingRangeReader {
            fn new(bytes: Vec<u8>) -> Self {
                Self {
                    inner: SliceReader::new(bytes),
                    reads: Mutex::new(Vec::new()),
                }
            }

            fn max_read_end(&self) -> u64 {
                self.reads
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| r.end)
                    .max()
                    .unwrap_or(0)
            }
        }

        impl RangeReader for RecordingRangeReader {
            fn file_len(&self) -> u64 {
                self.inner.file_len()
            }

            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.reads.lock().unwrap().push(range.clone());
                self.inner.read_range(range)
            }
        }

        struct CountingHintResolver {
            expected_pack_id: [u8; 16],
            pack_reader: Arc<RecordingRangeReader>,
            resolve_without_hint_calls: AtomicUsize,
            hint_hydrated_calls: AtomicUsize,
        }

        impl CountingHintResolver {
            fn new(expected_pack_id: [u8; 16], pack_bytes: Vec<u8>) -> Self {
                Self {
                    expected_pack_id,
                    pack_reader: Arc::new(RecordingRangeReader::new(pack_bytes)),
                    resolve_without_hint_calls: AtomicUsize::new(0),
                    hint_hydrated_calls: AtomicUsize::new(0),
                }
            }
        }

        impl PackResolver for CountingHintResolver {
            fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
                self.resolve_without_hint_calls
                    .fetch_add(1, Ordering::Relaxed);
                if pack_id != self.expected_pack_id {
                    return Err(FormatError::MissingPack { pack_id });
                }
                Ok(Arc::new(ChunkPackReader::open(
                    Arc::clone(&self.pack_reader) as Arc<dyn RangeReader>,
                )?))
            }

            fn resolve_with_hint(
                &self,
                pack_id: [u8; 16],
                hint: Option<&ExternalPackHint>,
            ) -> Result<Arc<ChunkPackReader>, FormatError> {
                if pack_id != self.expected_pack_id {
                    return Err(FormatError::MissingPack { pack_id });
                }
                let rr: Arc<dyn RangeReader> =
                    Arc::clone(&self.pack_reader) as Arc<dyn RangeReader>;
                if let Some(h) = hint
                    && rr.file_len() == h.file_len
                    && let Some(toc) = PackToc::from_external_hint(pack_id, h)?
                {
                    self.hint_hydrated_calls.fetch_add(1, Ordering::Relaxed);
                    return Ok(Arc::new(ChunkPackReader::open_with_toc(rr, toc)?));
                }
                self.resolve(pack_id)
            }
        }

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Utf8, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let ids: Vec<String> = (0..12).map(|i| format!("id-{i:04}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let pad = "z".repeat(300);
        let bodies: Vec<String> = (0..12).map(|i| format!("payload-{i:04}-{pad}")).collect();
        let body_refs: Vec<&str> = bodies.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(id_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(body_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            12,
        )
        .unwrap();

        let pack_id = [0x71u8; 16];
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.pack_mode = PackMode::External;
        opts.payload_cols = vec!["body".to_owned()];
        let pack_opts = PackWriteOptions {
            enable_trigram_skip: false,
            target_frame_raw_bytes: 512,
            ..PackWriteOptions::default()
        };
        let pb =
            ChunkPackBuilder::new_streaming(pack_id, pack_opts, std::io::Cursor::new(Vec::new()))
                .unwrap();
        let mut writer = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            opts,
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (cetra_cur, _wstats, meta, pack_opt) = writer.finish_with_meta().unwrap();
        let (pack_cur, _pstats) = pack_opt.unwrap();
        let cetra_bytes = cetra_cur.into_inner();
        let pack_bytes = pack_cur.into_inner();

        let hint = meta.pack_hint(pack_id).expect("pack hint").clone();
        assert!(hint.inline_toc.is_some());
        let data_end = hint.file_len - u64::from(hint.toc_stored_len);

        let mut baseline_res = InMemoryPackResolver::new();
        baseline_res
            .insert_bytes(pack_id, pack_bytes.clone())
            .unwrap();
        let baseline_reader = CetraReader::open(
            Arc::new(SliceReader::new(cetra_bytes.clone())),
            Some(Arc::new(baseline_res)),
        )
        .unwrap();
        let expected_take = baseline_reader.take_rows(&[0, 5, 11], None, 1).unwrap();
        let expected_scan = baseline_reader.scan(&ScanRequest::default()).unwrap();

        // 1. CetraReader::take_rows passes pack_hint and performs 0 TOC/tail reads.
        let take_resolver = Arc::new(CountingHintResolver::new(pack_id, pack_bytes.clone()));
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(cetra_bytes.clone())),
            Some(Arc::clone(&take_resolver) as Arc<dyn PackResolver>),
        )
        .unwrap();
        let got_take = reader.take_rows(&[0, 5, 11], None, 1).unwrap();
        assert_eq!(got_take, expected_take);
        assert_eq!(
            take_resolver
                .resolve_without_hint_calls
                .load(Ordering::Relaxed),
            0
        );
        assert!(take_resolver.hint_hydrated_calls.load(Ordering::Relaxed) >= 1);
        assert!(
            take_resolver.pack_reader.max_read_end() > 0
                && take_resolver.pack_reader.max_read_end() <= data_end,
            "expected frame-only reads <= {data_end}, got max_end={}",
            take_resolver.pack_reader.max_read_end()
        );

        // 2. drive_take_loop passes pack_hint and performs 0 TOC/tail reads.
        let loop_take_resolver = CountingHintResolver::new(pack_id, pack_bytes.clone());
        let cetra_slice = SliceReader::new(cetra_bytes);
        let shared_meta = Arc::new(CetraFileMeta::read_from(&cetra_slice, None).unwrap());
        let mut take_machine = TakeRowsMachine::new(
            Arc::clone(&shared_meta),
            false,
            None,
            &[0, 5, 11],
            ScanRequest::default(),
        )
        .unwrap();
        let got_loop_take = drive_take_loop(
            &mut take_machine,
            &cetra_slice,
            Some(&loop_take_resolver),
            None,
            None,
        )
        .unwrap();
        assert_eq!(got_loop_take, expected_take);
        assert_eq!(
            loop_take_resolver
                .resolve_without_hint_calls
                .load(Ordering::Relaxed),
            0
        );
        assert!(
            loop_take_resolver
                .hint_hydrated_calls
                .load(Ordering::Relaxed)
                >= 1
        );
        assert!(
            loop_take_resolver.pack_reader.max_read_end() > 0
                && loop_take_resolver.pack_reader.max_read_end() <= data_end
        );

        // 3. drive_scan_sync passes pack_hint and performs 0 TOC/tail reads.
        let scan_resolver = CountingHintResolver::new(pack_id, pack_bytes);
        let mut scan_machine =
            ScanMachine::new(shared_meta, false, None, ScanRequest::default(), false).unwrap();
        let got_scan = drive_scan_sync(
            &mut scan_machine,
            &cetra_slice,
            Some(&scan_resolver),
            None,
            None,
        )
        .unwrap();
        assert_eq!(got_scan, expected_scan);
        assert_eq!(
            scan_resolver
                .resolve_without_hint_calls
                .load(Ordering::Relaxed),
            0
        );
        assert!(scan_resolver.hint_hydrated_calls.load(Ordering::Relaxed) >= 1);
        assert!(
            scan_resolver.pack_reader.max_read_end() > 0
                && scan_resolver.pack_reader.max_read_end() <= data_end
        );
    }
}
