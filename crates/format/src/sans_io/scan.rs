//! Pure-sync [`ScanMachine`]: the Sans-I/O form of [`CetraScanIter`](crate::reader::CetraScanIter).
//!
//! The machine mirrors `reader/stream.rs` step for step (same reads, same order, same coalescing,
//! same errors, same cancel and budget order). It never performs I/O: whenever a wave needs bytes
//! it returns [`ScanStep::NeedRanges`] or [`ScanStep::NeedPackOpen`], and the caller feeds them
//! back. A step is re-entrant: when bytes are missing it leaves its state untouched, so the same
//! step runs again after the feed and finds everything staged.
//!
//! Two coordinate spaces are kept apart. `staged_cetra` holds `.cetra` file offsets; each opened
//! pack has its own pack-relative `StagedRangeReader` inside [`StagedPackResolver`]. An embedded
//! pack's bytes are requested in `.cetra` coordinates and stored pack-relative (Rule B).
//!
//! Payload substring search runs in per-MB and batched modes (State 5), with CR01 (5b) and the
//! inline fast path (5a). State 2 (`PrePlanPackShortCircuit`) probes external packs before a row
//! group's Wave 1. `top_k` (State 8: `TopKPlan`, `TopKScanRg`, then `TopKTake`) runs the same
//! State 2 probe while planning, and its Phase 1 runs State 5 when the request has substrings.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;

use super::take::{
    IoTarget, PackOpenRequest, ScanStep, StagedPackResolver, TakeRowsMachine, TargetRangeRequest,
    eligible_prefetch_packs, embedded_pack_tail, translate_pack_ranges,
};
use super::{OpenedPackToc, PackOpenMachine, PackOpenStep};
use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::decode_mini_block_selected;
use crate::column::{DecodedBatch, Selection};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_NO_INLINE_PAYLOADS, BLOCK_FRAME_HEADER_LEN, BlockEntry,
    COL_FLAG_HAS_FILE_DICT, COL_FLAG_HAS_TRIGRAM_INDEX, Encoding, L0_LOCAL_PACK_IDX, LocalityGroup,
};
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::{PackLocation, RangeReader, StagedRangeReader, resolve_pack_location};
use crate::parallel::{MAX_PARALLEL_THREADS, TaskExecutor, enter_executor_scope};
use crate::payload::pack::{ChunkPackReader, PackCoalesceMode, plan_pack_coalesced_ranges};
use crate::payload::search::{
    Cr01PackPlan, Cr01PackPlanStepper, NeedleMatcher, PackRowSearchStepper, PackSearchWave,
    RetainedPackChunks, pack_hint_short_circuits_all, pack_short_circuits_all,
    postscript_can_short_circuit_needle,
};
use crate::payload::{FLAT_REF_NULL, FlatPayloadRefs};
use crate::reader::eval::{
    AncestorChainMap, CetraRangesWave, Cr01ColEvalStepper, Cr01ColEvalWave, InlineFastPathMeta,
    InlineFastPathStepper, PayloadOrGroup, decode_ancestor_chain_map, eval_narrow_sub_disjunct,
    group_payload_or_disjuncts, is_always_false_pred, is_payload_blk_all_null,
    is_supported_id_lookup_type, plan_missing_blocks_on_demand, trim_bitmap_mask,
};
use crate::reader::payload::{
    L0PayloadSource, ParsedL0Payload, PayloadWavePlan, ResolvedChunks, clone_decoded_p1_for_wave,
    eval_l0_local_chunks_substring, scan_mb_pass1, validate_pack_refs_against_bounds,
};
use crate::reader::plan::{
    ActiveMiniBlock, BlockCacheReader, DecodedPhase1, PointRgPlan, ResolvedFilterExpr,
    ResolvedSubTarget, RgIoPlan, build_point_block_reader_and_l0, plan_coalesced_blocks,
    plan_point_rg, resolve_time_column,
};
use crate::reader::top_k::{
    SharedTopKP1Plan, TopKHeapEntry, TopKOrderedRg, block_pruned_by_heap,
    concat_and_reorder_top_k_batches, effective_top_k_limit, push_column_top_k,
};
use crate::reader::{
    CetraFileMeta, CetraReader, CoalesceMode, IO_WAVE_MAX_BYTES, IdLookup, MapReadMode,
    P1_WAVE_MAX_RAW_BYTES, PackResolver, Predicate, REMOTE_SINGLE_WAVE_P2_MAX_BYTES, ScanRequest,
    TimeRange, TopKSpec, rg_any_hint_lacks_trigram, rg_has_hint_pruned_external_sub_clause,
    truncate_batch_selection, truncate_batch_selection_tail,
};
use crate::simd::bloom::cetra_bloom_hash;
use crate::types::{FormatSchema, PhysicalType};

#[inline]
fn check_cancel(cancel: Option<&Arc<dyn CancelFlag>>) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    Ok(())
}

/// Maximum compressed byte volume eligible for speculative next-wave `.cetra` lookahead
/// (`32 MiB`, keeping peak double-buffered compressed memory bounded).
pub(crate) const LOOKAHEAD_WAVE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Where the bytes of a pending wave go once fed.
enum Sink {
    /// `staged_cetra`, under the wave's own ranges.
    Cetra,
    /// The pack's staged reader, under pack-relative `rel` ranges (Rule B).
    Pack {
        pack_id: [u8; 16],
        rel: Vec<Range<u64>>,
    },
}

/// One target's pending range read and staging sink.
struct PendingTarget {
    target: IoTarget,
    ranges: Vec<Range<u64>>,
    sink: Sink,
}

/// A multi-target wave the driver must fetch.
struct PendingWire {
    targets: Vec<PendingTarget>,
    prefetch_packs: Vec<PackOpenRequest>,
}

/// What the machine is waiting for. Re-emitted by every `poll` until it is fed.
enum Pending {
    Wire(PendingWire),
    PackOpens(Vec<PackOpenRequest>),
}

impl Pending {
    fn step(&self) -> ScanStep {
        match self {
            Self::Wire(w) => ScanStep::NeedRanges {
                requests: w
                    .targets
                    .iter()
                    .map(|t| TargetRangeRequest {
                        target: t.target,
                        ranges: t.ranges.clone(),
                    })
                    .collect(),
                prefetch_packs: w.prefetch_packs.clone(),
            },
            Self::PackOpens(packs) => ScanStep::NeedPackOpen {
                packs: packs.clone(),
            },
        }
    }
}

/// An embedded pack being opened (Rule A). Its ranges are pack-relative and translated to
/// `.cetra` coordinates on the wire.
struct EmbeddedOpen {
    pack_id: [u8; 16],
    machine: PackOpenMachine,
}

/// One row group's I/O plan, before its first wave.
struct RgOpen {
    rg_idx: usize,
    surviving: Vec<usize>,
    plan: Arc<RgIoPlan>,
}

/// Chunks retained by a substring search, keyed by `(pack_id, chunk_id)`. Same alias as
/// `reader/stream.rs`.
type RetainedChunkMap = HashMap<([u8; 16], u32), Bytes>;

/// A filtered row group after Phase 1: the surviving mini-blocks wait for Phase 2.
struct RgFiltered {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    active: VecDeque<ActiveMiniBlock>,
    p1_cache: Arc<HashMap<(u64, u64), Bytes>>,
    p2_folded: bool,
    deferred_p1: HashSet<usize>,
    p1_l0_end: u64,
    /// The L0 payload region parsed from the Phase 1 wave (`p1_l0_needed`).
    l0_from_p1: Option<Arc<ParsedL0Payload>>,
    p1_l0_needed: bool,
    /// RG-level chunks retained by the Wave-1 substring search.
    retained_chunks: RetainedChunkMap,
}

/// State 5 of a filtered Scan row group: the payload substring search that runs after Wave 1.
/// Everything Wave 1 produced, plus the evaluation in progress.
struct Wave1Followup {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    p1_cache: Arc<HashMap<(u64, u64), Bytes>>,
    p1_reader: BlockCacheReader,
    l0_from_p1: Option<Arc<ParsedL0Payload>>,
    p1_l0_needed: bool,
    p1_l0_end: u64,
    deferred_p1: HashSet<usize>,
    /// One per row group (reference `RetainedPackChunks::default()` in `open_rg_filtered_scan`).
    retained: RetainedPackChunks,
    mode: FollowupMode,
    /// The mini-block in flight (`PerMb`), or the batch of all surviving mini-blocks (`Batched`).
    eval: Option<Box<SubEval>>,
    /// Surviving mini-blocks in `surviving_mbs` order: not yet evaluated (`PerMb`), or not yet
    /// narrowed (`Batched`, consumed by the first entry).
    queue: VecDeque<usize>,
    /// Mini-blocks that survived, and their running row count.
    active: VecDeque<ActiveMiniBlock>,
    active_rows: usize,
}

/// How State 5 evaluates the surviving mini-blocks of a filtered row group (reference dispatch,
/// stream.rs 1168).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowupMode {
    /// `remaining_limit.is_some()` or fewer than two surviving mini-blocks.
    PerMb,
    /// No limit and at least two surviving mini-blocks: one CNF pass over all of them.
    Batched,
}

/// Point mode substring evaluation of the mini-block in flight.
struct PointEval {
    eval: SubEval,
    /// Fresh per mini-block (reference `PointEval` in `stream.rs`).
    retained: RetainedPackChunks,
}

struct ScanRgMultiWaves {
    slots: Vec<Option<ActiveMiniBlock>>,
    last_wave_for_pos: Vec<usize>,
    next_wave_idx: usize,
    waves: VecDeque<Vec<(usize, Bitmap)>>,
}

enum ReadyPayloadStage {
    /// Refs not yet decoded / packs not yet opened / RG wave plan not yet computed.
    Unplanned {
        mbs: Vec<ActiveMiniBlock>,
        refs_decoded: bool,
    },
    /// Staging frames for a SingleWave or one MultiWave sub-wave (re-entrant across `NeedRanges`).
    StagingWave {
        wave_mbs: Vec<ActiveMiniBlock>,
        by_pack: Vec<(u16, Vec<u32>)>,
        more: Option<ScanRgMultiWaves>,
    },
    /// Resolved chunks ready; pops and materializes 1 MB per `step_active` call.
    Yielding {
        resolved: ResolvedChunks,
        mbs: VecDeque<ActiveMiniBlock>,
        more: Option<ScanRgMultiWaves>,
    },
    /// Ready to assemble and stage the next sub-wave from `ScanRgMultiWaves`.
    NextMultiWave(ScanRgMultiWaves),
    Done,
}

enum ActivePhase {
    /// Point mode: evaluate one mini-block at a time.
    Point(VecDeque<usize>),
    /// Unfiltered and filtered scans (non-payload projection, or before lazy payload transition).
    Ready(VecDeque<ActiveMiniBlock>),
    /// Unfiltered and filtered scans with `self.has_payload_proj == true`: RG-wide payload batching.
    ReadyPayload(ReadyPayloadStage),
}

enum ReadyPayloadOut {
    Need,
    Batch { batch: DecodedBatch, first_row: u64 },
    Done,
}

/// An active row group: it yields mini-block batches until exhausted.
struct ActiveRg {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    block_reader: BlockCacheReader,
    l0_parsed: Option<Arc<ParsedL0Payload>>,
    phase: ActivePhase,
    /// The mini-block being materialized (payload waves may need several yields).
    current: Option<ActiveMiniBlock>,
    /// Remaining sub-wave masks of `current` when its payload plan is `MultiWave`.
    multi: Option<VecDeque<Bitmap>>,
    /// RG-level chunks retained by Wave-1 substring search; empty for Point and unfiltered RGs.
    retained_chunks: RetainedChunkMap,
    /// Point mode: chunks retained while evaluating `current` (reference `local_retained`).
    current_retained: Option<RetainedChunkMap>,
    /// `local_retained` of the pending MultiWave mini-block (reference `PendingMbWaves.local_retained`).
    multi_retained: Option<RetainedChunkMap>,
    /// Point mode: the substring evaluation of the next mini-block, kept across `NeedRanges` yields.
    sub_eval: Option<Box<PointEval>>,
}

impl ActiveRg {
    fn new(
        rg_idx: usize,
        plan: Arc<RgIoPlan>,
        block_reader: BlockCacheReader,
        l0_parsed: Option<Arc<ParsedL0Payload>>,
        phase: ActivePhase,
        retained_chunks: RetainedChunkMap,
    ) -> Self {
        Self {
            rg_idx,
            plan,
            block_reader,
            l0_parsed,
            phase,
            current: None,
            multi: None,
            retained_chunks,
            current_retained: None,
            multi_retained: None,
            sub_eval: None,
        }
    }
}

/// One RG planned into a remote cross-RG unfiltered wave.
struct PlannedUnfilteredRg {
    rg_idx: usize,
    surviving: Vec<usize>,
    plan: Arc<RgIoPlan>,
    ranges: Vec<(u64, u64)>,
    dict_cols: Vec<usize>,
    l0_span: Option<(u64, u64)>,
    eligible_pack_prefetch: bool,
}

struct UnfilteredWaveRun {
    rgs: Vec<PlannedUnfilteredRg>,
}

/// One RG planned into a remote cross-RG filtered (`!has_payload_sub`) wave.
struct PlannedFilteredRg {
    rg_idx: usize,
    surviving: Vec<usize>,
    plan: Arc<RgIoPlan>,
    deferred_p1: HashSet<usize>,
    p1_ranges: Vec<(u64, u64)>,
    p1_dict_cols: Vec<usize>,
    p1_l0_end: u64,
    p2_folded: bool,
}

/// One surviving RG from `FilteredWaveRun::Wave1` that still needs a Phase-2 `.cetra` fetch.
struct FilteredWaveP2Item {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    p1_cache: Arc<HashMap<(u64, u64), Bytes>>,
    active: VecDeque<ActiveMiniBlock>,
    retained_chunks: RetainedChunkMap,
    p2_ranges: Vec<(u64, u64)>,
    p2_dict_cols: Vec<usize>,
    p2_l0_key: Option<(u64, u64)>,
}

/// Preserves exact RG ordering when folded (`Ready`) and unfolded (`NeedsP2`) RGs interleave
/// inside a single remote filtered wave.
enum FilteredP2Entry {
    NeedsP2(FilteredWaveP2Item),
    Ready(Box<ActiveRg>),
}

struct UnfilteredRgIo {
    ranges: Vec<(u64, u64)>,
    rg_bytes: u64,
    l0_span: Option<(u64, u64)>,
    dict_cols: Vec<usize>,
    eligible_pack_prefetch: bool,
}

struct FilteredP1RgIo {
    p1_ranges: Vec<(u64, u64)>,
    p1_bytes: u64,
    p1_raw_bytes: u64,
    p1_l0_needed: bool,
    p1_l0_end: u64,
    p1_dict_cols: Vec<usize>,
}

struct FilteredP2Wave {
    entries: Vec<FilteredP2Entry>,
}

enum FilteredWaveRun {
    Wave1(Vec<PlannedFilteredRg>),
    Wave2(FilteredP2Wave),
}

/// One RG planned into a remote cross-RG `Point` wave (`!has_payload_sub && remaining_limit.is_none()`).
struct PlannedPointRg {
    rg_idx: usize,
    surviving: Vec<usize>,
    plan: Arc<RgIoPlan>,
    point_plan: PointRgPlan,
    eligible_pack_prefetch: bool,
}

struct PointWaveRun {
    rgs: Vec<PlannedPointRg>,
}

/// Remote cross-RG Wave-1 staging for `has_payload_sub && remaining_limit.is_none()` when
/// `PreProbe` does not apply on the batched RGs.
struct SubWaveStageRun {
    rgs: Vec<RgOpen>,
    wanted_ranges: Vec<(u64, u64)>,
    eligible_pack_prefetch: bool,
}

enum ScanState {
    LoadLazy,
    NextRg,
    /// State 2: pack short-circuit probe of a surviving row group, before its Wave 1.
    PrePlanPackShortCircuit(Box<PreProbe>),
    RgWave1(Box<RgOpen>),
    /// State 5: payload substring search of a filtered row group (after Wave 1).
    RgWave1Followup(Box<Wave1Followup>),
    RgWave2(Box<RgFiltered>),
    Active(Box<ActiveRg>),
    /// Remote cross-RG unfiltered wave.
    UnfilteredWave(Box<UnfilteredWaveRun>),
    /// Remote cross-RG filtered (`!has_payload_sub`) Wave 1 or Wave 2.
    FilteredWave(Box<FilteredWaveRun>),
    /// Remote cross-RG `Point` wave.
    PointWave(Box<PointWaveRun>),
    /// Remote cross-RG Wave-1 staging for `has_payload_sub`.
    SubWaveStage(Box<SubWaveStageRun>),
    /// `top_k` planning (State 3): the State 2 probe of each candidate row group, then the plan.
    TopKPlan(Box<TopKPlanRun>),
    /// `top_k` Phase 1 (State 8): candidate row groups and the Top-K heap.
    TopKScanRg(Box<TopKRun>),
    /// `top_k` Phase 2 (State 8): the winning rows, taken by a [`TakeRowsMachine`].
    TopKTake(Box<TopKTakeRun>),
    /// The row groups are empty before any I/O (`early_empty` or no candidate row group). The
    /// first poll checks `cancel` like any other state, then the machine is `Done`.
    Empty,
    Done,
    Failed,
}

/// The `(needle, case_insensitive)` disjuncts that can prune a row group (see `pre_probe_disjuncts`).
type Disjuncts = Vec<(Vec<u8>, bool)>;

/// State 2 state: one surviving row group, probed clause by clause (reference
/// `rg_pruned_by_external_packs` with `allow_open_packs`, mod.rs 731-882).
struct PreProbe {
    rg_idx: usize,
    surviving: Vec<usize>,
    /// Index into `resolved_subs` of the clause being probed.
    clause: usize,
    step: ProbeStep,
}

#[derive(Clone, Copy)]
enum ProbeStep {
    /// Classify the clause's targets (mod.rs 751-783).
    Analyse,
    /// Open all external packs referenced by this RG (`may_ref_pack`).
    OpenPacks,
    /// Check disjunct `disj` against pack `pack` (disjunct-major, mod.rs 801-812).
    Check { disj: usize, pack: usize },
}

enum PackOpenBatchOut {
    Ready,
    Need,
    Missing([u8; 16]),
}

/// Where [`ScanMachine::run_pre_probe`] stopped.
enum ProbeOut {
    /// Waiting for bytes or a pack open. The caller keeps the probe and re-enters it.
    Need,
    /// A clause prunes the row group with the staged packs (no further I/O).
    Pruned,
    /// No clause prunes the row group. The caller runs the row group's final cached check.
    Unpruned,
    /// A pack of the file is missing (`MissingPack`): the reference's `rg_pruned_by_external_packs`
    /// returns `false` here, so the row group goes straight to its Wave-1 plan.
    MissingPack,
}

/// `top_k` planning state: the row groups of `rg_order` are probed by State 2 in order, and the
/// ones the probe keeps are planned as candidates.
struct TopKPlanRun {
    /// Row groups not yet looked at, in `rg_order`.
    rgs: VecDeque<usize>,
    /// Row groups the probe did not prune, in `rg_order`.
    kept: Vec<usize>,
    /// The State 2 probe of the row group in flight.
    probe: Option<Box<PreProbe>>,
}

/// `top_k` Phase 1 state: the candidates in bound order, their Phase-1 plans and the heap.
struct TopKRun {
    spec: TopKSpec,
    effective_k: usize,
    candidates: Vec<TopKOrderedRg>,
    plans: Vec<Arc<RgIoPlan>>,
    /// The shared Phase-1 wave, if it applies (fetched once, before the first candidate).
    shared: Option<SharedTopKP1Plan>,
    shared_cache: Option<Arc<HashMap<(u64, u64), Bytes>>>,
    /// Index of the next candidate to prepare.
    next: usize,
    /// `true` while candidate `next - 1` is prepared (pruned, staged cleared) and waits for its wave.
    cur: bool,
    /// State 5 of the candidate in flight, for a request with substrings.
    followup: Option<Box<Wave1Followup>>,
    heap: BinaryHeap<TopKHeapEntry>,
    null_rows: BinaryHeap<u64>,
}

/// `top_k` Phase 2 state: the taken rows, reordered into `ordered_rows` at the end.
struct TopKTakeRun {
    take: Box<TakeRowsMachine>,
    taken: Vec<DecodedBatch>,
    ordered_rows: Vec<u64>,
    sorted_rows: Vec<u64>,
    already_in_order: bool,
    /// Budget size before any take batch, rolled back to on every error.
    res_before: Option<usize>,
}

impl ScanState {
    fn name(&self) -> &'static str {
        match self {
            Self::LoadLazy => "LoadLazy",
            Self::NextRg => "NextRg",
            Self::PrePlanPackShortCircuit(_) => "PrePlanPackShortCircuit",
            Self::RgWave1(_) => "RgWave1",
            Self::RgWave1Followup(_) => "RgWave1Followup",
            Self::RgWave2(_) => "RgWave2",
            Self::Active(_) => "Active",
            Self::UnfilteredWave(_) => "UnfilteredWave",
            Self::FilteredWave(_) => "FilteredWave",
            Self::PointWave(_) => "PointWave",
            Self::SubWaveStage(_) => "SubWaveStage",
            Self::TopKPlan(_) => "TopKPlan",
            Self::TopKScanRg(_) => "TopKScanRg",
            Self::TopKTake(_) => "TopKTake",
            Self::Empty => "Empty",
            Self::Done => "Done",
            Self::Failed => "Failed",
        }
    }
}

/// What the substring engine needs from its caller (reference `eval_phase1_mb`'s arguments).
struct SubCtx<'a> {
    rg_idx: usize,
    read_block: &'a BlockCacheReader,
    l0_local: Option<&'a ParsedL0Payload>,
    retained: &'a RetainedPackChunks,
    /// Batched mode only (reference `eval_phase1_mbs_batched_payload`): the CR01 branch (5b) is
    /// taken. Per-MB and Point evaluation never take it (reference `eval_phase1_mb` has no CR01).
    cr01_allowed: bool,
    /// Projected payload columns (reference `proj_payload_cols`). The top_k Phase 1 passes an
    /// empty list (reference top_k.rs 1506), so `any_projected` is false there.
    proj_payload_cols: &'a [usize],
}

/// CNF substring evaluation over `active`, resumable across I/O yields (reference
/// `eval_phase1_mb` clause loop and `eval_phase1_mbs_batched_payload`, one engine for both).
struct SubEval {
    /// `(mb_idx, running mask, decoded Phase 1 columns)`; masks narrow clause by clause.
    active: Vec<ActiveMiniBlock>,
    /// Index into `resolved_subs` of the clause being evaluated (reference `ci`).
    clause: usize,
    cs: Option<ClauseState>,
}

struct ClauseState {
    /// Index into `resolved_subs` of this clause (reference `ci`).
    clause: usize,
    /// One per `active` position.
    clause_matched: Vec<Bitmap>,
    remaining: Vec<Bitmap>,
    /// Index into `group_payload_or_disjuncts` of the clause.
    group: usize,
    gs: GroupState,
}

enum GroupState {
    /// Nothing done for this group. Re-runnable: it mutates nothing before it yields.
    Fresh,
    /// 5b hoist: the single pack is open and its CR01 pack plan is being driven.
    Cr01Plan(Box<Cr01PlanState>),
    /// The target loop of the group (5b per CR01 target, 5c classification per other target), then
    /// the search inputs. Resumes where it yielded.
    Cr01Targets(Box<Cr01TargetsState>),
    /// The pack search of the group is in progress.
    Search(Box<GroupSearch>),
    /// 5a: the inline fast path probe and stepper of the group (reference eval.rs 666-738).
    Inline(Box<InlineState>),
    /// The `col_inline_ok` map is known; the CR01 hoist (5b) and the target loop come next.
    Hoist(HashMap<usize, bool>),
}

struct Cr01PlanState {
    pack_id: [u8; 16],
    needle: Vec<u8>,
    case_insensitive: bool,
    stepper: Cr01PackPlanStepper,
    /// The group's `col_inline_ok` (see `InlineState`), carried to the target loop.
    inline_ok: HashMap<usize, bool>,
}

/// 5a state of one payload group: the pack probe, then the inline stepper.
enum InlineState {
    /// Probing the packs in `pack_ids` order from `pack_pos` (reference `compute_inline_fast_path_meta`).
    Probe { pack_pos: usize },
    /// The inline tasks are driven by `stepper`; `inline_ok` is the group's `col_inline_ok`.
    Step {
        stepper: Box<InlineFastPathStepper>,
        inline_ok: HashMap<usize, bool>,
    },
}

/// Whether a 5a step goes on to the hoist, ends the group, or waits for a wave.
enum InlineFlow {
    Next(GroupState),
    Skip,
    Need(Box<InlineState>),
}

/// The target loop state of one payload group (reference eval.rs 787-846), kept across waves.
struct Cr01TargetsState {
    /// The hoisted CR01 pack plan and its pack. `None` when the group is not eligible or its pack
    /// is missing: every target then goes to 5c.
    cr01: Option<([u8; 16], Arc<Cr01PackPlan>)>,
    /// The group's `col_inline_ok`: targets decided by 5a skip the CR01 and 5c classification.
    inline_ok: HashMap<usize, bool>,
    /// Next `group.targets` index to classify.
    idx: usize,
    /// `(position in active, group.targets index)` of every search pair (reference `batch_pairs`).
    batch_pairs: Vec<(usize, usize)>,
    /// `(position, group.targets index, mb row count, block)` of every undecoded 5c column.
    missing: Vec<(usize, usize, usize, BlockEntry)>,
    /// The CR01 column evaluation of `group.targets[idx]` in flight.
    current: Option<Box<Cr01ColEvalStepper>>,
}

impl Cr01TargetsState {
    fn new(cr01: Option<([u8; 16], Arc<Cr01PackPlan>)>, inline_ok: HashMap<usize, bool>) -> Self {
        Self {
            cr01,
            inline_ok,
            idx: 0,
            batch_pairs: Vec::new(),
            missing: Vec::new(),
            current: None,
        }
    }
}

/// Whether a group state step yields (`Need`, `gs` is stored and resumed) or goes on (`Next`).
enum Flow {
    Next(GroupState),
    Need(GroupState),
}

struct GroupSearch {
    /// `(position in active, phys_col)` per search input, parallel to the batch inputs.
    entries: Vec<(usize, usize)>,
    /// Nested columns: item <-> top-row mapping per `(position, phys_col)`.
    anc_by_pair: HashMap<(usize, usize), AncestorChainMap>,
    batch: SubstringBatch,
}

/// Result of [`ScanMachine::group_run`].
enum GroupRun {
    /// A wave is pending; the group resumes from the stored state on re-entry.
    Need(GroupState),
    /// Nothing to search for this group.
    Skip,
    Search(Box<GroupSearch>),
}

enum SubOut {
    Need,
    Done,
}

/// `eval_payload_refs_substring_batch` as a resumable stage (reference `payload.rs`
/// 3521-3730). One search input is one `(refs, item mask)` pair.
struct SubstringBatch {
    needle: Vec<u8>,
    case_insensitive: bool,
    /// Pass `Some((pack_id, retained))` to the pack stepper (`any_projected`).
    retain: bool,
    refs: Vec<Arc<FlatPayloadRefs>>,
    /// Pass-1 inline hits; pack and L0 hits are OR-ed in. Sized `refs[m].len()`.
    results: Vec<Bitmap>,
    active_chunk_rows: Vec<Arc<Vec<usize>>>,
    /// External pack indexes, ascending (pruned in-place during `PacksInit` / `PacksTrigram`).
    pack_idxs: Vec<u16>,
    has_l0: bool,
    /// Lockstep multi-pack steppers (`BatchStage::PacksLockstep`, disjoint rows per pack).
    steppers: Vec<([u8; 16], Option<PackRowSearchStepper>)>,
    stage: BatchStage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchStage {
    /// Hint-prune `pack_idxs` and batch-open surviving packs for lockstep evaluation.
    PacksInit,
    /// Lockstep: batch-stage TS03 for surviving packs, filter out short-circuited packs,
    /// and construct `steppers`.
    PacksTrigram,
    /// Lockstep: advance all surviving `PackRowSearchStepper`s in concurrent multi-target waves.
    PacksLockstep,
    L0,
    Done,
}

/// The outcome of [`ScanMachine::next_active_mb`].
enum NextMb {
    Mb(ActiveMiniBlock, Option<RetainedChunkMap>),
    None,
    Need,
}

/// Result of one state step: `Need` means `pending` was set, `Batch` is a yield.
enum Emit {
    Need,
    Batch { batch: DecodedBatch, first_row: u64 },
}

/// Result of one payload step for the current mini-block.
enum PayloadOut {
    Need,
    Batch { batch: DecodedBatch, first_row: u64 },
    Empty,
}

impl SubEval {
    fn new(active: Vec<ActiveMiniBlock>) -> Self {
        Self {
            active,
            clause: 0,
            cs: None,
        }
    }
}

impl SubstringBatch {
    /// Pass 1 over the inline rows, then the stage that the pack and L0 hits need (reference
    /// `eval_payload_refs_substring_batch`, payload.rs 3521-3630). Pure.
    fn new(
        inputs: &[(Arc<FlatPayloadRefs>, Bitmap)],
        needle: &[u8],
        case_insensitive: bool,
        retain: bool,
    ) -> Self {
        let refs: Vec<Arc<FlatPayloadRefs>> = inputs.iter().map(|(r, _)| Arc::clone(r)).collect();
        let mut out = Self {
            needle: needle.to_vec(),
            case_insensitive,
            retain,
            refs,
            results: Vec::new(),
            active_chunk_rows: Vec::new(),
            pack_idxs: Vec::new(),
            has_l0: false,
            steppers: Vec::new(),
            stage: BatchStage::Done,
        };
        let zero_results = |refs: &[Arc<FlatPayloadRefs>]| -> Vec<Bitmap> {
            refs.iter().map(|r| Bitmap::new_zeroed(r.len())).collect()
        };
        if inputs.is_empty() || inputs.iter().all(|(_, mask)| mask.all_zeros()) {
            out.results = zero_results(&out.refs);
            return out;
        }
        if needle.is_empty() {
            out.results = zero_results(&out.refs);
            for (m, (refs, mask)) in inputs.iter().enumerate() {
                for i in mask.iter_ones() {
                    if i < refs.len() && refs.row_kind(i) != FLAT_REF_NULL {
                        let _ = out.results[m].set(i, true);
                    }
                }
            }
            return out;
        }
        let mut matcher: Option<NeedleMatcher> = None;
        let mut packs: BTreeSet<u16> = BTreeSet::new();
        for (refs, mask) in inputs {
            let (bm, chunk_rows, ext_packs, mb_has_l0) =
                scan_mb_pass1(refs, mask, needle, case_insensitive, &mut matcher);
            out.results.push(bm);
            out.active_chunk_rows.push(Arc::new(chunk_rows));
            packs.extend(ext_packs);
            out.has_l0 |= mb_has_l0;
        }
        out.pack_idxs = packs.into_iter().collect();
        out.stage = if !out.pack_idxs.is_empty() {
            BatchStage::PacksInit
        } else if out.has_l0 {
            BatchStage::L0
        } else {
            BatchStage::Done
        };
        out
    }
}

/// The spans of `spans` that have at least one byte missing from `staged`.
///
/// A span with several missing pieces is requested whole (cutting around bytes staged earlier
/// would split one GET into several). A span with exactly one missing piece requests only that
/// uncovered piece, so bytes already in the retained tail or an earlier wave are not downloaded
/// a second time (matching `TailCachedReader` and `TakeRowsMachine::cetra_need`).
fn spans_with_missing_bytes(
    staged: &StagedRangeReader,
    spans: &[Range<u64>],
) -> Result<Vec<Range<u64>>, FormatError> {
    let mut wanted = Vec::with_capacity(spans.len());
    for span in spans {
        let missing = staged.missing_subranges(std::slice::from_ref(span))?;
        match missing.as_slice() {
            [] => {}
            [single] => wanted.push(single.clone()),
            _ => wanted.push(span.clone()),
        }
    }
    Ok(wanted)
}

type Cr01PlanCacheKey = ([u8; 16], Vec<u8>, bool);

/// Pure-sync state machine executing a [`ScanRequest`] against an opened [`CetraFileMeta`].
///
/// Manual `Debug` prints the state and counts only, never predicates, lookup values or payload.
pub struct ScanMachine {
    meta: Arc<CetraFileMeta>,
    is_remote: bool,
    include_row_ids: bool,
    staged_cetra: Arc<StagedRangeReader>,
    staged_packs: Arc<StagedPackResolver>,
    inner: Arc<CetraReader>,
    embedded_open: Option<EmbeddedOpen>,
    proj_schema: Arc<FormatSchema>,
    proj_indices: Vec<usize>,
    projected_structs: Arc<HashMap<usize, crate::reader::meta::ProjectedStructNode>>,
    /// Shared so a Point or `Wave1` path can hold it while it takes `&mut self`.
    proj_payload_cols: Arc<[usize]>,
    has_payload_proj: bool,
    map_proj_by_col: Arc<HashMap<usize, MapReadMode>>,
    time_col_idx: Option<usize>,
    time_range: TimeRange,
    resolved_lookups: Vec<(usize, IdLookup)>,
    resolved_preds: Vec<(usize, Predicate)>,
    resolved_filter_exprs: Vec<ResolvedFilterExpr>,
    lookup_hashes: Vec<(usize, Vec<u64>)>,
    bloom_cols: Vec<usize>,
    preload_dict_cols: Vec<usize>,
    has_filters: bool,
    /// Payload substring clauses, one `Vec` per `ScanRequest::substrings` clause.
    resolved_subs: Arc<Vec<Vec<ResolvedSubTarget>>>,
    /// Phys cols of substring targets with a trigram index (the reference `sub_cols_with_trigram`).
    sub_cols_with_trigram: Vec<usize>,
    /// Per-clause, per-target dictionary bitmaps; set in `LoadLazy` and refreshed after waves.
    dict_sub_bitmaps: Vec<Vec<Option<Bitmap>>>,
    /// Whether a substring target is an `ExternalPayload` column (reference `has_payload_sub`).
    has_payload_sub: bool,
    mode: CoalesceMode,
    desc_limit: bool,
    remaining_limit: Option<usize>,
    read_threads: usize,
    executor: Option<Arc<dyn TaskExecutor>>,
    rg_order: VecDeque<usize>,
    /// Active row groups already fetched by a remote cross-RG wave, waiting to yield batches
    /// one mini-block at a time in exact RG order.
    queued_active_rgs: VecDeque<ActiveRg>,
    /// Remaining `<= IO_WAVE_MAX_BYTES` Phase-2 sub-waves of a remote filtered cross-RG wave.
    pending_p2_waves: VecDeque<FilteredP2Wave>,
    /// Pre-staged Wave-1 row groups for a remote `has_payload_sub` cross-RG wave; while
    /// non-empty, `step_next_rg` pops from here WITHOUT calling `staged_cetra.clear_staged()`.
    queued_sub_wave: VecDeque<RgOpen>,
    pending: Option<Pending>,
    state: ScanState,
    /// `top_k` spec and the effective `k` (`req.limit` capped by the spec, then by the row count).
    top_k: Option<TopKSpec>,
    effective_top_k: usize,
    /// The request's field paths and map projections, for the Phase-2 take request.
    field_paths: HashMap<String, Vec<String>>,
    map_projections: HashMap<String, MapReadMode>,
    /// Budget size to shrink back to when a failed feed moves the machine to `Failed`.
    rollback_budget_to: Option<usize>,
    /// Pack-wide CR01 plans cached across RGs, keyed by `(pack_id, needle, case_insensitive)`.
    /// Caches `None` too so non-probeable needles fall back immediately on subsequent RGs.
    /// NEVER printed in `Debug` (keys contain search needle bytes).
    cr01_plan_cache: HashMap<Cr01PlanCacheKey, Option<Arc<Cr01PackPlan>>>,
    #[cfg(all(test, feature = "write"))]
    cr01_plan_runs: usize,
}

impl fmt::Debug for ScanMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanMachine")
            .field("state", &self.state.name())
            .field(
                "remaining_rgs",
                &(self.rg_order.len() + self.queued_rgs_len()),
            )
            .field("remaining_limit", &self.remaining_limit)
            .field("mode", &self.mode)
            .field("awaiting", &self.pending.is_some())
            .field("cr01_cache_len", &self.cr01_plan_cache.len())
            .finish()
    }
}

/// Converts `(offset, len)` lazy entries into `(start, end)` byte ranges.
fn lazy_span(offset: u64, len: u32) -> Result<(u64, u64), FormatError> {
    let end = offset
        .checked_add(u64::from(len))
        .ok_or(FormatError::BoundsExceeded {
            reason: "lazy index end offset overflow",
        })?;
    Ok((offset, end))
}

/// Block `(start, end)` of a stored mini-block (header included), `None` for `stored_len == 0`.
fn block_span(
    offset: u64,
    stored_len: u32,
    reason: &'static str,
) -> Result<Option<(u64, u64)>, FormatError> {
    if stored_len == 0 {
        return Ok(None);
    }
    let total = (BLOCK_FRAME_HEADER_LEN as u64)
        .checked_add(u64::from(stored_len))
        .ok_or(FormatError::BoundsExceeded { reason })?;
    let end = offset
        .checked_add(total)
        .ok_or(FormatError::BoundsExceeded { reason })?;
    Ok(Some((offset, end)))
}

/// Row IDs of the active rows of `batch`, computed after truncation.
fn row_ids_of(batch: &DecodedBatch, first_row: u64) -> Vec<u64> {
    match batch.selection() {
        Selection::All => (0..batch.raw_len()).map(|r| first_row + r as u64).collect(),
        Selection::Mask(bm) => bm.iter_ones().map(|r| first_row + r as u64).collect(),
        Selection::Indices(idxs) => idxs.iter().map(|&r| first_row + u64::from(r)).collect(),
    }
}

/// `by_pack` in the order `resolve_rg_payload_chunks` builds it: external packs, then L0.
fn by_pack_of(ext: BTreeMap<u16, BTreeSet<u32>>, l0: BTreeSet<u32>) -> Vec<(u16, Vec<u32>)> {
    let mut out: Vec<(u16, Vec<u32>)> = ext
        .into_iter()
        .map(|(pidx, cids)| (pidx, cids.into_iter().collect()))
        .collect();
    if !l0.is_empty() {
        out.push((L0_LOCAL_PACK_IDX, l0.into_iter().collect()));
    }
    out
}

fn push_dedup_ranges(
    dst: &mut Vec<(u64, u64)>,
    seen: &mut HashSet<(u64, u64)>,
    src: &[(u64, u64)],
) {
    for &r in src {
        if seen.insert(r) {
            dst.push(r);
        }
    }
}

fn push_dedup_cols(dst: &mut Vec<usize>, seen: &mut HashSet<usize>, src: &[usize]) {
    for &c in src {
        if seen.insert(c) {
            dst.push(c);
        }
    }
}

impl ScanMachine {
    fn pack_coalesce_mode(&self) -> PackCoalesceMode {
        if self.mode == CoalesceMode::Point {
            PackCoalesceMode::Point
        } else {
            PackCoalesceMode::Scan
        }
    }

    /// Validates `req` and builds the machine. Mirrors `CetraScanIter`'s constructor: the same
    /// projection, predicate, filter and time validation, `early_empty`, `desc_limit`, and
    /// `CoalesceMode::Auto` resolution.
    pub fn new(
        meta: Arc<CetraFileMeta>,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
        req: ScanRequest,
        include_row_ids: bool,
    ) -> Result<Self, FormatError> {
        let staged_cetra = Arc::new(StagedRangeReader::new(
            meta.file_len,
            is_remote,
            retained_tail,
        )?);
        let staged_packs = Arc::new(StagedPackResolver::new());
        let staged_dyn: Arc<dyn RangeReader> = staged_cetra.clone();
        let packs_dyn: Arc<dyn PackResolver> = staged_packs.clone();
        let inner = Arc::new(CetraReader::open_with_shared_meta_staged(
            staged_dyn,
            Arc::clone(&meta),
            Some(packs_dyn),
            staged_cetra.retained_tail_start(),
            true,
        )?);

        let schema = &meta.schema_meta.schema;
        let num_logical = schema.len();
        let proj_indices: Vec<usize> = match &req.projection {
            Some(v) => {
                for &idx in v {
                    if idx >= num_logical {
                        return Err(FormatError::SchemaMismatch {
                            reason: "projection column index out of bounds",
                        });
                    }
                }
                v.clone()
            }
            None => (0..num_logical).collect(),
        };
        let (proj_schema_val, projected_structs_val) =
            meta.resolve_field_paths_and_proj_schema(&proj_indices, &req.field_paths)?;
        let proj_schema = Arc::new(proj_schema_val);
        let projected_structs = Arc::new(projected_structs_val);

        let time_col_idx = resolve_time_column(schema, &req.time_range)?;

        if let Some(spec) = req.top_k {
            inner.validate_top_k_spec(spec)?;
        }
        let effective_top_k = req.top_k.map_or(0, |spec| {
            effective_top_k_limit(&req, spec)
                .min(usize::try_from(meta.postscript.row_count).unwrap_or(usize::MAX))
        });
        let mut early_empty =
            req.time_range.is_empty() || meta.postscript.row_count == 0 || req.limit == Some(0);
        if req.top_k.is_some_and(|spec| spec.limit == 0) {
            early_empty = true;
        }

        let field_paths = req.field_paths.clone();
        let map_projections_req = req.map_projections.clone();
        let mut resolved_lookups = Vec::with_capacity(req.id_lookups.len());
        for lk in req.id_lookups {
            let cidx = schema
                .index_of(&lk.column)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "id_lookup column not found in schema",
                })?;
            if !is_supported_id_lookup_type(&schema.fields()[cidx].data_type)
                || meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "id_lookup on unsupported column data type or ExternalPayload column",
                });
            }
            if lk.values.is_empty() {
                early_empty = true;
            }
            resolved_lookups.push((cidx, lk));
        }

        let mut resolved_preds = Vec::with_capacity(req.predicates.len());
        for pred in req.predicates {
            let cidx = schema
                .index_of(&pred.column)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "predicate column not found in schema",
                })?;
            if pred.map_key.is_some() && !schema.fields()[cidx].data_type.is_map_utf8() {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_key predicate on non-Map<Utf8, Utf8, nullable> column",
                });
            }
            if meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload
                && !matches!(
                    pred.pred,
                    crate::codec::ZonePred::IsNull | crate::codec::ZonePred::IsNotNull
                )
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "value predicate not supported on ExternalPayload column",
                });
            }
            if is_always_false_pred(&pred.pred) {
                early_empty = true;
            }
            resolved_preds.push((cidx, pred));
        }

        let mut resolved_filter_exprs = Vec::with_capacity(req.filter_exprs.len());
        for expr in &req.filter_exprs {
            resolved_filter_exprs.push(inner.resolve_filter_expr(expr)?);
        }

        let mut resolved_subs: Vec<Vec<ResolvedSubTarget>> =
            Vec::with_capacity(req.substrings.len());
        for clause in req.substrings {
            if clause.is_empty() {
                early_empty = true;
            }
            let mut targets = Vec::with_capacity(clause.len());
            for sq in clause {
                let rfp =
                    meta.resolve_field_path(&sq.column)?
                        .ok_or(FormatError::SchemaMismatch {
                            reason: "substring query column not found in schema",
                        })?;
                if rfp.leaf_type != PhysicalType::Utf8 {
                    return Err(FormatError::SchemaMismatch {
                        reason: "substring query on non-Utf8 column",
                    });
                }
                targets.push(ResolvedSubTarget {
                    phys_col: rfp.phys_col_id,
                    ancestor_headers: rfp.ancestor_headers,
                    is_varlen_child: rfp.is_varlen_child,
                    query: sq,
                });
            }
            resolved_subs.push(targets);
        }
        let sub_cols_with_trigram: Vec<usize> = {
            let mut cols: Vec<usize> = resolved_subs
                .iter()
                .flatten()
                .map(|t| t.phys_col)
                .filter(|&c| (meta.col_dir[c].col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0)
                .collect();
            cols.sort_unstable();
            cols.dedup();
            cols
        };
        let has_payload_sub = resolved_subs
            .iter()
            .flatten()
            .any(|t| meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload);

        let mut map_proj_by_col: HashMap<usize, MapReadMode> = HashMap::new();
        for (col_name, mode) in map_projections_req.clone() {
            let cidx = schema
                .index_of(&col_name)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "map_projections column not found in schema",
                })?;
            if !schema.fields()[cidx].data_type.is_map_utf8() {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_projections specified for non-Map<Utf8, Utf8, nullable> column",
                });
            }
            match mode {
                MapReadMode::Full => {}
                MapReadMode::KeysOnly => {
                    map_proj_by_col.insert(cidx, MapReadMode::KeysOnly);
                }
                MapReadMode::Keys(mut keys) => {
                    keys.sort_unstable();
                    keys.dedup();
                    map_proj_by_col.insert(cidx, MapReadMode::Keys(keys));
                }
            }
        }

        let proj_payload_cols = meta.collect_proj_payload_cols(&proj_indices, &projected_structs);
        let has_payload_proj = !proj_payload_cols.is_empty();

        let lookup_hashes: Vec<(usize, Vec<u64>)> = resolved_lookups
            .iter()
            .map(|(cidx, lk)| {
                let hashes = lk.values.iter().map(|v| cetra_bloom_hash(v)).collect();
                (*cidx, hashes)
            })
            .collect();

        let pred_refs: Vec<(usize, &Predicate)> =
            resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let mut rg_vec = inner.candidate_rg_range(
            time_col_idx,
            &req.time_range,
            &pred_refs,
            &resolved_filter_exprs,
        );
        if let Some(allowed_rgs) = req.rg_indices {
            let allowed: HashSet<usize> = allowed_rgs.into_iter().collect();
            rg_vec.retain(|rg_idx| allowed.contains(rg_idx));
        }
        let can_reverse_early_stop =
            req.sort_desc_hint && req.limit.is_some() && inner.is_sort_col0_mb_monotonic();
        let desc_limit = can_reverse_early_stop;
        let remaining_limit =
            if req.top_k.is_none() && req.sort_desc_hint && !can_reverse_early_stop {
                None
            } else {
                req.limit
            };
        if desc_limit {
            rg_vec.reverse();
        }
        let done = early_empty || rg_vec.is_empty();

        let mode = match req.coalesce_mode {
            CoalesceMode::Auto => {
                if !resolved_lookups.is_empty() && is_remote {
                    CoalesceMode::Point
                } else {
                    CoalesceMode::Scan
                }
            }
            other => other,
        };

        let bloom_cols: Vec<usize> = lookup_hashes.iter().map(|&(cidx, _)| cidx).collect();

        let mut preload_dict_cols = Vec::new();
        if let Some(tc) = time_col_idx {
            preload_dict_cols.push(tc);
        }
        for (cidx, _) in &resolved_lookups {
            preload_dict_cols.push(*cidx);
        }
        for (cidx, pred) in &resolved_preds {
            preload_dict_cols.push(*cidx);
            if let Some(key) = &pred.map_key
                && let Some((sub_pidx, _)) = inner.find_shredded_subcol(*cidx, key)
            {
                preload_dict_cols.push(sub_pidx);
            }
        }
        for expr in &resolved_filter_exprs {
            inner.collect_filter_expr_dict_cols(expr, &mut preload_dict_cols);
        }
        for t in resolved_subs.iter().flatten() {
            preload_dict_cols.push(t.phys_col);
        }

        let has_filters = time_col_idx.is_some()
            || !resolved_lookups.is_empty()
            || !resolved_preds.is_empty()
            || !resolved_filter_exprs.is_empty()
            || !resolved_subs.is_empty();

        let state = if done {
            ScanState::Empty
        } else {
            ScanState::LoadLazy
        };

        Ok(Self {
            meta,
            is_remote,
            include_row_ids,
            staged_cetra,
            staged_packs,
            inner,
            embedded_open: None,
            proj_schema,
            proj_indices,
            projected_structs,
            proj_payload_cols: proj_payload_cols.into(),
            has_payload_proj,
            map_proj_by_col: Arc::new(map_proj_by_col),
            time_col_idx,
            time_range: req.time_range,
            resolved_lookups,
            resolved_preds,
            resolved_filter_exprs,
            lookup_hashes,
            bloom_cols,
            preload_dict_cols,
            has_filters,
            resolved_subs: Arc::new(resolved_subs),
            sub_cols_with_trigram,
            dict_sub_bitmaps: Vec::new(),
            has_payload_sub,
            mode,
            desc_limit,
            remaining_limit,
            read_threads: if cfg!(target_arch = "wasm32") {
                1
            } else {
                req.read_threads.clamp(1, MAX_PARALLEL_THREADS)
            },
            executor: req.executor,
            rg_order: rg_vec.into(),
            queued_active_rgs: VecDeque::new(),
            pending_p2_waves: VecDeque::new(),
            queued_sub_wave: VecDeque::new(),
            pending: None,
            state,
            top_k: req.top_k,
            effective_top_k,
            field_paths,
            map_projections: map_projections_req,
            rollback_budget_to: None,
            cr01_plan_cache: HashMap::new(),
            #[cfg(all(test, feature = "write"))]
            cr01_plan_runs: 0,
        })
    }

    #[cfg(all(test, feature = "write"))]
    pub(super) fn cr01_plan_runs(&self) -> usize {
        self.cr01_plan_runs
    }

    #[cfg(all(test, feature = "write"))]
    pub(super) fn cr01_cached_is_none(
        &self,
        pack_id: [u8; 16],
        needle: &[u8],
        case_insensitive: bool,
    ) -> bool {
        matches!(
            self.cr01_plan_cache
                .get(&(pack_id, needle.to_vec(), case_insensitive)),
            Some(None)
        )
    }

    /// The projected schema of the batches this machine yields.
    pub fn proj_schema(&self) -> &Arc<FormatSchema> {
        &self.proj_schema
    }

    /// Opened file metadata (used by async drivers for 1:1 pack trailer hints and `'static`
    /// speculative pack-open futures).
    pub(crate) fn meta(&self) -> &Arc<CetraFileMeta> {
        &self.meta
    }

    /// Returns `true` while the machine is actively streaming batches/packs for a fetched wave
    /// (`ScanState::Active(_)`), so `AsyncCetraScanStream` keeps Wave `N+1` lookahead alive
    /// across embedded-pack `.cetra` reads during Wave `N`.
    pub(crate) fn is_active(&self) -> bool {
        matches!(self.state, ScanState::Active(_))
    }

    /// Pure read-only lookahead hint for `AsyncCetraScanStream`: when remote, unbounded,
    /// non-`top_k`, non-`Point`, non-`has_payload_sub`, currently in `ScanState::Active` with no
    /// `pending_p2_waves` and at least one RG remaining in `self.rg_order`, returns the exact
    /// coalesced `.cetra` ranges the next wave will request (when total `<= LOOKAHEAD_WAVE_MAX_BYTES`
    /// and non-empty). Never mutates scan state or performs I/O; may hydrate 0-I/O inline lazy
    /// dictionaries into the inner cache.
    pub(crate) fn peek_next_wave_ranges(&self) -> Option<Vec<Range<u64>>> {
        self.peek_next_wave_ranges_capped(LOOKAHEAD_WAVE_MAX_BYTES)
    }

    /// Test-only variant of [`Self::peek_next_wave_ranges`] with an explicit byte cap so tests
    /// can exercise the lookahead cap without allocating `> 32 MiB` of incompressible data.
    #[cfg(test)]
    pub(crate) fn peek_next_wave_ranges_with_cap(&self, max_bytes: u64) -> Option<Vec<Range<u64>>> {
        self.peek_next_wave_ranges_capped(max_bytes)
    }

    fn peek_next_wave_ranges_capped(&self, max_bytes: u64) -> Option<Vec<Range<u64>>> {
        if !(self.is_remote
            && self.remaining_limit.is_none()
            && self.top_k.is_none()
            && self.mode != CoalesceMode::Point
            && !self.has_payload_sub
            && matches!(self.state, ScanState::Active(_))
            && self.pending_p2_waves.is_empty()
            && !self.rg_order.is_empty())
        {
            return None;
        }

        let mut wanted = Vec::new();
        let mut seen_ranges = HashSet::new();
        let mut wave_dicts = Vec::new();
        let mut seen_dicts = HashSet::new();

        if !self.has_filters {
            let (_, planned) = self.plan_unfiltered_wave_from(&self.rg_order, None).ok()?;
            if planned.is_empty() {
                return None;
            }
            for rg in &planned {
                push_dedup_ranges(&mut wanted, &mut seen_ranges, &rg.ranges);
                push_dedup_cols(&mut wave_dicts, &mut seen_dicts, &rg.dict_cols);
            }
        } else {
            let (_, planned) = self.plan_filtered_wave_from(&self.rg_order).ok()?;
            if planned.is_empty() {
                return None;
            }
            for rg in &planned {
                push_dedup_ranges(&mut wanted, &mut seen_ranges, &rg.p1_ranges);
                push_dedup_cols(&mut wave_dicts, &mut seen_dicts, &rg.p1_dict_cols);
            }
        }

        let lazy = self.lazy_wave_ranges(&[], &[], &wave_dicts).ok()?;
        wanted.extend(lazy);
        if wanted.is_empty() {
            return None;
        }

        let (coalesced, _) = plan_coalesced_blocks(
            &wanted,
            self.is_remote,
            self.staged_cetra.retained_tail_start(),
        )
        .ok()?;
        let mut wire_ranges = Vec::with_capacity(coalesced.len());
        for span in &coalesced {
            let missing = self
                .staged_cetra
                .missing_subranges_against_tail_only(std::slice::from_ref(span))
                .ok()?;
            match missing.as_slice() {
                [] => {}
                [single] => wire_ranges.push(single.clone()),
                _ => wire_ranges.push(span.clone()),
            }
        }
        if wire_ranges.is_empty() {
            return None;
        }
        let total_bytes: u64 = wire_ranges
            .iter()
            .map(|r| r.end.saturating_sub(r.start))
            .sum();
        if total_bytes > max_bytes {
            return None;
        }
        Some(wire_ranges)
    }

    fn queued_rgs_len(&self) -> usize {
        let state_extra = match &self.state {
            ScanState::UnfilteredWave(w) => w.rgs.len().saturating_sub(1),
            ScanState::FilteredWave(w) => match &**w {
                FilteredWaveRun::Wave1(rgs) => rgs.len().saturating_sub(1),
                FilteredWaveRun::Wave2(p2) => p2.entries.len().saturating_sub(1),
            },
            ScanState::PointWave(w) => w.rgs.len().saturating_sub(1),
            ScanState::SubWaveStage(w) => w.rgs.len().saturating_sub(1),
            _ => 0,
        };
        let p2_queued: usize = self.pending_p2_waves.iter().map(|w| w.entries.len()).sum();
        self.queued_active_rgs.len() + self.queued_sub_wave.len() + p2_queued + state_extra
    }

    /// Advances the machine. Returns the next step; a batch is the only step that carries data.
    /// After `Done`, every call returns `Done`, even if `cancel` was set later. A `Failed` machine
    /// keeps returning its error. Otherwise `cancel` is checked before any other work; a cancel
    /// seen in `TopKTake` fails the take like any other error.
    pub fn poll(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        let _exec_guard = enter_executor_scope(self.executor.as_ref());
        if matches!(self.state, ScanState::Done) {
            return Ok(ScanStep::Done);
        }
        if matches!(self.state, ScanState::Failed) {
            // A failed `top_k` Phase 2 gives back its take reservations (see `feed_ranges`).
            if let (Some(before), Some(b)) = (self.rollback_budget_to.take(), budget)
                && b.size() > before
            {
                b.shrink(b.size() - before);
            }
            return Err(FormatError::Corrupt {
                reason: "scan machine polled after a failure",
            });
        }
        if let Err(err) = check_cancel(cancel) {
            // A cancel fails the machine like any other error: the pending request and the
            // embedded pack open are dropped, and a `top_k` take gives its budget back to
            // `res_before` (the same path as `advance_top_k_take`).
            let before = match &self.state {
                ScanState::TopKTake(take) => take.res_before,
                _ => None,
            };
            self.state = ScanState::Failed;
            self.pending = None;
            self.embedded_open = None;
            self.queued_active_rgs.clear();
            self.pending_p2_waves.clear();
            self.queued_sub_wave.clear();
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();
            if let (Some(b), Some(before)) = (budget, before)
                && b.size() > before
            {
                b.shrink(b.size() - before);
            }
            return Err(err);
        }
        if let Some(pending) = &self.pending {
            return Ok(pending.step());
        }
        let mut budget = budget;
        let before = budget.as_ref().map(|b| b.size());
        let result = self.advance(cancel, budget.as_deref_mut());
        if result.is_err() {
            self.state = ScanState::Failed;
            self.pending = None;
            self.embedded_open = None;
            self.queued_active_rgs.clear();
            self.pending_p2_waves.clear();
            self.queued_sub_wave.clear();
            if let (Some(b), Some(before)) = (budget, before)
                && b.size() > before
            {
                b.shrink(b.size() - before);
            }
        }
        result
    }

    /// Supplies the bytes of the last [`ScanStep::NeedRanges`]. Targets and buffer lengths
    /// must match that step (`Corrupt` otherwise, and the step stays pending).
    pub fn feed_ranges(
        &mut self,
        responses: Vec<(IoTarget, Vec<Bytes>)>,
    ) -> Result<(), FormatError> {
        if let ScanState::TopKTake(take) = &mut self.state {
            let before = take.res_before;
            let result = take.take.feed_ranges(responses);
            if result.is_err() {
                self.state = ScanState::Failed;
                self.rollback_budget_to = before;
            }
            return result;
        }
        if !matches!(self.pending, Some(Pending::Wire(_))) {
            return Err(FormatError::Corrupt {
                reason: "feed_ranges without a pending range request",
            });
        }
        let Some(Pending::Wire(wire)) = self.pending.take() else {
            return Err(FormatError::Corrupt {
                reason: "feed_ranges without a pending range request",
            });
        };
        if responses.len() != wire.targets.len() {
            self.pending = Some(Pending::Wire(wire));
            return Err(FormatError::Corrupt {
                reason: "feed_ranges response count does not match the pending request",
            });
        }
        // Pass 1: validate every target, pack state, and buffer length before mutating any reader.
        let mut staged_readers: Vec<Arc<StagedRangeReader>> =
            Vec::with_capacity(wire.targets.len());
        for (req, (got_target, bufs)) in wire.targets.iter().zip(&responses) {
            if req.target != *got_target {
                self.pending = Some(Pending::Wire(wire));
                return Err(FormatError::Corrupt {
                    reason: "feed_ranges target does not match the pending request",
                });
            }
            let (staged, expected_ranges) = match &req.sink {
                Sink::Cetra => (Arc::clone(&self.staged_cetra), &req.ranges),
                Sink::Pack { pack_id, rel } => match self.staged_packs.get_open(*pack_id) {
                    Some((staged, _)) => (staged, rel),
                    None => {
                        self.pending = Some(Pending::Wire(wire));
                        return Err(FormatError::Corrupt {
                            reason: "pack for a pending range request is not open",
                        });
                    }
                },
            };
            if let Err(err) = staged.validate_ranges(expected_ranges, bufs) {
                self.pending = Some(Pending::Wire(wire));
                return Err(err);
            }
            staged_readers.push(staged);
        }
        // Pass 2: insert all validated buffers.
        for ((req, (_, bufs)), staged) in wire.targets.iter().zip(responses).zip(staged_readers) {
            let expected_ranges = match &req.sink {
                Sink::Cetra => &req.ranges,
                Sink::Pack { rel, .. } => rel,
            };
            if let Err(err) = staged.insert_ranges(expected_ranges, bufs) {
                self.pending = Some(Pending::Wire(wire));
                return Err(err);
            }
        }
        Ok(())
    }

    /// Supplies external packs that the last [`ScanStep::NeedPackOpen`] asked for:
    /// `Some(opened)` is validated and registered, `None` marks the pack unavailable.
    pub fn feed_pack_opens(
        &mut self,
        opened: Vec<([u8; 16], Option<OpenedPackToc>)>,
    ) -> Result<(), FormatError> {
        if let ScanState::TopKTake(take) = &mut self.state {
            let before = take.res_before;
            let result = take.take.feed_pack_opens(opened);
            if result.is_err() {
                self.state = ScanState::Failed;
                self.rollback_budget_to = before;
            }
            return result;
        }
        if !matches!(self.pending, Some(Pending::PackOpens(_))) {
            return Err(FormatError::Corrupt {
                reason: "feed_pack_opens without a pending pack open",
            });
        }
        let Some(Pending::PackOpens(expected)) = self.pending.take() else {
            return Err(FormatError::Corrupt {
                reason: "feed_pack_opens without a pending pack open",
            });
        };
        if opened.len() != expected.len()
            || !opened
                .iter()
                .zip(&expected)
                .all(|((got_id, _), req)| *got_id == req.pack_id)
        {
            self.pending = Some(Pending::PackOpens(expected));
            return Err(FormatError::Corrupt {
                reason: "feed_pack_opens pack ids do not match the pending packs",
            });
        }
        if let Err(err) = self.staged_packs.insert_opens_batch(opened, &self.inner) {
            self.pending = Some(Pending::PackOpens(expected));
            return Err(err);
        }
        Ok(())
    }

    /// Runs steps until one returns a step for the driver or a batch is yielded.
    fn advance(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        loop {
            // The take checks `cancel` itself, and its errors roll the budget back to `res_before`.
            if matches!(self.state, ScanState::TopKTake(_)) {
                return self.advance_top_k_take(cancel, budget.as_deref_mut());
            }
            check_cancel(cancel)?;
            if self.remaining_limit == Some(0) {
                self.state = ScanState::Done;
            }
            if matches!(self.state, ScanState::Done) {
                return Ok(ScanStep::Done);
            }
            let state = std::mem::replace(&mut self.state, ScanState::Failed);
            let (next, emit) = self.step(state, cancel, budget.as_deref())?;
            self.state = next;
            match emit {
                None => {}
                Some(Emit::Need) => {
                    return match &self.pending {
                        Some(pending) => Ok(pending.step()),
                        None => Err(FormatError::Corrupt {
                            reason: "scan machine requested I/O without a pending request",
                        }),
                    };
                }
                Some(Emit::Batch { batch, first_row }) => {
                    if batch.is_empty() {
                        continue;
                    }
                    return self.yield_batch(batch, first_row, budget.as_deref_mut());
                }
            }
        }
    }

    /// Applies the remaining limit, the memory budget and the row-ID bookkeeping to one batch.
    fn yield_batch(
        &mut self,
        batch: DecodedBatch,
        first_row: u64,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        let batch = match self.remaining_limit {
            Some(rem) if batch.num_rows() > rem => {
                if self.desc_limit {
                    truncate_batch_selection_tail(&batch, rem)?
                } else {
                    truncate_batch_selection(&batch, rem)?
                }
            }
            _ => batch,
        };
        let mem = batch.memory_bytes();
        if let Some(r) = budget
            && r.try_grow(mem).is_err()
        {
            return Err(FormatError::MemoryExceeded);
        }
        let row_ids = self.include_row_ids.then(|| row_ids_of(&batch, first_row));
        if let Some(rem) = &mut self.remaining_limit {
            *rem = rem.saturating_sub(batch.num_rows());
            if *rem == 0 {
                // The limit is reached: the scan is over now, so a later cancelled poll still
                // returns `Done`, and the staged bytes go at once.
                self.state = ScanState::Done;
                self.queued_active_rgs.clear();
                self.pending_p2_waves.clear();
                self.queued_sub_wave.clear();
                self.staged_cetra.clear_staged();
                self.staged_packs.clear_staged();
            }
        }
        Ok(ScanStep::Batch { batch, row_ids })
    }

    fn step(
        &mut self,
        state: ScanState,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&dyn MemoryBudget>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        match state {
            ScanState::LoadLazy => self.step_load_lazy(),
            ScanState::NextRg if self.top_k.is_some() => self.step_top_k_plan(cancel),
            ScanState::TopKPlan(run) => self.advance_top_k_plan(run, cancel),
            ScanState::NextRg => self.step_next_rg(),
            ScanState::PrePlanPackShortCircuit(p) => self.step_pre_probe(p, cancel),
            ScanState::RgWave1(open) => self.step_rg_wave1(open, cancel),
            ScanState::RgWave1Followup(f) => self.step_wave1_followup(f, cancel),
            ScanState::RgWave2(filtered) => self.step_rg_wave2(*filtered),
            ScanState::Active(cur) => self.step_active(cur, cancel),
            ScanState::UnfilteredWave(w) => self.step_unfiltered_wave_batch(w),
            ScanState::FilteredWave(w) => self.step_filtered_wave(*w, cancel),
            ScanState::PointWave(w) => self.step_point_wave_batch(w, cancel),
            ScanState::SubWaveStage(w) => self.step_sub_wave_stage(w),
            ScanState::TopKScanRg(run) => self.step_top_k_scan(run, cancel, budget),
            ScanState::TopKTake(_) => Err(FormatError::Corrupt {
                reason: "top_k take state reached the step loop",
            }),
            ScanState::Empty | ScanState::Done => Ok((ScanState::Done, None)),
            ScanState::Failed => Err(FormatError::Corrupt {
                reason: "scan machine polled after a failure",
            }),
        }
    }

    fn rg_blocks_at(
        &self,
        pidx: usize,
        rg_idx: usize,
        mb_idx: usize,
    ) -> Result<&BlockEntry, FormatError> {
        self.meta
            .rg_blocks(pidx, rg_idx)
            .get(mb_idx)
            .ok_or(FormatError::Corrupt {
                reason: "scan mini-block index out of bounds",
            })
    }

    fn first_row(&self, rg_idx: usize, mb_idx: usize) -> Result<u64, FormatError> {
        Ok(u64::from(self.rg_blocks_at(0, rg_idx, mb_idx)?.first_row))
    }

    /// Whether any surviving mini-block of `rg_idx` has a non-null projected payload column.
    fn has_non_null_payload(
        &self,
        rg_idx: usize,
        surviving: &[usize],
    ) -> Result<bool, FormatError> {
        for &cidx in self.proj_payload_cols.iter() {
            for &mb in surviving {
                if self.rg_blocks_at(cidx, rg_idx, mb)?.encoding != Encoding::ConstNull {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Lazy `(start, end)` ranges still missing for `bloom`, `trigram` and `dict` columns, with 0
    /// I/O for inline entries (those are decoded into the caches here).
    fn lazy_wave_ranges(
        &self,
        bloom: &[usize],
        trigram: &[usize],
        dict: &[usize],
    ) -> Result<Vec<(u64, u64)>, FormatError> {
        self.inner
            .collect_missing_lazy_entries(bloom, trigram, dict)?
            .iter()
            .map(|e| lazy_span(e.offset, e.len))
            .collect()
    }

    /// The pending wave that fetches `raw` (coalesced like `fetch_coalesced_blocks`) from
    /// `.cetra`, or `None` when every byte is already staged.
    fn cetra_wave(
        &self,
        raw: &[(u64, u64)],
        eligible: bool,
    ) -> Result<Option<Pending>, FormatError> {
        if raw.is_empty() {
            return Ok(None);
        }
        let (coalesced, _) =
            plan_coalesced_blocks(raw, self.is_remote, self.staged_cetra.retained_tail_start())?;
        // A coalesced span with several missing pieces is requested whole, while a span with one
        // missing piece is trimmed to that piece so retained-tail bytes are not re-downloaded.
        let spans = spans_with_missing_bytes(&self.staged_cetra, &coalesced)?;
        if spans.is_empty() {
            return Ok(None);
        }
        let prefetch_packs =
            eligible_prefetch_packs(&self.meta, self.is_remote, eligible, &self.staged_packs)?;
        Ok(Some(Pending::Wire(PendingWire {
            targets: vec![PendingTarget {
                target: IoTarget::Cetra,
                ranges: spans,
                sink: Sink::Cetra,
            }],
            prefetch_packs,
        })))
    }

    /// The pending wave that stages `ranges` (`.cetra` coordinates) in the staged `.cetra` reader,
    /// or `None` when every byte is staged (the `.cetra` half of `pack_spans_wave`). A range with
    /// one missing piece is trimmed to that piece; multiple missing pieces are requested whole.
    fn cetra_spans_wave(&self, ranges: &[Range<u64>]) -> Result<Option<Pending>, FormatError> {
        let spans = spans_with_missing_bytes(&self.staged_cetra, ranges)?;
        if spans.is_empty() {
            return Ok(None);
        }
        Ok(Some(Pending::Wire(PendingWire {
            targets: vec![PendingTarget {
                target: IoTarget::Cetra,
                ranges: spans,
                sink: Sink::Cetra,
            }],
            prefetch_packs: Vec::new(),
        })))
    }

    /// Embedded pack span `(off, len)` in `.cetra`, or `None` for an external pack.
    fn pack_span(&self, pack_id: [u8; 16]) -> Result<Option<(u64, u64)>, FormatError> {
        match resolve_pack_location(&self.meta, pack_id)? {
            PackLocation::Embedded { offset, len } => Ok(Some((offset, len))),
            PackLocation::RelativePath(_) => Ok(None),
        }
    }

    fn pack_id_of(&self, pidx: u16) -> Result<[u8; 16], FormatError> {
        self.meta
            .schema_meta
            .pack_ids
            .get(pidx as usize)
            .copied()
            .ok_or(FormatError::Corrupt {
                reason: "payload ref pack_idx out of bounds",
            })
    }

    /// State 1: lazy indexes. Blooms and dictionaries are loaded only when a lookup needs blooms.
    fn step_load_lazy(&mut self) -> Result<(ScanState, Option<Emit>), FormatError> {
        if self.bloom_cols.is_empty() && self.sub_cols_with_trigram.is_empty() {
            // 0 I/O: non-inline dictionaries piggyback onto the first RG wave.
            self.inner
                .load_inline_lazy_indexes(&[], &[], &self.preload_dict_cols)?;
            self.dict_sub_bitmaps = self.inner.build_dict_sub_bitmaps(&self.resolved_subs);
            return Ok((ScanState::NextRg, None));
        }
        let lazy = self.lazy_wave_ranges(
            &self.bloom_cols,
            &self.sub_cols_with_trigram,
            &self.preload_dict_cols,
        )?;
        if let Some(pending) = self.cetra_wave(&lazy, false)? {
            self.pending = Some(pending);
            return Ok((ScanState::LoadLazy, Some(Emit::Need)));
        }
        self.inner.ensure_lazy_indexes_loaded(
            &self.bloom_cols,
            &self.sub_cols_with_trigram,
            &self.preload_dict_cols,
        )?;
        if !self.lookup_hashes.is_empty() && !self.inner.blooms_may_match(&self.lookup_hashes) {
            return Ok((ScanState::Done, None));
        }
        self.dict_sub_bitmaps = self.inner.build_dict_sub_bitmaps(&self.resolved_subs);
        Ok((ScanState::NextRg, None))
    }

    /// State 3/4 setup: pops any pre-fetched cross-RG wave item first, otherwise plans a remote
    /// cross-RG wave when eligible, or falls back to the per-RG path.
    fn step_next_rg(&mut self) -> Result<(ScanState, Option<Emit>), FormatError> {
        if let Some(active_rg) = self.queued_active_rgs.pop_front() {
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();
            return Ok((ScanState::Active(Box::new(active_rg)), None));
        }
        if let Some(p2_wave) = self.pending_p2_waves.pop_front() {
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();
            return Ok((
                ScanState::FilteredWave(Box::new(FilteredWaveRun::Wave2(p2_wave))),
                None,
            ));
        }
        if let Some(open) = self.queued_sub_wave.pop_front() {
            // Keep `staged_cetra`: Wave 1 for this RG was already staged by `SubWaveStage`.
            self.staged_packs.clear_staged();
            return Ok((ScanState::RgWave1(Box::new(open)), None));
        }

        if self.is_remote && !self.rg_order.is_empty() {
            if !self.has_filters && self.mode != CoalesceMode::Point {
                let (consumed, planned) =
                    self.plan_unfiltered_wave_from(&self.rg_order, self.remaining_limit)?;
                if planned.len() >= 2 {
                    self.rg_order.drain(..consumed);
                    self.staged_cetra.clear_staged();
                    self.staged_packs.clear_staged();
                    return Ok((
                        ScanState::UnfilteredWave(Box::new(UnfilteredWaveRun { rgs: planned })),
                        None,
                    ));
                }
            } else if self.has_filters
                && !self.has_payload_sub
                && self.mode != CoalesceMode::Point
                && self.remaining_limit.is_none()
            {
                let (consumed, planned) = self.plan_filtered_wave_from(&self.rg_order)?;
                if planned.len() >= 2 {
                    self.rg_order.drain(..consumed);
                    self.staged_cetra.clear_staged();
                    self.staged_packs.clear_staged();
                    return Ok((
                        ScanState::FilteredWave(Box::new(FilteredWaveRun::Wave1(planned))),
                        None,
                    ));
                }
            } else if self.mode == CoalesceMode::Point
                && !self.has_payload_sub
                && self.remaining_limit.is_none()
            {
                let (consumed, planned) = self.plan_point_wave_from(&self.rg_order)?;
                if planned.len() >= 2 {
                    self.rg_order.drain(..consumed);
                    self.staged_cetra.clear_staged();
                    self.staged_packs.clear_staged();
                    return Ok((
                        ScanState::PointWave(Box::new(PointWaveRun { rgs: planned })),
                        None,
                    ));
                }
            } else if self.has_payload_sub
                && self.remaining_limit.is_none()
                && self.mode != CoalesceMode::Point
            {
                let (consumed, stage_run) = self.plan_sub_wave_stage_from(&self.rg_order)?;
                if stage_run.rgs.len() >= 2 {
                    self.rg_order.drain(..consumed);
                    self.staged_cetra.clear_staged();
                    self.staged_packs.clear_staged();
                    return Ok((ScanState::SubWaveStage(Box::new(stage_run)), None));
                }
            }
        }

        while let Some(rg_idx) = self.rg_order.pop_front() {
            if !self.lookup_hashes.is_empty()
                && !self.inner.rg_blooms_may_match(rg_idx, &self.lookup_hashes)
            {
                continue;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                continue;
            }
            // Evict the previous row group's transient bytes.
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();

            let lookup_refs: Vec<(usize, &IdLookup)> = self
                .resolved_lookups
                .iter()
                .map(|(c, lk)| (*c, lk))
                .collect();
            let pred_refs: Vec<(usize, &Predicate)> =
                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();

            let subs = Arc::clone(&self.resolved_subs);
            let surviving = self.inner.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
            )?;
            if surviving.is_empty() {
                continue;
            }
            let allow_pre_wave1_pack_open = self.resolved_preds.is_empty()
                && self.resolved_filter_exprs.is_empty()
                && self.time_col_idx.is_none()
                && self.resolved_lookups.is_empty();
            if self.pre_wave1_probe_applies(rg_idx, allow_pre_wave1_pack_open) {
                return Ok((
                    ScanState::PrePlanPackShortCircuit(Box::new(PreProbe {
                        rg_idx,
                        surviving,
                        clause: 0,
                        step: ProbeStep::Analyse,
                    })),
                    None,
                ));
            }
            // Without the probe, only the cached-TOC form of the reference check runs (the
            // staged reader never opens a pack here, `allow_open_packs` is false).
            if self
                .inner
                .rg_pruned_by_external_packs(rg_idx, &surviving, &subs, false)?
            {
                continue;
            }
            return self.finish_next_rg(rg_idx, surviving);
        }
        self.staged_cetra.clear_staged();
        self.staged_packs.clear_staged();
        Ok((ScanState::Done, None))
    }

    /// The rest of `step_next_rg` once a row group survives the pack checks: the reverse, the
    /// limit truncation and the Wave-1 plan.
    fn finish_next_rg(
        &mut self,
        rg_idx: usize,
        mut surviving: Vec<usize>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        if self.desc_limit {
            surviving.reverse();
        }
        if let Some(rem) = self.remaining_limit
            && !self.has_filters
        {
            let mut covered = 0usize;
            let mut keep_cnt = 0usize;
            for &mb in &surviving {
                keep_cnt += 1;
                covered =
                    covered.saturating_add(self.rg_blocks_at(0, rg_idx, mb)?.row_count as usize);
                if covered >= rem {
                    break;
                }
            }
            surviving.truncate(keep_cnt);
        }

        let plan = Arc::new(self.inner.build_rg_io_plan(
            rg_idx,
            &surviving,
            &self.proj_indices,
            &self.projected_structs,
            &self.map_proj_by_col,
            self.time_col_idx,
            &self.time_range,
            &lookup_refs,
            &pred_refs,
            &self.resolved_filter_exprs,
            &subs,
        ));
        Ok((
            ScanState::RgWave1(Box::new(RgOpen {
                rg_idx,
                surviving,
                plan,
            })),
            None,
        ))
    }

    fn dict_cols_for_mbs<'a>(
        &self,
        rg_idx: usize,
        surviving: &[usize],
        cols: impl Iterator<Item = &'a usize>,
    ) -> Vec<usize> {
        cols.copied()
            .filter(|&pidx| {
                (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                    && surviving.iter().any(|&mb| {
                        self.meta
                            .rg_blocks(pidx, rg_idx)
                            .get(mb)
                            .is_some_and(|b| b.encoding == Encoding::Dict)
                    })
            })
            .collect()
    }

    fn build_unfiltered_rg_io(
        &self,
        rg_idx: usize,
        surviving: &[usize],
        plan: &RgIoPlan,
    ) -> Result<UnfilteredRgIo, FormatError> {
        let rg = self.meta.rg_dir.get(rg_idx).ok_or(FormatError::Corrupt {
            reason: "scan row group index out of bounds",
        })?;
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut rg_bytes = 0u64;
        for &mb_idx in surviving {
            for &pidx in plan.all_phys_cols() {
                if plan.phase2_skip_subcols.contains(&(mb_idx, pidx)) {
                    continue;
                }
                if self
                    .meta
                    .schema_meta
                    .schema
                    .fields()
                    .get(pidx)
                    .is_some_and(|f| f.data_type.is_map_utf8())
                    && plan.phase2_map_fast_path.contains(&(mb_idx, pidx))
                {
                    continue;
                }
                let blk = self.rg_blocks_at(pidx, rg_idx, mb_idx)?;
                if let Some((start, end)) =
                    block_span(blk.offset, blk.stored_len, "Scan block length overflow")?
                {
                    ranges.push((start, end));
                    rg_bytes = rg_bytes.saturating_add(end - start);
                }
            }
        }
        let l0_span = if self.has_payload_proj && rg.l0_payload_len > 0 {
            let l0_end = rg
                .l0_payload_offset
                .checked_add(u64::from(rg.l0_payload_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "Scan L0 payload end overflow",
                })?;
            ranges.push((rg.l0_payload_offset, l0_end));
            rg_bytes = rg_bytes.saturating_add(u64::from(rg.l0_payload_len));
            Some((rg.l0_payload_offset, l0_end))
        } else {
            None
        };
        let dict_cols = self.dict_cols_for_mbs(rg_idx, surviving, plan.all_phys_cols());
        let eligible_pack_prefetch =
            self.has_payload_proj && self.has_non_null_payload(rg_idx, surviving)?;
        Ok(UnfilteredRgIo {
            ranges,
            rg_bytes,
            l0_span,
            dict_cols,
            eligible_pack_prefetch,
        })
    }

    fn build_filtered_p1_rg_io(
        &self,
        rg_idx: usize,
        surviving: &[usize],
        plan: &RgIoPlan,
        deferred_p1: &HashSet<usize>,
    ) -> Result<FilteredP1RgIo, FormatError> {
        let rg = self.meta.rg_dir.get(rg_idx).ok_or(FormatError::Corrupt {
            reason: "scan row group index out of bounds",
        })?;
        let p1_l0_end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "Phase 1 L0 payload end overflow",
            })?;
        let mut p1_ranges: Vec<(u64, u64)> = Vec::new();
        let mut p1_bytes = 0u64;
        let mut p1_raw_bytes = 0u64;
        for &mb_idx in surviving {
            for &pidx in &plan.phase1_phys_cols {
                if deferred_p1.contains(&pidx) {
                    continue;
                }
                let blk = self.rg_blocks_at(pidx, rg_idx, mb_idx)?;
                p1_raw_bytes = p1_raw_bytes.saturating_add(u64::from(blk.raw_len));
                if let Some((start, end)) =
                    block_span(blk.offset, blk.stored_len, "Phase 1 block length overflow")?
                {
                    p1_ranges.push((start, end));
                    p1_bytes = p1_bytes.saturating_add(end - start);
                }
            }
        }
        let p1_l0_needed = rg.l0_payload_len > 0 && self.has_payload_sub;
        if p1_l0_needed {
            p1_ranges.push((rg.l0_payload_offset, p1_l0_end));
            p1_bytes = p1_bytes.saturating_add(u64::from(rg.l0_payload_len));
        }
        let p1_dict_cols = self.dict_cols_for_mbs(
            rg_idx,
            surviving,
            plan.phase1_phys_cols
                .iter()
                .filter(|pidx| !deferred_p1.contains(pidx)),
        );
        Ok(FilteredP1RgIo {
            p1_ranges,
            p1_bytes,
            p1_raw_bytes,
            p1_l0_needed,
            p1_l0_end,
            p1_dict_cols,
        })
    }

    fn is_sub_rg_eligible_pack_prefetch(
        &self,
        rg_idx: usize,
        surviving: &[usize],
    ) -> Result<bool, FormatError> {
        let subs = &self.resolved_subs;
        if !self.has_payload_sub
            || !self.resolved_preds.is_empty()
            || !self.resolved_filter_exprs.is_empty()
            || self.time_col_idx.is_some()
            || !self.resolved_lookups.is_empty()
            || rg_has_hint_pruned_external_sub_clause(&self.meta, rg_idx, surviving, subs)
        {
            return Ok(false);
        }
        for t in subs.iter().flatten() {
            if self.meta.col_dir[t.phys_col].locality_group != LocalityGroup::ExternalPayload {
                continue;
            }
            for &mb in surviving {
                if self.rg_blocks_at(t.phys_col, rg_idx, mb)?.encoding != Encoding::ConstNull {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn plan_unfiltered_wave_from(
        &self,
        rgs: &VecDeque<usize>,
        limit: Option<usize>,
    ) -> Result<(usize, Vec<PlannedUnfilteredRg>), FormatError> {
        let mut consumed = 0usize;
        let mut planned = Vec::new();
        let mut wave_bytes = 0u64;
        let mut seen_dicts: Vec<usize> = Vec::new();
        let mut covered_rows = 0usize;

        for (idx, &rg_idx) in rgs.iter().enumerate() {
            if let Some(lim) = limit
                && covered_rows >= lim
            {
                break;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                consumed = idx + 1;
                continue;
            }
            let mut surviving: Vec<usize> = (0..mb_count).collect();
            if self.desc_limit {
                surviving.reverse();
            }
            if let Some(lim) = limit {
                let rem = lim.saturating_sub(covered_rows);
                if rem == 0 {
                    break;
                }
                let mut rg_covered = 0usize;
                let mut keep_cnt = 0usize;
                for &mb in &surviving {
                    keep_cnt += 1;
                    rg_covered = rg_covered
                        .saturating_add(self.rg_blocks_at(0, rg_idx, mb)?.row_count as usize);
                    if rg_covered >= rem {
                        break;
                    }
                }
                surviving.truncate(keep_cnt);
                covered_rows = covered_rows.saturating_add(rg_covered);
            }
            let plan = Arc::new(self.inner.build_rg_io_plan(
                rg_idx,
                &surviving,
                &self.proj_indices,
                &self.projected_structs,
                &self.map_proj_by_col,
                None,
                &TimeRange::unbounded(),
                &[],
                &[],
                &[],
                &[],
            ));
            let UnfilteredRgIo {
                ranges,
                rg_bytes,
                l0_span,
                dict_cols,
                eligible_pack_prefetch,
            } = self.build_unfiltered_rg_io(rg_idx, &surviving, &plan)?;
            let new_dicts: Vec<usize> = dict_cols
                .iter()
                .copied()
                .filter(|c| !seen_dicts.contains(c))
                .collect();
            let rg_total_bytes =
                rg_bytes.saturating_add(self.inner.uncached_non_inline_lazy_dict_bytes(&new_dicts));
            if !planned.is_empty() && wave_bytes.saturating_add(rg_total_bytes) > IO_WAVE_MAX_BYTES
            {
                break;
            }
            seen_dicts.extend(new_dicts);
            wave_bytes = wave_bytes.saturating_add(rg_total_bytes);
            planned.push(PlannedUnfilteredRg {
                rg_idx,
                surviving,
                plan,
                ranges,
                dict_cols,
                l0_span,
                eligible_pack_prefetch,
            });
            consumed = idx + 1;
        }
        Ok((consumed, planned))
    }

    fn plan_filtered_wave_from(
        &self,
        rgs: &VecDeque<usize>,
    ) -> Result<(usize, Vec<PlannedFilteredRg>), FormatError> {
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let subs = Arc::clone(&self.resolved_subs);

        let mut consumed = 0usize;
        let mut planned = Vec::new();
        let mut wave_bytes = 0u64;
        let mut wave_raw_bytes = 0u64;
        let mut seen_dicts: Vec<usize> = Vec::new();

        for (idx, &rg_idx) in rgs.iter().enumerate() {
            if !self.lookup_hashes.is_empty()
                && !self.inner.rg_blooms_may_match(rg_idx, &self.lookup_hashes)
            {
                consumed = idx + 1;
                continue;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                consumed = idx + 1;
                continue;
            }
            let surviving = self.inner.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
            )?;
            if surviving.is_empty() {
                consumed = idx + 1;
                continue;
            }

            let plan = Arc::new(self.inner.build_rg_io_plan(
                rg_idx,
                &surviving,
                &self.proj_indices,
                &self.projected_structs,
                &self.map_proj_by_col,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            ));
            let deferred_p1 = self.inner.collect_deferred_p1_cols(
                rg_idx,
                &surviving,
                &plan,
                &self.proj_payload_cols,
                self.has_payload_sub,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            );
            let FilteredP1RgIo {
                mut p1_ranges,
                p1_bytes: p1_block_bytes,
                p1_raw_bytes: rg_raw_bytes,
                p1_l0_needed: _p1_l0_needed,
                p1_l0_end,
                mut p1_dict_cols,
            } = self.build_filtered_p1_rg_io(rg_idx, &surviving, &plan, &deferred_p1)?;

            let new_p1_dicts: Vec<usize> = p1_dict_cols
                .iter()
                .copied()
                .filter(|c| !seen_dicts.contains(c))
                .collect();
            let rg_p1_bytes = p1_block_bytes.saturating_add(
                self.inner
                    .uncached_non_inline_lazy_dict_bytes(&new_p1_dicts),
            );

            let cand = self.inner.collect_p2_candidate_ranges_and_dicts(
                rg_idx,
                &surviving,
                &plan,
                &deferred_p1,
                false,
                p1_l0_end,
                self.has_payload_proj,
            )?;
            let p2_candidate_bytes = cand.bytes.saturating_add(
                self.inner
                    .uncached_non_inline_lazy_dict_bytes(&cand.dict_cols),
            );
            let mut p2_folded = false;
            let mut rg_total_bytes = rg_p1_bytes;
            if p2_candidate_bytes > 0
                && p2_candidate_bytes <= REMOTE_SINGLE_WAVE_P2_MAX_BYTES
                && rg_p1_bytes.saturating_add(p2_candidate_bytes) <= IO_WAVE_MAX_BYTES
            {
                p1_ranges.extend_from_slice(&cand.ranges);
                p1_dict_cols.extend_from_slice(&cand.dict_cols);
                p2_folded = true;
                rg_total_bytes = rg_p1_bytes.saturating_add(p2_candidate_bytes);
            }

            if !planned.is_empty()
                && (wave_bytes.saturating_add(rg_total_bytes) > IO_WAVE_MAX_BYTES
                    || wave_raw_bytes.saturating_add(rg_raw_bytes) > P1_WAVE_MAX_RAW_BYTES)
            {
                break;
            }

            for c in &p1_dict_cols {
                if !seen_dicts.contains(c) {
                    seen_dicts.push(*c);
                }
            }
            wave_bytes = wave_bytes.saturating_add(rg_total_bytes);
            wave_raw_bytes = wave_raw_bytes.saturating_add(rg_raw_bytes);
            planned.push(PlannedFilteredRg {
                rg_idx,
                surviving,
                plan,
                deferred_p1,
                p1_ranges,
                p1_dict_cols,
                p1_l0_end,
                p2_folded,
            });
            consumed = idx + 1;
        }
        Ok((consumed, planned))
    }

    fn plan_point_wave_from(
        &self,
        rgs: &VecDeque<usize>,
    ) -> Result<(usize, Vec<PlannedPointRg>), FormatError> {
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let subs = Arc::clone(&self.resolved_subs);
        let allow_pre_wave1_pack_open = self.resolved_preds.is_empty()
            && self.resolved_filter_exprs.is_empty()
            && self.time_col_idx.is_none()
            && self.resolved_lookups.is_empty();

        let mut consumed = 0usize;
        let mut planned = Vec::new();
        let mut wave_bytes = 0u64;
        let mut seen_dicts: Vec<usize> = Vec::new();

        for (idx, &rg_idx) in rgs.iter().enumerate() {
            if !self.lookup_hashes.is_empty()
                && !self.inner.rg_blooms_may_match(rg_idx, &self.lookup_hashes)
            {
                consumed = idx + 1;
                continue;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                consumed = idx + 1;
                continue;
            }
            let surviving = self.inner.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
            )?;
            if surviving.is_empty() {
                consumed = idx + 1;
                continue;
            }
            if self.pre_wave1_probe_applies(rg_idx, allow_pre_wave1_pack_open) {
                break;
            }
            let plan = Arc::new(self.inner.build_rg_io_plan(
                rg_idx,
                &surviving,
                &self.proj_indices,
                &self.projected_structs,
                &self.map_proj_by_col,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            ));
            let point_plan = plan_point_rg(
                &self.meta,
                rg_idx,
                &surviving,
                &plan,
                self.is_remote,
                self.staged_cetra.retained_tail_start(),
            )?;
            let span_bytes: u64 = point_plan
                .spans
                .iter()
                .map(|r| r.end.saturating_sub(r.start))
                .sum();
            let new_dicts: Vec<usize> = point_plan
                .dict_cols
                .iter()
                .copied()
                .filter(|c| !seen_dicts.contains(c))
                .collect();
            let rg_total_bytes = span_bytes
                .saturating_add(self.inner.uncached_non_inline_lazy_dict_bytes(&new_dicts));
            if !planned.is_empty() && wave_bytes.saturating_add(rg_total_bytes) > IO_WAVE_MAX_BYTES
            {
                break;
            }
            let eligible_pack_prefetch = !self.resolved_lookups.is_empty()
                && self.has_non_null_payload(rg_idx, &surviving)?;
            seen_dicts.extend(new_dicts);
            wave_bytes = wave_bytes.saturating_add(rg_total_bytes);
            planned.push(PlannedPointRg {
                rg_idx,
                surviving,
                plan,
                point_plan,
                eligible_pack_prefetch,
            });
            consumed = idx + 1;
        }
        Ok((consumed, planned))
    }

    fn plan_sub_wave_stage_from(
        &self,
        rgs: &VecDeque<usize>,
    ) -> Result<(usize, SubWaveStageRun), FormatError> {
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let subs = Arc::clone(&self.resolved_subs);
        let allow_pre_wave1_pack_open = self.resolved_preds.is_empty()
            && self.resolved_filter_exprs.is_empty()
            && self.time_col_idx.is_none()
            && self.resolved_lookups.is_empty();

        let mut consumed = 0usize;
        let mut planned = Vec::new();
        let mut wanted_ranges = Vec::new();
        let mut seen_ranges = HashSet::new();
        let mut seen_dicts = Vec::new();
        let mut wave_bytes = 0u64;
        let mut wave_raw_bytes = 0u64;
        let mut eligible_pack_prefetch = false;

        for (idx, &rg_idx) in rgs.iter().enumerate() {
            if !self.lookup_hashes.is_empty()
                && !self.inner.rg_blooms_may_match(rg_idx, &self.lookup_hashes)
            {
                consumed = idx + 1;
                continue;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                consumed = idx + 1;
                continue;
            }
            let surviving = self.inner.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
            )?;
            if surviving.is_empty() {
                consumed = idx + 1;
                continue;
            }
            // Check `PreProbe` BEFORE `rg_pruned_by_external_packs(..., false)` so `PreProbe` runs
            // on its own single-RG path.
            if self.pre_wave1_probe_applies(rg_idx, allow_pre_wave1_pack_open) {
                break;
            }
            if self
                .inner
                .rg_pruned_by_external_packs(rg_idx, &surviving, &subs, false)?
            {
                consumed = idx + 1;
                continue;
            }

            let plan = Arc::new(self.inner.build_rg_io_plan(
                rg_idx,
                &surviving,
                &self.proj_indices,
                &self.projected_structs,
                &self.map_proj_by_col,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            ));
            let deferred_p1 = self.inner.collect_deferred_p1_cols(
                rg_idx,
                &surviving,
                &plan,
                &self.proj_payload_cols,
                self.has_payload_sub,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            );
            let FilteredP1RgIo {
                p1_ranges,
                p1_bytes: p1_block_bytes,
                p1_raw_bytes: rg_raw_bytes,
                p1_l0_needed: _,
                p1_l0_end: _,
                p1_dict_cols,
            } = self.build_filtered_p1_rg_io(rg_idx, &surviving, &plan, &deferred_p1)?;

            let new_dicts: Vec<usize> = p1_dict_cols
                .iter()
                .copied()
                .filter(|c| !seen_dicts.contains(c))
                .collect();
            let rg_total_bytes = p1_block_bytes
                .saturating_add(self.inner.uncached_non_inline_lazy_dict_bytes(&new_dicts));
            if !planned.is_empty()
                && (wave_bytes.saturating_add(rg_total_bytes) > IO_WAVE_MAX_BYTES
                    || wave_raw_bytes.saturating_add(rg_raw_bytes) > P1_WAVE_MAX_RAW_BYTES)
            {
                break;
            }
            let lazy = self.lazy_wave_ranges(&[], &[], &new_dicts)?;
            let rg_eligible = self.is_sub_rg_eligible_pack_prefetch(rg_idx, &surviving)?;

            seen_dicts.extend(new_dicts);
            push_dedup_ranges(&mut wanted_ranges, &mut seen_ranges, &p1_ranges);
            push_dedup_ranges(&mut wanted_ranges, &mut seen_ranges, &lazy);
            wave_bytes = wave_bytes.saturating_add(rg_total_bytes);
            wave_raw_bytes = wave_raw_bytes.saturating_add(rg_raw_bytes);
            eligible_pack_prefetch |= rg_eligible;
            planned.push(RgOpen {
                rg_idx,
                surviving,
                plan,
            });
            consumed = idx + 1;
        }
        Ok((
            consumed,
            SubWaveStageRun {
                rgs: planned,
                wanted_ranges,
                eligible_pack_prefetch,
            },
        ))
    }

    fn step_unfiltered_wave_batch(
        &mut self,
        w: Box<UnfilteredWaveRun>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let mut wave_ranges = Vec::new();
        let mut seen_ranges = HashSet::new();
        let mut wave_dicts = Vec::new();
        let mut seen_dicts = HashSet::new();
        let mut any_eligible_prefetch = false;
        for rg in &w.rgs {
            push_dedup_ranges(&mut wave_ranges, &mut seen_ranges, &rg.ranges);
            push_dedup_cols(&mut wave_dicts, &mut seen_dicts, &rg.dict_cols);
            any_eligible_prefetch |= rg.eligible_pack_prefetch;
        }
        let lazy = self.lazy_wave_ranges(&[], &[], &wave_dicts)?;
        let mut wanted = wave_ranges.clone();
        wanted.extend(lazy);
        if let Some(pending) = self.cetra_wave(&wanted, any_eligible_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::UnfilteredWave(w), Some(Emit::Need)));
        }

        let cache =
            Arc::new(
                self.inner
                    .fetch_blocks_and_lazy(&wave_ranges, &[], &[], &wave_dicts)?,
            );
        self.staged_cetra.clear_staged();

        let mut active_rows = 0usize;
        for rg in w.rgs {
            let l0_parsed = match rg.l0_span {
                Some(key) => cache
                    .get(&key)
                    .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                    .transpose()?,
                None => None,
            };
            let mut active_mbs: VecDeque<ActiveMiniBlock> =
                VecDeque::with_capacity(rg.surviving.len());
            for &mb_idx in &rg.surviving {
                let mut mask =
                    Bitmap::new_ones(self.rg_blocks_at(0, rg.rg_idx, mb_idx)?.row_count as usize);
                let hits = mask.len();
                if hits == 0 {
                    continue;
                }
                if let Some(lim) = self.remaining_limit {
                    let rem = lim.saturating_sub(active_rows);
                    if rem == 0 {
                        break;
                    }
                    if hits > rem {
                        trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                        active_rows = active_rows.saturating_add(rem);
                        active_mbs.push_back((mb_idx, mask, HashMap::new()));
                        break;
                    }
                    active_rows = active_rows.saturating_add(hits);
                    active_mbs.push_back((mb_idx, mask, HashMap::new()));
                    if active_rows >= lim {
                        break;
                    }
                } else {
                    active_rows = active_rows.saturating_add(hits);
                    active_mbs.push_back((mb_idx, mask, HashMap::new()));
                }
            }
            if active_mbs.is_empty() {
                continue;
            }
            self.queued_active_rgs.push_back(ActiveRg::new(
                rg.rg_idx,
                rg.plan,
                BlockCacheReader::Map {
                    primary: Arc::clone(&cache),
                    fallback: None,
                    missing_reason: "missing unfiltered Scan fetched block",
                    overflow_reason: "Scan block key overflow",
                },
                l0_parsed,
                ActivePhase::Ready(active_mbs),
                HashMap::new(),
            ));
        }
        Ok((ScanState::NextRg, None))
    }

    fn step_filtered_wave(
        &mut self,
        w: FilteredWaveRun,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        match w {
            FilteredWaveRun::Wave1(planned) => {
                let mut wave_p1_ranges = Vec::new();
                let mut seen_ranges = HashSet::new();
                let mut wave_p1_dicts = Vec::new();
                let mut seen_dicts = HashSet::new();
                for rg in &planned {
                    push_dedup_ranges(&mut wave_p1_ranges, &mut seen_ranges, &rg.p1_ranges);
                    push_dedup_cols(&mut wave_p1_dicts, &mut seen_dicts, &rg.p1_dict_cols);
                }
                let lazy = self.lazy_wave_ranges(&[], &[], &wave_p1_dicts)?;
                let mut wanted = wave_p1_ranges.clone();
                wanted.extend(lazy);
                if let Some(pending) = self.cetra_wave(&wanted, false)? {
                    self.pending = Some(pending);
                    return Ok((
                        ScanState::FilteredWave(Box::new(FilteredWaveRun::Wave1(planned))),
                        Some(Emit::Need),
                    ));
                }

                let p1_cache = Arc::new(self.inner.fetch_blocks_and_lazy(
                    &wave_p1_ranges,
                    &[],
                    &[],
                    &wave_p1_dicts,
                )?);
                self.inner
                    .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
                self.staged_cetra.clear_staged();

                let p1_reader = BlockCacheReader::Map {
                    primary: Arc::clone(&p1_cache),
                    fallback: None,
                    missing_reason: "missing Phase 1 fetched block",
                    overflow_reason: "Phase 1 block key overflow",
                };
                let lookup_refs: Vec<(usize, &IdLookup)> = self
                    .resolved_lookups
                    .iter()
                    .map(|(c, lk)| (*c, lk))
                    .collect();
                let pred_refs: Vec<(usize, &Predicate)> =
                    self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
                let subs = Arc::clone(&self.resolved_subs);

                let mut entries: Vec<(FilteredP2Entry, u64)> = Vec::new();
                for item in planned {
                    check_cancel(cancel)?;
                    let retained = RetainedPackChunks::default();
                    let mut active: VecDeque<ActiveMiniBlock> = VecDeque::new();
                    for &mb_idx in &item.surviving {
                        check_cancel(cancel)?;
                        let (mask, decoded_p1) = self.inner.eval_phase1_mb(
                            item.rg_idx,
                            mb_idx,
                            &item.plan,
                            &self.proj_payload_cols,
                            self.time_col_idx,
                            &self.time_range,
                            &lookup_refs,
                            &pred_refs,
                            &self.resolved_filter_exprs,
                            &subs,
                            &self.dict_sub_bitmaps,
                            None,
                            &p1_reader,
                            self.read_threads,
                            &retained,
                            None,
                            cancel,
                        )?;
                        if mask.count_ones() > 0 {
                            active.push_back((mb_idx, mask, decoded_p1));
                        }
                    }
                    if active.is_empty() {
                        continue;
                    }
                    let retained_chunks = retained.into_map();
                    let rg = self
                        .meta
                        .rg_dir
                        .get(item.rg_idx)
                        .ok_or(FormatError::Corrupt {
                            reason: "scan row group index out of bounds",
                        })?;
                    if item.p2_folded {
                        let l0_parsed = if self.has_payload_proj && rg.l0_payload_len > 0 {
                            p1_cache
                                .get(&(rg.l0_payload_offset, item.p1_l0_end))
                                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                                .transpose()?
                        } else {
                            None
                        };
                        entries.push((
                            FilteredP2Entry::Ready(Box::new(ActiveRg::new(
                                item.rg_idx,
                                item.plan,
                                BlockCacheReader::Map {
                                    primary: Arc::clone(&p1_cache),
                                    fallback: None,
                                    missing_reason: "missing Phase 1 fetched block",
                                    overflow_reason: "Phase 1 block key overflow",
                                },
                                l0_parsed,
                                ActivePhase::Ready(active),
                                retained_chunks,
                            ))),
                            0,
                        ));
                    } else {
                        let active_mb_ids: Vec<usize> =
                            active.iter().map(|(mb, _, _)| *mb).collect();
                        let cand = self.inner.collect_p2_candidate_ranges_and_dicts(
                            item.rg_idx,
                            &active_mb_ids,
                            &item.plan,
                            &item.deferred_p1,
                            false,
                            item.p1_l0_end,
                            self.has_payload_proj,
                        )?;
                        if cand.ranges.is_empty() && cand.dict_cols.is_empty() {
                            entries.push((
                                FilteredP2Entry::Ready(Box::new(ActiveRg::new(
                                    item.rg_idx,
                                    item.plan,
                                    BlockCacheReader::Map {
                                        primary: Arc::clone(&p1_cache),
                                        fallback: None,
                                        missing_reason: "missing Phase 1 fetched block",
                                        overflow_reason: "Phase 1 block key overflow",
                                    },
                                    None,
                                    ActivePhase::Ready(active),
                                    retained_chunks,
                                ))),
                                0,
                            ));
                        } else {
                            let p2_l0_key = if cand.l0_needed {
                                Some((rg.l0_payload_offset, item.p1_l0_end))
                            } else {
                                None
                            };
                            let p2_bytes = cand.bytes.saturating_add(
                                self.inner
                                    .uncached_non_inline_lazy_dict_bytes(&cand.dict_cols),
                            );
                            entries.push((
                                FilteredP2Entry::NeedsP2(FilteredWaveP2Item {
                                    rg_idx: item.rg_idx,
                                    plan: item.plan,
                                    p1_cache: Arc::clone(&p1_cache),
                                    active,
                                    retained_chunks,
                                    p2_ranges: cand.ranges,
                                    p2_dict_cols: cand.dict_cols,
                                    p2_l0_key,
                                }),
                                p2_bytes,
                            ));
                        }
                    }
                }

                let mut iter = entries.into_iter().peekable();
                while let Some((FilteredP2Entry::Ready(_), _)) = iter.peek() {
                    if let Some((FilteredP2Entry::Ready(rg), _)) = iter.next() {
                        self.queued_active_rgs.push_back(*rg);
                    }
                }
                let mut cur_entries: Vec<FilteredP2Entry> = Vec::new();
                let mut cur_bytes = 0u64;
                for (entry, entry_bytes) in iter {
                    if matches!(&entry, FilteredP2Entry::NeedsP2(_))
                        && cur_entries
                            .iter()
                            .any(|e| matches!(e, FilteredP2Entry::NeedsP2(_)))
                        && cur_bytes.saturating_add(entry_bytes) > IO_WAVE_MAX_BYTES
                    {
                        self.pending_p2_waves.push_back(FilteredP2Wave {
                            entries: std::mem::take(&mut cur_entries),
                        });
                        cur_bytes = 0;
                    }
                    cur_bytes = cur_bytes.saturating_add(entry_bytes);
                    cur_entries.push(entry);
                }
                if !cur_entries.is_empty() {
                    self.pending_p2_waves.push_back(FilteredP2Wave {
                        entries: cur_entries,
                    });
                }
                Ok((ScanState::NextRg, None))
            }
            FilteredWaveRun::Wave2(p2_wave) => {
                let mut wave_p2_ranges = Vec::new();
                let mut seen_ranges = HashSet::new();
                let mut wave_p2_dicts = Vec::new();
                let mut seen_dicts = HashSet::new();
                for entry in &p2_wave.entries {
                    if let FilteredP2Entry::NeedsP2(item) = entry {
                        push_dedup_ranges(&mut wave_p2_ranges, &mut seen_ranges, &item.p2_ranges);
                        push_dedup_cols(&mut wave_p2_dicts, &mut seen_dicts, &item.p2_dict_cols);
                    }
                }
                let lazy = self.lazy_wave_ranges(&[], &[], &wave_p2_dicts)?;
                let mut wanted = wave_p2_ranges.clone();
                wanted.extend(lazy);
                if let Some(pending) = self.cetra_wave(&wanted, false)? {
                    self.pending = Some(pending);
                    return Ok((
                        ScanState::FilteredWave(Box::new(FilteredWaveRun::Wave2(p2_wave))),
                        Some(Emit::Need),
                    ));
                }

                let p2_cache = Arc::new(self.inner.fetch_blocks_and_lazy(
                    &wave_p2_ranges,
                    &[],
                    &[],
                    &wave_p2_dicts,
                )?);
                self.staged_cetra.clear_staged();

                for entry in p2_wave.entries {
                    match entry {
                        FilteredP2Entry::Ready(active_rg) => {
                            self.queued_active_rgs.push_back(*active_rg);
                        }
                        FilteredP2Entry::NeedsP2(item) => {
                            let l0_parsed = match item.p2_l0_key {
                                Some(l0_key) => p2_cache
                                    .get(&l0_key)
                                    .or_else(|| item.p1_cache.get(&l0_key))
                                    .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                                    .transpose()?,
                                None => None,
                            };
                            self.queued_active_rgs.push_back(ActiveRg::new(
                                item.rg_idx,
                                item.plan,
                                BlockCacheReader::Map {
                                    primary: Arc::clone(&p2_cache),
                                    fallback: Some(item.p1_cache),
                                    missing_reason: "missing Phase 2 fetched block",
                                    overflow_reason: "Phase 2 block key overflow",
                                },
                                l0_parsed,
                                ActivePhase::Ready(item.active),
                                item.retained_chunks,
                            ));
                        }
                    }
                }
                Ok((ScanState::NextRg, None))
            }
        }
    }

    fn step_point_wave_batch(
        &mut self,
        w: Box<PointWaveRun>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let mut wave_spans = Vec::new();
        let mut seen_ranges = HashSet::new();
        let mut wave_dicts = Vec::new();
        let mut seen_dicts = HashSet::new();
        let mut any_eligible_prefetch = false;
        for rg in &w.rgs {
            for span in &rg.point_plan.spans {
                let pair = (span.start, span.end);
                if seen_ranges.insert(pair) {
                    wave_spans.push(pair);
                }
            }
            push_dedup_cols(&mut wave_dicts, &mut seen_dicts, &rg.point_plan.dict_cols);
            any_eligible_prefetch |= rg.eligible_pack_prefetch;
        }
        let lazy = self.lazy_wave_ranges(&[], &[], &wave_dicts)?;
        let mut wanted = wave_spans.clone();
        wanted.extend(lazy);
        if let Some(pending) = self.cetra_wave(&wanted, any_eligible_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::PointWave(w), Some(Emit::Need)));
        }

        let fetched = self
            .inner
            .fetch_blocks_and_lazy(&wave_spans, &[], &[], &wave_dicts)?;
        self.inner
            .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
        self.staged_cetra.clear_staged();

        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let subs = Arc::clone(&self.resolved_subs);

        for rg in w.rgs {
            let (block_reader, l0_parsed) =
                build_point_block_reader_and_l0(&rg.point_plan, &fetched)?;
            if self.has_payload_proj {
                let retained = RetainedPackChunks::default();
                let mut active: VecDeque<ActiveMiniBlock> =
                    VecDeque::with_capacity(rg.surviving.len());
                for &mb_idx in &rg.surviving {
                    check_cancel(cancel)?;
                    let (mask, decoded_p1) = self.inner.eval_phase1_mb(
                        rg.rg_idx,
                        mb_idx,
                        &rg.plan,
                        &self.proj_payload_cols,
                        self.time_col_idx,
                        &self.time_range,
                        &lookup_refs,
                        &pred_refs,
                        &self.resolved_filter_exprs,
                        &subs,
                        &self.dict_sub_bitmaps,
                        l0_parsed.as_deref(),
                        &block_reader,
                        self.read_threads,
                        &retained,
                        None,
                        cancel,
                    )?;
                    if mask.count_ones() > 0 {
                        active.push_back((mb_idx, mask, decoded_p1));
                    }
                }
                if active.is_empty() {
                    continue;
                }
                self.queued_active_rgs.push_back(ActiveRg::new(
                    rg.rg_idx,
                    rg.plan,
                    block_reader,
                    l0_parsed,
                    ActivePhase::Ready(active),
                    retained.into_map(),
                ));
            } else {
                self.queued_active_rgs.push_back(ActiveRg::new(
                    rg.rg_idx,
                    rg.plan,
                    block_reader,
                    l0_parsed,
                    ActivePhase::Point(rg.surviving.into()),
                    HashMap::new(),
                ));
            }
        }
        Ok((ScanState::NextRg, None))
    }

    fn step_sub_wave_stage(
        &mut self,
        run: Box<SubWaveStageRun>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        if let Some(pending) = self.cetra_wave(&run.wanted_ranges, run.eligible_pack_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::SubWaveStage(run), Some(Emit::Need)));
        }
        // Keep `staged_cetra` intact so `RgWave1` for each RG in `run.rgs` hits 100% staged bytes.
        for open in run.rgs {
            self.queued_sub_wave.push_back(open);
        }
        Ok((ScanState::NextRg, None))
    }

    /// Whether State 2 runs for `rg_idx` (reference `rg_pruned_by_external_packs` with
    /// `allow_open_packs`, mod.rs 738-746, plus the Q5 short-needle skip in `pre_probe_disjuncts`).
    fn pre_wave1_probe_applies(&self, rg_idx: usize, allow_pre_wave1_pack_open: bool) -> bool {
        allow_pre_wave1_pack_open
            && !self.resolved_subs.is_empty()
            && !self.meta.schema_meta.pack_ids.is_empty()
            && self.inner.has_pack_source()
            && self
                .meta
                .rg_dir
                .get(rg_idx)
                .is_some_and(|rg| rg.l0_payload_len == 0)
    }

    /// The disjuncts of `clause` that can prune the row group (mod.rs 751-783): `None` when the
    /// clause cannot prune (a non-external target, or an inline-payload block), else the needles
    /// of the targets with a non-null block.
    fn pre_probe_disjuncts(
        &self,
        rg_idx: usize,
        surviving: &[usize],
        clause: &[ResolvedSubTarget],
    ) -> Result<Option<Disjuncts>, FormatError> {
        let mut out = Vec::new();
        for target in clause {
            let cidx = target.phys_col;
            if self.meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload {
                return Ok(None);
            }
            let mut has_non_null = false;
            for &mb in surviving {
                let blk = self.rg_blocks_at(cidx, rg_idx, mb)?;
                if blk.encoding == Encoding::ConstNull
                    || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0
                {
                    continue;
                }
                if blk.encoding != Encoding::PayloadRefs
                    || (blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0
                {
                    return Ok(None);
                }
                has_non_null = true;
            }
            if has_non_null {
                out.push((target.query.needle.clone(), target.query.case_insensitive));
            }
        }
        Ok(Some(out))
    }

    /// The end of State 2 without a clause pruning the row group: the reference's final cached
    /// check, then the Wave-1 plan.
    fn pre_probe_unpruned(
        &mut self,
        rg_idx: usize,
        surviving: Vec<usize>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        if self
            .inner
            .rg_pruned_by_external_packs(rg_idx, &surviving, &subs, false)?
        {
            return Ok((ScanState::NextRg, None));
        }
        self.finish_next_rg(rg_idx, surviving)
    }

    /// State 2 of a filtered row group: pruned goes to `NextRg` with no Wave-1 I/O, unpruned runs
    /// the row group's own checks and Wave 1.
    fn step_pre_probe(
        &mut self,
        mut p: Box<PreProbe>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        match self.run_pre_probe(&mut p, cancel)? {
            ProbeOut::Need => Ok((ScanState::PrePlanPackShortCircuit(p), Some(Emit::Need))),
            ProbeOut::Pruned => Ok((ScanState::NextRg, None)),
            ProbeOut::Unpruned => {
                let PreProbe {
                    rg_idx, surviving, ..
                } = *p;
                self.pre_probe_unpruned(rg_idx, surviving)
            }
            ProbeOut::MissingPack => {
                let PreProbe {
                    rg_idx, surviving, ..
                } = *p;
                self.finish_next_rg(rg_idx, surviving)
            }
        }
    }

    /// Runs State 2 as far as its bytes are staged, mutating `p` in place. The caller resumes it
    /// with the same `p` after a feed when it returns [`ProbeOut::Need`].
    fn run_pre_probe(
        &mut self,
        p: &mut PreProbe,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<ProbeOut, FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        if matches!(p.step, ProbeStep::Analyse)
            && self.inner.rg_pruned_by_external_packs(
                p.rg_idx,
                &p.surviving,
                &subs[p.clause..],
                false,
            )?
        {
            return Ok(ProbeOut::Pruned);
        }
        loop {
            check_cancel(cancel)?;
            let Some(clause) = subs.get(p.clause) else {
                return Ok(ProbeOut::Unpruned);
            };
            if clause.is_empty() {
                p.clause += 1;
                p.step = ProbeStep::Analyse;
                continue;
            }
            match p.step {
                ProbeStep::Analyse => {
                    let Some(disjs) = self.pre_probe_disjuncts(p.rg_idx, &p.surviving, clause)?
                    else {
                        p.clause += 1;
                        continue;
                    };
                    if disjs.is_empty() {
                        // Reference `active_disjuncts.is_empty()`: pruned with no I/O.
                        return Ok(ProbeOut::Pruned);
                    }
                    // Q5: a clause with a needle under 3 bytes cannot short-circuit, so no pack opens.
                    if disjs.iter().any(|(needle, _)| needle.len() < 3) {
                        p.clause += 1;
                        continue;
                    }
                    if rg_any_hint_lacks_trigram(&self.meta, p.rg_idx) {
                        p.clause += 1;
                        continue;
                    }
                    p.step = ProbeStep::OpenPacks;
                }
                ProbeStep::OpenPacks => {
                    let rg = &self.meta.rg_dir[p.rg_idx];
                    let pack_ids: Vec<[u8; 16]> = self
                        .meta
                        .schema_meta
                        .pack_ids
                        .iter()
                        .enumerate()
                        .filter(|&(idx, _)| rg.may_ref_pack(idx))
                        .map(|(_, &pack_id)| pack_id)
                        .collect();
                    match self.open_packs_batch(&pack_ids)? {
                        // Reference `Err(MissingPack) => return Ok(false)`: no further clause is probed.
                        PackOpenBatchOut::Missing(_) => return Ok(ProbeOut::MissingPack),
                        PackOpenBatchOut::Need => return Ok(ProbeOut::Need),
                        PackOpenBatchOut::Ready => {
                            p.step = ProbeStep::Check { disj: 0, pack: 0 };
                        }
                    }
                }
                ProbeStep::Check { disj, pack } => {
                    let Some(disjs) = self.pre_probe_disjuncts(p.rg_idx, &p.surviving, clause)?
                    else {
                        p.clause += 1;
                        p.step = ProbeStep::Analyse;
                        continue;
                    };
                    let Some((needle, ci)) = disjs.get(disj) else {
                        // Every disjunct short-circuits every pack: the row group is pruned.
                        return Ok(ProbeOut::Pruned);
                    };
                    if pack == 0 {
                        let mut clause_failed = false;
                        for (pidx, &pack_id) in self.meta.schema_meta.pack_ids.iter().enumerate() {
                            if !self.meta.rg_dir[p.rg_idx].may_ref_pack(pidx) {
                                continue;
                            }
                            let Some((staged, reader)) = self.staged_packs.get_open(pack_id) else {
                                return Err(FormatError::MissingPack { pack_id });
                            };
                            if !postscript_can_short_circuit_needle(
                                reader.postscript(),
                                needle,
                                *ci,
                            ) {
                                clause_failed = true;
                                break;
                            }
                            if reader.toc().cached_trigram_section().is_none() {
                                match reader.plan_trigram_range()? {
                                    None => {
                                        reader.install_trigram_section(None)?;
                                    }
                                    Some(range) => {
                                        if self
                                            .pack_spans_target(
                                                pack_id,
                                                std::slice::from_ref(&range),
                                            )?
                                            .is_none()
                                        {
                                            let bytes = staged.read_range(range)?;
                                            reader.install_trigram_section(Some(&bytes[..]))?;
                                        }
                                    }
                                }
                            }
                            if reader.toc().cached_trigram_section().is_some()
                                && !pack_short_circuits_all(&reader, needle, *ci)?
                            {
                                clause_failed = true;
                                break;
                            }
                        }
                        if clause_failed {
                            p.clause += 1;
                            p.step = ProbeStep::Analyse;
                            continue;
                        }
                    }
                    let Some(&pack_id) = self.meta.schema_meta.pack_ids.get(pack) else {
                        p.step = ProbeStep::Check {
                            disj: disj + 1,
                            pack: 0,
                        };
                        continue;
                    };
                    if !self.meta.rg_dir[p.rg_idx].may_ref_pack(pack) {
                        p.step = ProbeStep::Check {
                            disj,
                            pack: pack + 1,
                        };
                        continue;
                    }
                    let Some((_, reader)) = self.staged_packs.get_open(pack_id) else {
                        return Err(FormatError::MissingPack { pack_id });
                    };
                    // The clause fails at the first (disjunct, pack) that does not short-circuit.
                    if !postscript_can_short_circuit_needle(reader.postscript(), needle, *ci) {
                        p.clause += 1;
                        p.step = ProbeStep::Analyse;
                        continue;
                    }
                    if reader.toc().cached_trigram_section().is_none()
                        && self.stage_trigram(pack_id)?
                    {
                        p.step = ProbeStep::Check { disj, pack };
                        return Ok(ProbeOut::Need);
                    }
                    if !pack_short_circuits_all(&reader, needle, *ci)? {
                        p.clause += 1;
                        p.step = ProbeStep::Analyse;
                        continue;
                    }
                    p.step = ProbeStep::Check {
                        disj,
                        pack: pack + 1,
                    };
                }
            }
        }
    }

    /// Wave 1 of the current row group, dispatched by mode (`open_rg_point`,
    /// `open_rg_unfiltered` and `open_rg_filtered_scan`).
    fn step_rg_wave1(
        &mut self,
        open: Box<RgOpen>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        if self.mode == CoalesceMode::Point {
            self.step_point_wave(open, cancel)
        } else if !self.has_filters {
            self.step_unfiltered_wave(open)
        } else {
            self.step_filtered_wave1(open, cancel)
        }
    }

    /// Branch A: bounded coalesced spans over needed blocks (`open_rg_point`).
    fn step_point_wave(
        &mut self,
        open: Box<RgOpen>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let rg_idx = open.rg_idx;
        let plan = Arc::clone(&open.plan);
        let point_plan = plan_point_rg(
            &self.meta,
            rg_idx,
            &open.surviving,
            &plan,
            self.is_remote,
            self.staged_cetra.retained_tail_start(),
        )?;

        let eligible_for_pack_prefetch = !self.resolved_lookups.is_empty()
            && self.has_non_null_payload(rg_idx, &open.surviving)?;

        let point_span_pairs: Vec<(u64, u64)> =
            point_plan.spans.iter().map(|r| (r.start, r.end)).collect();
        let lazy = self.lazy_wave_ranges(&[], &[], &point_plan.dict_cols)?;
        let mut wanted = point_span_pairs.clone();
        wanted.extend(lazy);
        if let Some(pending) = self.cetra_wave(&wanted, eligible_for_pack_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::RgWave1(open), Some(Emit::Need)));
        }

        let fetched =
            self.inner
                .fetch_blocks_and_lazy(&point_span_pairs, &[], &[], &point_plan.dict_cols)?;
        self.inner
            .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
        let (block_reader, l0_parsed) = build_point_block_reader_and_l0(&point_plan, &fetched)?;

        let RgOpen {
            rg_idx,
            surviving,
            plan,
        } = *open;
        if self.has_payload_proj && !self.has_payload_sub && self.remaining_limit.is_none() {
            let lookup_refs: Vec<(usize, &IdLookup)> = self
                .resolved_lookups
                .iter()
                .map(|(c, lk)| (*c, lk))
                .collect();
            let pred_refs: Vec<(usize, &Predicate)> =
                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
            let subs = Arc::clone(&self.resolved_subs);
            let retained = RetainedPackChunks::default();
            let mut active: VecDeque<ActiveMiniBlock> = VecDeque::with_capacity(surviving.len());
            for &mb_idx in &surviving {
                check_cancel(cancel)?;
                let (mask, decoded_p1) = self.inner.eval_phase1_mb(
                    rg_idx,
                    mb_idx,
                    &plan,
                    &self.proj_payload_cols,
                    self.time_col_idx,
                    &self.time_range,
                    &lookup_refs,
                    &pred_refs,
                    &self.resolved_filter_exprs,
                    &subs,
                    &self.dict_sub_bitmaps,
                    l0_parsed.as_deref(),
                    &block_reader,
                    self.read_threads,
                    &retained,
                    None,
                    cancel,
                )?;
                if mask.count_ones() > 0 {
                    active.push_back((mb_idx, mask, decoded_p1));
                }
            }
            if active.is_empty() {
                return Ok((ScanState::NextRg, None));
            }
            return Ok((
                ScanState::Active(Box::new(ActiveRg {
                    rg_idx,
                    plan,
                    block_reader,
                    l0_parsed,
                    phase: ActivePhase::Ready(active),
                    current: None,
                    multi: None,
                    retained_chunks: retained.into_map(),
                    current_retained: None,
                    multi_retained: None,
                    sub_eval: None,
                })),
                None,
            ));
        }
        Ok((
            ScanState::Active(Box::new(ActiveRg {
                rg_idx,
                plan,
                block_reader,
                l0_parsed,
                phase: ActivePhase::Point(surviving.into()),
                current: None,
                multi: None,
                retained_chunks: HashMap::new(),
                current_retained: None,
                multi_retained: None,
                sub_eval: None,
            })),
            None,
        ))
    }

    /// Branch B: every projected block in one wave (`open_rg_unfiltered`).
    fn step_unfiltered_wave(
        &mut self,
        open: Box<RgOpen>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let rg_idx = open.rg_idx;
        let plan = Arc::clone(&open.plan);
        let UnfilteredRgIo {
            ranges,
            rg_bytes: _rg_bytes,
            l0_span,
            dict_cols,
            eligible_pack_prefetch: eligible_for_pack_prefetch,
        } = self.build_unfiltered_rg_io(rg_idx, &open.surviving, &plan)?;

        let lazy = self.lazy_wave_ranges(&[], &[], &dict_cols)?;
        let mut wanted = ranges.clone();
        wanted.extend(lazy);
        if let Some(pending) = self.cetra_wave(&wanted, eligible_for_pack_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::RgWave1(open), Some(Emit::Need)));
        }

        let cache = Arc::new(
            self.inner
                .fetch_blocks_and_lazy(&ranges, &[], &[], &dict_cols)?,
        );
        let l0_parsed = match l0_span {
            Some(key) => cache
                .get(&key)
                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                .transpose()?,
            None => None,
        };

        let mut active_mbs: VecDeque<ActiveMiniBlock> =
            VecDeque::with_capacity(open.surviving.len());
        let mut active_rows = 0usize;
        for &mb_idx in &open.surviving {
            let mut mask =
                Bitmap::new_ones(self.rg_blocks_at(0, rg_idx, mb_idx)?.row_count as usize);
            let hits = mask.len();
            if hits == 0 {
                continue;
            }
            if let Some(lim) = self.remaining_limit {
                let rem = lim.saturating_sub(active_rows);
                if rem == 0 {
                    break;
                }
                if hits > rem {
                    trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                    active_mbs.push_back((mb_idx, mask, HashMap::new()));
                    break;
                }
                active_rows = active_rows.saturating_add(hits);
                active_mbs.push_back((mb_idx, mask, HashMap::new()));
                if active_rows >= lim {
                    break;
                }
            } else {
                active_rows = active_rows.saturating_add(hits);
                active_mbs.push_back((mb_idx, mask, HashMap::new()));
            }
        }

        Ok((
            ScanState::Active(Box::new(ActiveRg {
                rg_idx,
                plan,
                block_reader: BlockCacheReader::Map {
                    primary: cache,
                    fallback: None,
                    missing_reason: "missing unfiltered Scan fetched block",
                    overflow_reason: "Scan block key overflow",
                },
                l0_parsed,
                phase: ActivePhase::Ready(active_mbs),
                current: None,
                multi: None,
                retained_chunks: HashMap::new(),
                current_retained: None,
                multi_retained: None,
                sub_eval: None,
            })),
            None,
        ))
    }

    /// Branch C, Phase 1: narrow-filter blocks (plus a folded Phase 2 on remote readers), then
    /// the narrow filters per mini-block (`open_rg_filtered_scan`). With payload substrings the
    /// mini-blocks go to State 5 (`step_wave1_followup`) instead.
    fn step_filtered_wave1(
        &mut self,
        open: Box<RgOpen>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let rg_idx = open.rg_idx;
        let plan = Arc::clone(&open.plan);
        let subs = Arc::clone(&self.resolved_subs);
        let rg = self.meta.rg_dir.get(rg_idx).ok_or(FormatError::Corrupt {
            reason: "scan row group index out of bounds",
        })?;

        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();

        let deferred_p1 = if self.remaining_limit.is_none() {
            self.inner.collect_deferred_p1_cols(
                rg_idx,
                &open.surviving,
                &plan,
                &self.proj_payload_cols,
                self.has_payload_sub,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
            )
        } else {
            HashSet::new()
        };

        let FilteredP1RgIo {
            mut p1_ranges,
            p1_bytes,
            p1_raw_bytes: _p1_raw_bytes,
            p1_l0_needed,
            p1_l0_end,
            mut p1_dict_cols,
        } = self.build_filtered_p1_rg_io(rg_idx, &open.surviving, &plan, &deferred_p1)?;

        // Remote readers fold the Phase 2 candidates into this wave when they fit. Payload
        // substring search never folds (stream.rs 1097).
        let mut p2_folded = false;
        if self.is_remote && !self.has_payload_sub {
            let cand = self.inner.collect_p2_candidate_ranges_and_dicts(
                rg_idx,
                &open.surviving,
                &plan,
                &deferred_p1,
                p1_l0_needed,
                p1_l0_end,
                self.has_payload_proj,
            )?;
            let cand_dict_bytes = self
                .inner
                .uncached_non_inline_lazy_dict_bytes(&cand.dict_cols);
            let p2_candidate_bytes = cand.bytes.saturating_add(cand_dict_bytes);
            if p2_candidate_bytes > 0
                && p2_candidate_bytes <= REMOTE_SINGLE_WAVE_P2_MAX_BYTES
                && p1_bytes.saturating_add(p2_candidate_bytes) <= IO_WAVE_MAX_BYTES
            {
                p1_ranges.extend_from_slice(&cand.ranges);
                p1_dict_cols.extend_from_slice(&cand.dict_cols);
                p2_folded = true;
            }
        }

        // Pack prefetch with the Phase 1 wave (stream.rs 1121-1135): only for a substring-only
        // request whose payload blocks of this RG are not all null.
        let eligible_for_pack_prefetch =
            self.is_sub_rg_eligible_pack_prefetch(rg_idx, &open.surviving)?;

        let lazy = self.lazy_wave_ranges(&[], &[], &p1_dict_cols)?;
        let mut wanted = p1_ranges.clone();
        wanted.extend(lazy);
        if let Some(pending) = self.cetra_wave(&wanted, eligible_for_pack_prefetch)? {
            self.pending = Some(pending);
            return Ok((ScanState::RgWave1(open), Some(Emit::Need)));
        }

        let p1_cache =
            Arc::new(
                self.inner
                    .fetch_blocks_and_lazy(&p1_ranges, &[], &[], &p1_dict_cols)?,
            );
        self.inner
            .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
        let l0_from_p1 = if p1_l0_needed {
            p1_cache
                .get(&(rg.l0_payload_offset, p1_l0_end))
                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                .transpose()?
        } else {
            None
        };
        let p1_reader = BlockCacheReader::Map {
            primary: Arc::clone(&p1_cache),
            fallback: None,
            missing_reason: "missing Phase 1 fetched block",
            overflow_reason: "Phase 1 block key overflow",
        };

        if self.has_payload_sub {
            // Reference dispatch (stream.rs 1168): one CNF pass over all surviving mini-blocks only
            // without a limit and with at least two of them.
            let mode = if self.remaining_limit.is_none() && open.surviving.len() >= 2 {
                FollowupMode::Batched
            } else {
                FollowupMode::PerMb
            };
            let RgOpen {
                rg_idx,
                surviving,
                plan,
            } = *open;
            return Ok((
                ScanState::RgWave1Followup(Box::new(Wave1Followup {
                    rg_idx,
                    plan,
                    p1_cache,
                    p1_reader,
                    l0_from_p1,
                    p1_l0_needed,
                    p1_l0_end,
                    deferred_p1,
                    retained: RetainedPackChunks::default(),
                    mode,
                    eval: None,
                    queue: surviving.into(),
                    active: VecDeque::new(),
                    active_rows: 0,
                })),
                None,
            ));
        }

        let retained = RetainedPackChunks::default();
        let mut active: VecDeque<ActiveMiniBlock> = VecDeque::new();
        let mut active_rows = 0usize;
        for &mb_idx in &open.surviving {
            check_cancel(cancel)?;
            let (mut mask, decoded_p1) = self.inner.eval_phase1_mb(
                rg_idx,
                mb_idx,
                &plan,
                &self.proj_payload_cols,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
                None,
                &p1_reader,
                self.read_threads,
                &retained,
                None,
                cancel,
            )?;
            let hits = mask.count_ones();
            if hits == 0 {
                continue;
            }
            if let Some(lim) = self.remaining_limit {
                let rem = lim.saturating_sub(active_rows);
                if rem == 0 {
                    break;
                }
                if hits > rem {
                    trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                    active.push_back((mb_idx, mask, decoded_p1));
                    break;
                }
                active_rows = active_rows.saturating_add(hits);
                active.push_back((mb_idx, mask, decoded_p1));
                if active_rows >= lim {
                    break;
                }
            } else {
                active_rows = active_rows.saturating_add(hits);
                active.push_back((mb_idx, mask, decoded_p1));
            }
        }
        if active.is_empty() {
            return Ok((ScanState::NextRg, None));
        }

        let RgOpen { rg_idx, .. } = *open;
        Ok((
            ScanState::RgWave2(Box::new(RgFiltered {
                rg_idx,
                plan,
                active,
                p1_cache,
                p2_folded,
                deferred_p1,
                p1_l0_end,
                l0_from_p1,
                p1_l0_needed,
                retained_chunks: HashMap::new(),
            })),
            None,
        ))
    }

    /// Branch C, Phase 2: the remaining projected blocks of the surviving mini-blocks
    /// (`CetraScanIter` Wave 2).
    fn step_rg_wave2(
        &mut self,
        filtered: RgFiltered,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let RgFiltered {
            rg_idx,
            plan,
            active,
            p1_cache,
            p2_folded,
            deferred_p1,
            p1_l0_end,
            l0_from_p1,
            p1_l0_needed,
            retained_chunks,
        } = filtered;
        let rg = self.meta.rg_dir.get(rg_idx).ok_or(FormatError::Corrupt {
            reason: "scan row group index out of bounds",
        })?;

        let p2_cache: Arc<HashMap<(u64, u64), Bytes>> = if p2_folded {
            Arc::new(HashMap::new())
        } else {
            let active_ids: Vec<usize> = active.iter().map(|m| m.0).collect();
            let cand = self.inner.collect_p2_candidate_ranges_and_dicts(
                rg_idx,
                &active_ids,
                &plan,
                &deferred_p1,
                p1_l0_needed,
                p1_l0_end,
                self.has_payload_proj,
            )?;
            let lazy = self.lazy_wave_ranges(&[], &[], &cand.dict_cols)?;
            let mut wanted = cand.ranges.clone();
            wanted.extend(lazy);
            if let Some(pending) = self.cetra_wave(&wanted, false)? {
                self.pending = Some(pending);
                let filtered = Box::new(RgFiltered {
                    rg_idx,
                    plan,
                    active,
                    p1_cache,
                    p2_folded,
                    deferred_p1,
                    p1_l0_end,
                    l0_from_p1,
                    p1_l0_needed,
                    retained_chunks,
                });
                return Ok((ScanState::RgWave2(filtered), Some(Emit::Need)));
            }
            Arc::new(
                self.inner
                    .fetch_blocks_and_lazy(&cand.ranges, &[], &[], &cand.dict_cols)?,
            )
        };

        // The L0 payload comes from Phase 1 when State 5 needed it, else from Phase 2 (stream.rs 1249).
        let l0_key = (rg.l0_payload_offset, p1_l0_end);
        let p2_l0_needed = rg.l0_payload_len > 0 && !p1_l0_needed && self.has_payload_proj;
        let l0_from_p2 = if p2_l0_needed {
            p2_cache
                .get(&l0_key)
                .or_else(|| p1_cache.get(&l0_key))
                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                .transpose()?
        } else {
            None
        };
        let l0_parsed = l0_from_p1.or(l0_from_p2);

        Ok((
            ScanState::Active(Box::new(ActiveRg {
                rg_idx,
                plan,
                block_reader: BlockCacheReader::Map {
                    primary: p2_cache,
                    fallback: Some(p1_cache),
                    missing_reason: "missing Phase 2 fetched block",
                    overflow_reason: "Phase 2 block key overflow",
                },
                l0_parsed,
                phase: ActivePhase::Ready(active),
                current: None,
                multi: None,
                retained_chunks,
                current_retained: None,
                multi_retained: None,
                sub_eval: None,
            })),
            None,
        ))
    }

    /// Yields the next mini-block of an active row group (`next_mb_from_active_rg`).
    fn step_active(
        &mut self,
        mut cur: Box<ActiveRg>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        if self.has_payload_proj
            && matches!(cur.phase, ActivePhase::Ready(_))
            && let ActivePhase::Ready(queue) = std::mem::replace(
                &mut cur.phase,
                ActivePhase::ReadyPayload(ReadyPayloadStage::Done),
            )
        {
            cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::Unplanned {
                mbs: queue.into(),
                refs_decoded: false,
            });
        }
        if matches!(cur.phase, ActivePhase::ReadyPayload(_)) {
            return match self.step_ready_payload(&mut cur, cancel)? {
                ReadyPayloadOut::Need => Ok((ScanState::Active(cur), Some(Emit::Need))),
                ReadyPayloadOut::Batch { batch, first_row } => Ok((
                    ScanState::Active(cur),
                    Some(Emit::Batch { batch, first_row }),
                )),
                ReadyPayloadOut::Done => Ok((ScanState::NextRg, None)),
            };
        }
        loop {
            check_cancel(cancel)?;
            if cur.current.is_none() {
                match self.next_active_mb(&mut cur, cancel)? {
                    NextMb::Mb(mb, retained) => {
                        cur.current = Some(mb);
                        cur.current_retained = retained;
                    }
                    NextMb::None => return Ok((ScanState::NextRg, None)),
                    NextMb::Need => return Ok((ScanState::Active(cur), Some(Emit::Need))),
                }
            }
            if !self.has_payload_proj {
                let Some(mb) = cur.current.take() else {
                    return Ok((ScanState::NextRg, None));
                };
                cur.current_retained = None;
                let first_row = self.first_row(cur.rg_idx, mb.0)?;
                let mut batches = self.inner.materialize_phase2_mbs(
                    cur.rg_idx,
                    vec![mb],
                    &cur.plan,
                    &self.proj_indices,
                    &self.proj_schema,
                    &self.map_proj_by_col,
                    &self.projected_structs,
                    &ResolvedChunks::empty(),
                    &cur.block_reader,
                    self.read_threads,
                )?;
                match batches.pop() {
                    Some(batch) => {
                        return Ok((
                            ScanState::Active(cur),
                            Some(Emit::Batch { batch, first_row }),
                        ));
                    }
                    None => continue,
                }
            }
            match self.payload_step(&mut cur)? {
                PayloadOut::Need => return Ok((ScanState::Active(cur), Some(Emit::Need))),
                PayloadOut::Batch { batch, first_row } => {
                    return Ok((
                        ScanState::Active(cur),
                        Some(Emit::Batch { batch, first_row }),
                    ));
                }
                PayloadOut::Empty => continue,
            }
        }
    }

    /// Next mini-block to materialize. Point mode evaluates the narrow filters and the payload
    /// substrings here (`next_mb_from_active_rg`, stream.rs 1363-1402).
    fn next_active_mb(
        &mut self,
        cur: &mut ActiveRg,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<NextMb, FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        loop {
            check_cancel(cancel)?;
            match &mut cur.phase {
                ActivePhase::Ready(queue) => {
                    return Ok(match queue.pop_front() {
                        Some(mb) => NextMb::Mb(mb, None),
                        None => NextMb::None,
                    });
                }
                ActivePhase::ReadyPayload(_) => return Ok(NextMb::None),
                ActivePhase::Point(queue) => {
                    if cur.sub_eval.is_none() {
                        let Some(mb_idx) = queue.pop_front() else {
                            return Ok(NextMb::None);
                        };
                        if !self.has_payload_sub {
                            let retained = RetainedPackChunks::default();
                            let lookup_refs: Vec<(usize, &IdLookup)> = self
                                .resolved_lookups
                                .iter()
                                .map(|(c, lk)| (*c, lk))
                                .collect();
                            let pred_refs: Vec<(usize, &Predicate)> =
                                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
                            let (mut mask, decoded_p1) = self.inner.eval_phase1_mb(
                                cur.rg_idx,
                                mb_idx,
                                &cur.plan,
                                &self.proj_payload_cols,
                                self.time_col_idx,
                                &self.time_range,
                                &lookup_refs,
                                &pred_refs,
                                &self.resolved_filter_exprs,
                                &subs,
                                &self.dict_sub_bitmaps,
                                cur.l0_parsed.as_deref(),
                                &cur.block_reader,
                                self.read_threads,
                                &retained,
                                None,
                                cancel,
                            )?;
                            let hits = mask.count_ones();
                            if hits == 0 {
                                continue;
                            }
                            if let Some(rem) = self.remaining_limit
                                && hits > rem
                            {
                                trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                            }
                            return Ok(NextMb::Mb((mb_idx, mask, decoded_p1), None));
                        }
                        let (mask, decoded_p1) = {
                            let lookup_refs: Vec<(usize, &IdLookup)> = self
                                .resolved_lookups
                                .iter()
                                .map(|(c, lk)| (*c, lk))
                                .collect();
                            let pred_refs: Vec<(usize, &Predicate)> =
                                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
                            self.inner.eval_phase1_mb_narrow(
                                cur.rg_idx,
                                mb_idx,
                                &cur.plan,
                                self.time_col_idx,
                                &self.time_range,
                                &lookup_refs,
                                &pred_refs,
                                &self.resolved_filter_exprs,
                                &subs,
                                &self.dict_sub_bitmaps,
                                &cur.block_reader,
                                None,
                            )?
                        };
                        if mask.all_zeros() {
                            continue;
                        }
                        cur.sub_eval = Some(Box::new(PointEval {
                            eval: SubEval::new(vec![(mb_idx, mask, decoded_p1)]),
                            retained: RetainedPackChunks::default(),
                        }));
                    }
                    let Some(pe) = cur.sub_eval.as_mut() else {
                        return Err(FormatError::Corrupt {
                            reason: "point substring evaluation missing",
                        });
                    };
                    let PointEval { eval, retained } = &mut **pe;
                    let proj_payload_cols = Arc::clone(&self.proj_payload_cols);
                    let ctx = SubCtx {
                        rg_idx: cur.rg_idx,
                        read_block: &cur.block_reader,
                        l0_local: cur.l0_parsed.as_deref(),
                        retained: &*retained,
                        cr01_allowed: false,
                        proj_payload_cols: &proj_payload_cols,
                    };
                    if let SubOut::Need = self.step_sub_eval(eval, &ctx, cancel)? {
                        return Ok(NextMb::Need);
                    }
                    let Some(mut pe) = cur.sub_eval.take() else {
                        return Err(FormatError::Corrupt {
                            reason: "point substring evaluation missing",
                        });
                    };
                    let Some((mb_idx, mut mask, decoded_p1)) = pe.eval.active.pop() else {
                        continue;
                    };
                    let hits = mask.count_ones();
                    if hits == 0 {
                        continue;
                    }
                    if let Some(rem) = self.remaining_limit
                        && hits > rem
                    {
                        trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                    }
                    return Ok(NextMb::Mb(
                        (mb_idx, mask, decoded_p1),
                        Some(pe.retained.into_map()),
                    ));
                }
            }
        }
    }

    /// Runs State 5 of `f` as far as its bytes are staged, in its mode. `SubOut::Need` leaves
    /// `self.pending` set; the caller re-enters with the same `f`. `proj_payload_cols` is the
    /// projected list that `any_projected` reads: empty for top_k (reference top_k.rs 1506).
    fn drive_followup(
        &mut self,
        f: &mut Wave1Followup,
        proj_payload_cols: &[usize],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<SubOut, FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        match f.mode {
            FollowupMode::PerMb => self.followup_per_mb(f, &subs, proj_payload_cols, cancel),
            FollowupMode::Batched => self.followup_batched(f, &subs, proj_payload_cols, cancel),
        }
    }

    /// State 5: payload substring search of a filtered row group, after Wave 1 (`PerMb` and
    /// `Batched` mode, stream.rs 1168-1240).
    fn step_wave1_followup(
        &mut self,
        mut f: Box<Wave1Followup>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let proj_payload_cols = Arc::clone(&self.proj_payload_cols);
        if let SubOut::Need = self.drive_followup(&mut f, &proj_payload_cols, cancel)? {
            return Ok((ScanState::RgWave1Followup(f), Some(Emit::Need)));
        }

        let Wave1Followup {
            rg_idx,
            plan,
            p1_cache,
            l0_from_p1,
            p1_l0_needed,
            p1_l0_end,
            deferred_p1,
            retained,
            active,
            ..
        } = *f;
        if active.is_empty() {
            return Ok((ScanState::NextRg, None));
        }
        Ok((
            ScanState::RgWave2(Box::new(RgFiltered {
                rg_idx,
                plan,
                active,
                p1_cache,
                p2_folded: false,
                deferred_p1,
                p1_l0_end,
                l0_from_p1,
                p1_l0_needed,
                retained_chunks: retained.into_map(),
            })),
            None,
        ))
    }

    /// The narrow (non-payload) stage of one mini-block (reference `eval_phase1_mb_narrow`,
    /// eval.rs 1311). Reads only staged Phase 1 blocks.
    fn narrow_mb(
        &self,
        f: &Wave1Followup,
        mb_idx: usize,
        subs: &[Vec<ResolvedSubTarget>],
    ) -> Result<ActiveMiniBlock, FormatError> {
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let (mask, decoded_p1) = self.inner.eval_phase1_mb_narrow(
            f.rg_idx,
            mb_idx,
            &f.plan,
            self.time_col_idx,
            &self.time_range,
            &lookup_refs,
            &pred_refs,
            &self.resolved_filter_exprs,
            subs,
            &self.dict_sub_bitmaps,
            &f.p1_reader,
            None,
        )?;
        Ok((mb_idx, mask, decoded_p1))
    }

    /// The row limit of State 5's `PerMb` loop. top_k has none: its `remaining_limit` is the
    /// request's `limit`, which does not apply to the Phase-1 candidates.
    fn followup_limit(&self) -> Option<usize> {
        if self.top_k.is_some() {
            None
        } else {
            self.remaining_limit
        }
    }

    /// State 5, `PerMb` mode: one mini-block at a time, with the limit handling of
    /// `step_filtered_wave1` (reference per-MB loop, stream.rs 1193-1240).
    fn followup_per_mb(
        &mut self,
        f: &mut Wave1Followup,
        subs: &[Vec<ResolvedSubTarget>],
        proj_payload_cols: &[usize],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<SubOut, FormatError> {
        loop {
            check_cancel(cancel)?;
            if f.eval.is_none() {
                let Some(mb_idx) = f.queue.pop_front() else {
                    break;
                };
                let mb = self.narrow_mb(f, mb_idx, subs)?;
                if mb.1.all_zeros() {
                    continue;
                }
                f.eval = Some(Box::new(SubEval::new(vec![mb])));
            }
            let Some(ev) = f.eval.as_mut() else {
                return Err(FormatError::Corrupt {
                    reason: "substring evaluation missing",
                });
            };
            let ctx = SubCtx {
                rg_idx: f.rg_idx,
                read_block: &f.p1_reader,
                l0_local: f.l0_from_p1.as_deref(),
                retained: &f.retained,
                cr01_allowed: false,
                proj_payload_cols,
            };
            if let SubOut::Need = self.step_sub_eval(ev, &ctx, cancel)? {
                return Ok(SubOut::Need);
            }
            let Some(mut ev) = f.eval.take() else {
                return Err(FormatError::Corrupt {
                    reason: "substring evaluation missing",
                });
            };
            let Some((mb_idx, mut mask, decoded_p1)) = ev.active.pop() else {
                continue;
            };
            let hits = mask.count_ones();
            if hits == 0 {
                continue;
            }
            // The limit handling of `step_filtered_wave1`, applied to the evaluated mini-block.
            if let Some(lim) = self.followup_limit() {
                let rem = lim.saturating_sub(f.active_rows);
                if rem == 0 {
                    f.queue.clear();
                    break;
                }
                if hits > rem {
                    trim_bitmap_mask(&mut mask, rem, self.desc_limit);
                    f.active.push_back((mb_idx, mask, decoded_p1));
                    f.queue.clear();
                    break;
                }
                f.active_rows = f.active_rows.saturating_add(hits);
                f.active.push_back((mb_idx, mask, decoded_p1));
                if f.active_rows >= lim {
                    f.queue.clear();
                    break;
                }
            } else {
                f.active_rows = f.active_rows.saturating_add(hits);
                f.active.push_back((mb_idx, mask, decoded_p1));
            }
        }
        Ok(SubOut::Done)
    }

    /// State 5, `Batched` mode (no limit, at least two surviving mini-blocks): the narrow stage
    /// runs for every surviving mini-block first, then one CNF pass covers all of them (reference
    /// `eval_phase1_mbs_batched_payload`, eval.rs 490-1010; narrow stage eval.rs 509-594).
    /// The mini-blocks are never limited here, since `remaining_limit` is `None`.
    fn followup_batched(
        &mut self,
        f: &mut Wave1Followup,
        subs: &[Vec<ResolvedSubTarget>],
        proj_payload_cols: &[usize],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<SubOut, FormatError> {
        // `f.queue` holds the surviving mini-blocks until the narrow stage has consumed them. It
        // is consumed exactly once, on the first entry (`f.eval` is still `None` then).
        if f.eval.is_none() {
            check_cancel(cancel)?;
            let mut kept: Vec<ActiveMiniBlock> = Vec::new();
            while let Some(mb_idx) = f.queue.pop_front() {
                check_cancel(cancel)?;
                let mb = self.narrow_mb(f, mb_idx, subs)?;
                if mb.1.count_ones() > 0 {
                    kept.push(mb);
                }
            }
            if kept.is_empty() {
                return Ok(SubOut::Done);
            }
            f.eval = Some(Box::new(SubEval::new(kept)));
        }
        let Some(ev) = f.eval.as_mut() else {
            return Err(FormatError::Corrupt {
                reason: "substring evaluation missing",
            });
        };
        let ctx = SubCtx {
            rg_idx: f.rg_idx,
            read_block: &f.p1_reader,
            l0_local: f.l0_from_p1.as_deref(),
            retained: &f.retained,
            cr01_allowed: true,
            proj_payload_cols,
        };
        if let SubOut::Need = self.step_sub_eval(ev, &ctx, cancel)? {
            return Ok(SubOut::Need);
        }
        let Some(mut ev) = f.eval.take() else {
            return Err(FormatError::Corrupt {
                reason: "substring evaluation missing",
            });
        };
        ev.active.retain(|mb| mb.1.count_ones() > 0);
        f.active_rows = ev.active.iter().map(|mb| mb.1.count_ones()).sum();
        f.active = ev.active.into();
        Ok(SubOut::Done)
    }

    /// Runs the CNF substring evaluation of `ev` as far as its bytes are staged (reference
    /// `eval_phase1_mb` clause loop and `eval_phase1_mbs_batched_payload`, see `SubEval`).
    /// `SubOut::Need` leaves `self.pending` set; the caller re-enters with the same state.
    fn step_sub_eval(
        &mut self,
        ev: &mut SubEval,
        ctx: &SubCtx<'_>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<SubOut, FormatError> {
        let subs = Arc::clone(&self.resolved_subs);
        if ev.active.is_empty() {
            return Ok(SubOut::Done);
        }
        while ev.clause < subs.len() {
            let clause = &subs[ev.clause];
            // Narrow-only clauses were already applied by `eval_phase1_mb_narrow` (eval.rs 1056-1058).
            if !clause.iter().any(|t| {
                self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
            }) {
                ev.clause += 1;
                continue;
            }
            let mut cs = match ev.cs.take() {
                Some(cs) => cs,
                None => {
                    let clause_idx = ev.clause;
                    self.clause_state_narrow(ev, ctx, clause_idx, clause)?
                }
            };
            let groups = group_payload_or_disjuncts(&self.meta, clause);
            while cs.group < groups.len() {
                let group = &groups[cs.group];
                match std::mem::replace(&mut cs.gs, GroupState::Fresh) {
                    gs @ (GroupState::Fresh
                    | GroupState::Inline(_)
                    | GroupState::Hoist(_)
                    | GroupState::Cr01Plan(_)
                    | GroupState::Cr01Targets(_)) => {
                        if matches!(gs, GroupState::Fresh) {
                            check_cancel(cancel)?;
                            if cs.remaining.iter().all(Bitmap::all_zeros) {
                                cs.group = groups.len();
                                break;
                            }
                        }
                        match self.group_run(&mut ev.active, &mut cs, group, ctx, cancel, gs)? {
                            GroupRun::Need(next) => {
                                cs.gs = next;
                                ev.cs = Some(cs);
                                return Ok(SubOut::Need);
                            }
                            GroupRun::Skip => cs.group += 1,
                            GroupRun::Search(gs) => cs.gs = GroupState::Search(gs),
                        }
                    }
                    GroupState::Search(mut gs) => {
                        match self.step_substring_batch(&mut gs.batch, ctx, cancel)? {
                            None => {
                                cs.gs = GroupState::Search(gs);
                                ev.cs = Some(cs);
                                return Ok(SubOut::Need);
                            }
                            Some(bms) => {
                                for ((pos, cidx), bm) in gs.entries.iter().zip(bms) {
                                    let top_bm = match gs.anc_by_pair.get(&(*pos, *cidx)) {
                                        Some(anc) => {
                                            let mb_row_count = self
                                                .rg_blocks_at(0, ctx.rg_idx, ev.active[*pos].0)?
                                                .row_count
                                                as usize;
                                            Some(anc.fold_item_hits_to_top(&bm, mb_row_count)?)
                                        }
                                        None => None,
                                    };
                                    let hits =
                                        top_bm.as_ref().unwrap_or(&bm).and(&cs.remaining[*pos])?;
                                    if !hits.all_zeros() {
                                        cs.clause_matched[*pos] =
                                            cs.clause_matched[*pos].or(&hits)?;
                                        cs.remaining[*pos] = cs.remaining[*pos].and(&hits.not())?;
                                    }
                                }
                                cs.group += 1;
                            }
                        }
                    }
                }
            }
            // Clause done (eval.rs 1000-1006): masks keep only the rows this clause matched.
            for (pos, entry) in ev.active.iter_mut().enumerate() {
                entry.1 = entry.1.and(&cs.clause_matched[pos])?;
            }
            ev.active.retain(|entry| entry.1.count_ones() > 0);
            ev.clause += 1;
            if ev.active.is_empty() {
                return Ok(SubOut::Done);
            }
        }
        Ok(SubOut::Done)
    }

    /// The clause state after the narrow disjuncts (reference eval.rs 1063-1095): the payload
    /// disjuncts are evaluated later, the narrow ones here, disjunct-major.
    fn clause_state_narrow(
        &self,
        ev: &mut SubEval,
        ctx: &SubCtx<'_>,
        clause_idx: usize,
        clause: &[ResolvedSubTarget],
    ) -> Result<ClauseState, FormatError> {
        let n = ev.active.len();
        let mut clause_matched: Vec<Bitmap> = Vec::with_capacity(n);
        let mut remaining: Vec<Bitmap> = Vec::with_capacity(n);
        for (_, mask, _) in &ev.active {
            clause_matched.push(Bitmap::new_zeroed(mask.len()));
            remaining.push(mask.clone());
        }
        for (di, target) in clause.iter().enumerate() {
            if self.meta.col_dir[target.phys_col].locality_group == LocalityGroup::ExternalPayload {
                continue;
            }
            let dict_bm = self
                .dict_sub_bitmaps
                .get(clause_idx)
                .and_then(|v| v.get(di))
                .and_then(Option::as_ref);
            for pos in 0..n {
                if remaining[pos].all_zeros() {
                    continue;
                }
                let mb_idx = ev.active[pos].0;
                let mb_row_count = self.rg_blocks_at(0, ctx.rg_idx, mb_idx)?.row_count as usize;
                let hits = eval_narrow_sub_disjunct(
                    &self.meta,
                    ctx.rg_idx,
                    mb_idx,
                    mb_row_count,
                    target,
                    dict_bm,
                    &remaining[pos],
                    &|c| self.inner.get_cached_dict(c),
                    ctx.read_block,
                    &mut ev.active[pos].2,
                )?;
                if !hits.all_zeros() {
                    clause_matched[pos] = clause_matched[pos].or(&hits)?;
                    remaining[pos] = remaining[pos].and(&hits.not())?;
                }
            }
        }
        Ok(ClauseState {
            clause: clause_idx,
            clause_matched,
            remaining,
            group: 0,
            gs: GroupState::Fresh,
        })
    }

    /// One payload group from `gs` as far as its bytes are staged (reference
    /// `eval_phase1_mbs_batched_payload`, eval.rs 740-1010: the CR01 hoist, the target loop and
    /// G5-G10). A `GroupRun::Need` stores the state the group resumes from.
    fn group_run(
        &mut self,
        active: &mut [ActiveMiniBlock],
        cs: &mut ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut gs: GroupState,
    ) -> Result<GroupRun, FormatError> {
        loop {
            gs = match gs {
                GroupState::Fresh => {
                    if self.inline_needed(active, cs, group, ctx)? {
                        GroupState::Inline(Box::new(InlineState::Probe { pack_pos: 0 }))
                    } else {
                        GroupState::Hoist(HashMap::new())
                    }
                }
                GroupState::Inline(st) => {
                    match self.inline_step(active, cs, group, ctx, cancel, *st)? {
                        InlineFlow::Next(next) => next,
                        InlineFlow::Skip => return Ok(GroupRun::Skip),
                        InlineFlow::Need(st) => return Ok(GroupRun::Need(GroupState::Inline(st))),
                    }
                }
                GroupState::Hoist(ok) => match self.cr01_hoist(active, cs, group, ctx, ok)? {
                    Flow::Next(next) => next,
                    Flow::Need(next) => return Ok(GroupRun::Need(next)),
                },
                GroupState::Cr01Plan(st) => match self.cr01_plan_step(st, cancel)? {
                    Flow::Next(next) => next,
                    Flow::Need(next) => return Ok(GroupRun::Need(next)),
                },
                GroupState::Cr01Targets(st) => {
                    return self.group_targets_step(active, cs, group, ctx, cancel, st);
                }
                GroupState::Search(gs) => return Ok(GroupRun::Search(gs)),
            };
        }
    }

    /// Whether the group needs the 5a probe (reference `needs_fast_path_meta`, eval.rs 666-677,
    /// with the `l0_local` and `pack_ids` gates of `compute_inline_fast_path_meta`).
    fn inline_needed(
        &self,
        active: &[ActiveMiniBlock],
        cs: &ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
    ) -> Result<bool, FormatError> {
        // Q5: needles under 3 bytes cannot short-circuit, so the probe (and its pack opens) is skipped.
        if ctx.l0_local.is_some()
            || self.meta.schema_meta.pack_ids.is_empty()
            || group.needle.len() < 3
        {
            return Ok(false);
        }
        for t in &group.targets {
            let cidx = t.phys_col;
            for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                if cs.remaining[pos].all_zeros() || decoded.contains_key(&cidx) {
                    continue;
                }
                if !is_payload_blk_all_null(self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// 5a (reference eval.rs 666-738): the pack probe of `compute_inline_fast_path_meta`, pack by
    /// pack with the same I/O, then the inline tasks. `Need` keeps the probe pack or the stepper.
    fn inline_step(
        &mut self,
        active: &[ActiveMiniBlock],
        cs: &mut ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        st: InlineState,
    ) -> Result<InlineFlow, FormatError> {
        let pack_pos = match st {
            InlineState::Probe { pack_pos } => pack_pos,
            InlineState::Step { stepper, inline_ok } => {
                return self.inline_drive(cs, cancel, stepper, inline_ok);
            }
        };
        let subs = Arc::clone(&self.resolved_subs);
        let candidates: Vec<(usize, [u8; 16])> = self
            .meta
            .schema_meta
            .pack_ids
            .iter()
            .enumerate()
            .skip(pack_pos)
            .filter(|&(pos, _)| {
                self.meta.rg_dir[ctx.rg_idx].may_ref_pack(pos)
                    && !self.meta.schema_meta.pack_hints.get(pos).is_some_and(|h| {
                        pack_hint_short_circuits_all(h, group.needle, group.case_insensitive)
                    })
            })
            .map(|(pos, &pack_id)| (pos, pack_id))
            .collect();
        // Pass 1: pure 0-I/O fast-fail across all candidate packs.
        let mut all_short = true;
        for &(_, pack_id) in &candidates {
            check_cancel(cancel)?;
            if self.staged_packs.is_missing(pack_id) {
                all_short = false;
                break;
            }
            if let Some((staged, pack)) = self.staged_packs.get_open(pack_id) {
                if !postscript_can_short_circuit_needle(
                    pack.postscript(),
                    group.needle,
                    group.case_insensitive,
                ) {
                    all_short = false;
                    break;
                }
                if pack.toc().cached_trigram_section().is_none() {
                    match pack.plan_trigram_range()? {
                        None => {
                            pack.install_trigram_section(None)?;
                        }
                        Some(range) => {
                            if self
                                .pack_spans_target(pack_id, std::slice::from_ref(&range))?
                                .is_none()
                            {
                                let bytes = staged.read_range(range)?;
                                pack.install_trigram_section(Some(&bytes[..]))?;
                            }
                        }
                    }
                }
                if pack.toc().cached_trigram_section().is_some()
                    && !pack_short_circuits_all(&pack, group.needle, group.case_insensitive)?
                {
                    all_short = false;
                    break;
                }
            }
        }
        // Pass 2: batch-open only when provably `machine_gets <= reference_gets`.
        if all_short {
            let all_ext_payload_cols_in_group = self
                .meta
                .col_dir
                .iter()
                .enumerate()
                .filter(|(_, c)| c.locality_group == LocalityGroup::ExternalPayload)
                .all(|(cidx, _)| group.targets.iter().any(|t| t.phys_col == cidx));
            let all_rg_rows_active = active.len() == self.meta.rg_blocks(0, ctx.rg_idx).len()
                && cs.remaining.iter().all(Bitmap::all_ones);
            let can_batch_open = ctx.l0_local.is_none()
                && self.resolved_preds.is_empty()
                && self.resolved_filter_exprs.is_empty()
                && self.time_col_idx.is_none()
                && self.resolved_lookups.is_empty()
                && self.remaining_limit.is_none()
                && (self.meta.rg_dir[ctx.rg_idx].pack_mask & (1u64 << 63)) == 0
                && all_ext_payload_cols_in_group
                && group.targets.len() == 1
                && !group.needle.is_empty()
                && all_rg_rows_active;
            if can_batch_open {
                let unopened: Vec<[u8; 16]> = candidates
                    .iter()
                    .filter_map(|&(_, pack_id)| {
                        (!self.staged_packs.is_known(pack_id)).then_some(pack_id)
                    })
                    .collect();
                if !unopened.is_empty() {
                    match self.open_packs_batch(&unopened)? {
                        PackOpenBatchOut::Missing(_) => {
                            all_short = false;
                        }
                        PackOpenBatchOut::Need => {
                            return Ok(InlineFlow::Need(Box::new(InlineState::Probe { pack_pos })));
                        }
                        PackOpenBatchOut::Ready => {}
                    }
                }
            }
            if all_short {
                let mut pos = pack_pos;
                while let Some(&pack_id) = self.meta.schema_meta.pack_ids.get(pos) {
                    check_cancel(cancel)?;
                    if !self.meta.rg_dir[ctx.rg_idx].may_ref_pack(pos) {
                        pos += 1;
                        continue;
                    }
                    if self.meta.schema_meta.pack_hints.get(pos).is_some_and(|h| {
                        pack_hint_short_circuits_all(h, group.needle, group.case_insensitive)
                    }) {
                        pos += 1;
                        continue;
                    }
                    // A missing pack ends the probe with no inline path (reference `Err(MissingPack)`).
                    if self.staged_packs.is_missing(pack_id) {
                        all_short = false;
                        break;
                    }
                    if self.ensure_pack_open(pack_id)? {
                        return Ok(InlineFlow::Need(Box::new(InlineState::Probe {
                            pack_pos: pos,
                        })));
                    }
                    let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
                        return Err(FormatError::MissingPack { pack_id });
                    };
                    if !postscript_can_short_circuit_needle(
                        pack.postscript(),
                        group.needle,
                        group.case_insensitive,
                    ) {
                        all_short = false;
                        break;
                    }
                    if pack.toc().cached_trigram_section().is_none()
                        && self.stage_trigram(pack_id)?
                    {
                        return Ok(InlineFlow::Need(Box::new(InlineState::Probe {
                            pack_pos: pos,
                        })));
                    }
                    if !pack_short_circuits_all(&pack, group.needle, group.case_insensitive)? {
                        all_short = false;
                        break;
                    }
                    pos += 1;
                }
            }
        }
        let InlineFastPathMeta {
            col_inline_ok,
            pack_chunk_counts,
            pack_has_edges,
        } = if all_short {
            self.inner.compute_inline_fast_path_meta(
                &subs,
                cs.clause,
                group,
                ctx.l0_local,
                ctx.rg_idx,
            )?
        } else {
            InlineFastPathMeta::default()
        };

        // The inline tasks (reference eval.rs 684-714): undecoded, non-null blocks of the
        // mini-blocks that still have rows to search.
        let mut tasks = Vec::new();
        for t in &group.targets {
            let cidx = t.phys_col;
            if col_inline_ok.get(&cidx) != Some(&true) {
                continue;
            }
            for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                if cs.remaining[pos].all_zeros() || decoded.contains_key(&cidx) {
                    continue;
                }
                let blk = *self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?;
                if is_payload_blk_all_null(&blk) {
                    continue;
                }
                let mb_row_count = self.rg_blocks_at(0, ctx.rg_idx, *mb_idx)?.row_count as usize;
                tasks.push((
                    pos,
                    cidx,
                    *mb_idx,
                    mb_row_count,
                    blk,
                    cs.remaining[pos].clone(),
                ));
            }
        }
        if tasks.is_empty() {
            return Ok(InlineFlow::Next(GroupState::Hoist(col_inline_ok)));
        }
        let stepper = InlineFastPathStepper::new(
            &self.inner,
            ctx.rg_idx,
            group.needle.to_vec(),
            group.case_insensitive,
            pack_chunk_counts,
            pack_has_edges,
            ctx.read_block.clone(),
            self.read_threads,
            tasks,
            self.is_remote,
            false,
            self.staged_cetra.retained_tail_start(),
        )?;
        self.inline_drive(cs, cancel, Box::new(stepper), col_inline_ok)
    }

    /// Drives the inline stepper as far as its bytes are staged, then merges its hits into the
    /// clause (reference eval.rs 717-737). Stops the group when no row is left to search.
    fn inline_drive(
        &mut self,
        cs: &mut ClauseState,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut stepper: Box<InlineFastPathStepper>,
        inline_ok: HashMap<usize, bool>,
    ) -> Result<InlineFlow, FormatError> {
        loop {
            check_cancel(cancel)?;
            match stepper.step(&self.inner, cancel)? {
                CetraRangesWave::NeedCetraRanges(ranges) => {
                    if let Some(p) = self.cetra_spans_wave(&ranges)? {
                        self.pending = Some(p);
                        return Ok(InlineFlow::Need(Box::new(InlineState::Step {
                            stepper,
                            inline_ok,
                        })));
                    }
                    let bufs = self.staged_cetra.read_ranges(&ranges)?;
                    stepper.feed(bufs)?;
                }
                CetraRangesWave::Done => break,
            }
        }
        let (hits, _) = (*stepper).into_result();
        for (pos, bm) in hits {
            let h = bm.and(&cs.remaining[pos])?;
            if !h.all_zeros() {
                cs.clause_matched[pos] = cs.clause_matched[pos].or(&h)?;
                cs.remaining[pos] = cs.remaining[pos].and(&h.not())?;
            }
        }
        if cs.remaining.iter().all(Bitmap::all_zeros) {
            return Ok(InlineFlow::Skip);
        }
        Ok(InlineFlow::Next(GroupState::Hoist(inline_ok)))
    }

    /// The CR01 hoist of one payload group (reference eval.rs 743-782, with the eligibility of
    /// addendum 4.1: `col_inline_ok` is false in this sub-step, and `needle.len() >= 3` per Q3).
    /// Opens the single pack and starts the pack plan. A missing pack or an ineligible group goes on
    /// to the target loop with no plan, so every target takes 5c.
    fn cr01_hoist(
        &mut self,
        active: &[ActiveMiniBlock],
        cs: &ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
        inline_ok: HashMap<usize, bool>,
    ) -> Result<Flow, FormatError> {
        let any_projected = group
            .targets
            .iter()
            .any(|t| ctx.proj_payload_cols.contains(&t.phys_col));
        let mut eligible = ctx.cr01_allowed
            && ctx.l0_local.is_none()
            && self.meta.schema_meta.pack_ids.len() == 1
            && !any_projected
            && group.needle.len() >= 3;
        if eligible {
            // `any_cr01_col`: some target has a CR01 index and an undecoded, non-null block of a
            // mini-block that still has rows to search.
            eligible = false;
            for t in &group.targets {
                let cidx = t.phys_col;
                if !self.meta.has_chunk_row_index(cidx) || inline_ok.get(&cidx) == Some(&true) {
                    continue;
                }
                for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                    if cs.remaining[pos].all_zeros() || decoded.contains_key(&cidx) {
                        continue;
                    }
                    let blk = self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?;
                    if !is_payload_blk_all_null(blk) {
                        eligible = true;
                    }
                }
            }
        }
        if !eligible {
            return Ok(Flow::Next(GroupState::Cr01Targets(Box::new(
                Cr01TargetsState::new(None, inline_ok),
            ))));
        }
        let pack_id = self.pack_id_of(0)?;
        if self
            .meta
            .pack_hint(pack_id)
            .is_some_and(|h| pack_hint_short_circuits_all(h, group.needle, group.case_insensitive))
        {
            return Ok(Flow::Next(GroupState::Cr01Targets(Box::new(
                Cr01TargetsState::new(None, inline_ok),
            ))));
        }
        // Reference `resolve_pack` -> `MissingPack` -> no plan (eval.rs 765-769). A pack that is
        // missing is checked first, since `ensure_pack_open` fails on it.
        if self.staged_packs.is_missing(pack_id) {
            return Ok(Flow::Next(GroupState::Cr01Targets(Box::new(
                Cr01TargetsState::new(None, inline_ok),
            ))));
        }
        if self.ensure_pack_open(pack_id)? {
            return Ok(Flow::Need(GroupState::Hoist(inline_ok)));
        }
        let key = (pack_id, group.needle.to_vec(), group.case_insensitive);
        if let Some(cached) = self.cr01_plan_cache.get(&key) {
            return Ok(Flow::Next(GroupState::Cr01Targets(Box::new(
                Cr01TargetsState::new(
                    cached.as_ref().map(|plan| (pack_id, Arc::clone(plan))),
                    inline_ok,
                ),
            ))));
        }
        let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        #[cfg(all(test, feature = "write"))]
        {
            self.cr01_plan_runs += 1;
        }
        let stepper = Cr01PackPlanStepper::new(
            key.1.clone(),
            key.2,
            self.read_threads,
            self.is_remote,
            pack.retained_tail_start(),
        );
        Ok(Flow::Next(GroupState::Cr01Plan(Box::new(Cr01PlanState {
            pack_id,
            needle: key.1,
            case_insensitive: key.2,
            stepper,
            inline_ok,
        }))))
    }

    /// Drives the CR01 pack plan one wave further (reference `prepare_cr01_pack_plan`, stepper
    /// path, search.rs 7389-7411). A plan that is `None` falls back to 5c for every target.
    fn cr01_plan_step(
        &mut self,
        st: Box<Cr01PlanState>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Flow, FormatError> {
        let Cr01PlanState {
            pack_id,
            needle,
            case_insensitive,
            mut stepper,
            inline_ok,
        } = *st;
        let Some((staged, pack)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        while let PackSearchWave::NeedRanges(spans) = stepper.step(&pack, cancel)? {
            if let Some(p) = self.pack_spans_wave(pack_id, &spans)? {
                self.pending = Some(p);
                return Ok(Flow::Need(GroupState::Cr01Plan(Box::new(Cr01PlanState {
                    pack_id,
                    needle,
                    case_insensitive,
                    stepper,
                    inline_ok,
                }))));
            }
            let bufs = staged.read_ranges(&spans)?;
            stepper.feed(bufs)?;
        }
        let plan_opt = stepper.into_result().map(Arc::new);
        self.cr01_plan_cache
            .insert((pack_id, needle, case_insensitive), plan_opt.clone());
        let cr01 = plan_opt.map(|plan| (pack_id, plan));
        Ok(Flow::Next(GroupState::Cr01Targets(Box::new(
            Cr01TargetsState::new(cr01, inline_ok),
        ))))
    }

    /// The target loop of one group (reference eval.rs 787-846), then G5-G9 (eval.rs 855-957 and
    /// 1440-1463). Each CR01 target is evaluated by `Cr01ColEvalStepper`, every other target is
    /// classified for 5c. Re-entry resumes at `st.idx` or, after the loop, at the search inputs.
    fn group_targets_step(
        &mut self,
        active: &mut [ActiveMiniBlock],
        cs: &mut ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut st: Box<Cr01TargetsState>,
    ) -> Result<GroupRun, FormatError> {
        let any_projected = group
            .targets
            .iter()
            .any(|t| ctx.proj_payload_cols.contains(&t.phys_col));
        while st.idx < group.targets.len() {
            check_cancel(cancel)?;
            let ti = st.idx;
            let cidx = group.targets[ti].phys_col;
            if st.inline_ok.get(&cidx) == Some(&true) {
                // 5a decided this target: only the decoded columns join the batch (eval.rs 792-801).
                for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                    if !cs.remaining[pos].all_zeros()
                        && decoded.contains_key(&cidx)
                        && !is_payload_blk_all_null(self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?)
                    {
                        st.batch_pairs.push((pos, ti));
                    }
                }
                st.idx += 1;
                continue;
            }
            let cr01 = st
                .cr01
                .clone()
                .filter(|_| self.meta.has_chunk_row_index(cidx));
            if let Some((pack_id, plan)) = cr01 {
                if st.current.is_none() {
                    // The decoded columns of the pass go through the batch too (eval.rs 812-820).
                    for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                        if !cs.remaining[pos].all_zeros()
                            && decoded.contains_key(&cidx)
                            && !is_payload_blk_all_null(
                                self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?,
                            )
                        {
                            st.batch_pairs.push((pos, ti));
                        }
                    }
                    let stepper =
                        self.cr01_new_column(active, cs, group, ctx, ti, Arc::clone(&plan))?;
                    st.current = Some(Box::new(stepper));
                }
                let Some(stepper) = st.current.as_mut() else {
                    return Err(FormatError::Corrupt {
                        reason: "cr01 column evaluation missing",
                    });
                };
                if !self.cr01_column_drive(stepper, pack_id, cancel)? {
                    return Ok(GroupRun::Need(GroupState::Cr01Targets(st)));
                }
                // Done: the hits leave `remaining` and join `clause_matched` (eval.rs 1529-1532).
                if let Some(done) = st.current.take() {
                    for (pos, hits) in (*done).into_hits() {
                        cs.clause_matched[pos] = cs.clause_matched[pos].or(&hits)?;
                        cs.remaining[pos] = cs.remaining[pos].and(&hits.not())?;
                    }
                }
                st.idx += 1;
                continue;
            }
            // 5c classification of this target (reference G4 body, eval.rs 804-846).
            for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
                if cs.remaining[pos].all_zeros() {
                    continue;
                }
                let blk = *self.rg_blocks_at(cidx, ctx.rg_idx, *mb_idx)?;
                if is_payload_blk_all_null(&blk) {
                    continue;
                }
                let mb_row_count = self.rg_blocks_at(0, ctx.rg_idx, *mb_idx)?.row_count as usize;
                if !decoded.contains_key(&cidx) {
                    st.missing.push((pos, ti, mb_row_count, blk));
                }
                st.batch_pairs.push((pos, ti));
            }
            st.idx += 1;
        }

        if st.batch_pairs.is_empty() {
            return Ok(GroupRun::Skip);
        }
        // G5: drop the pairs whose mini-block has no rows left to search.
        st.missing
            .retain(|(pos, ..)| !cs.remaining[*pos].all_zeros());
        let active_pairs: Vec<(usize, usize)> = st
            .batch_pairs
            .iter()
            .copied()
            .filter(|&(pos, _)| !cs.remaining[pos].all_zeros())
            .collect();

        // G6: stage the blocks that are not in memory, then load them (eval.rs 855-863, 1440-1463).
        let mut needed_blks: Vec<BlockEntry> = st.missing.iter().map(|m| m.3).collect();
        for &(pos, ti) in &active_pairs {
            let mb_idx = active[pos].0;
            for &h in &group.targets[ti].ancestor_headers {
                needed_blks.push(*self.rg_blocks_at(h, ctx.rg_idx, mb_idx)?);
            }
        }
        let plan = plan_missing_blocks_on_demand(&needed_blks, ctx.read_block)?;
        if !plan.missing.is_empty()
            && let Some(pending) = self.cetra_wave(&plan.missing, false)?
        {
            self.pending = Some(pending);
            return Ok(GroupRun::Need(GroupState::Cr01Targets(st)));
        }
        let on_demand = self
            .inner
            .load_blocks_on_demand(&needed_blks, ctx.read_block)?;

        // G7: ancestor chains of the nested columns (eval.rs 1440-1463 and 176).
        let mut anc_by_pair: HashMap<(usize, usize), AncestorChainMap> = HashMap::new();
        for &(pos, ti) in &active_pairs {
            let t = group.targets[ti];
            if t.ancestor_headers.is_empty() || anc_by_pair.contains_key(&(pos, t.phys_col)) {
                continue;
            }
            let mb_idx = active[pos].0;
            let mb_row_count = self.rg_blocks_at(0, ctx.rg_idx, mb_idx)?.row_count as usize;
            let anc = decode_ancestor_chain_map(
                &self.meta,
                ctx.rg_idx,
                mb_idx,
                mb_row_count,
                &t.ancestor_headers,
                &|b| on_demand.read_block(b),
            )?;
            anc_by_pair.insert((pos, t.phys_col), anc);
        }

        // G8: decode the missing Phase 1 columns (eval.rs 1344), one at a time.
        for &(pos, ti, mb_row_count, _) in &st.missing {
            check_cancel(cancel)?;
            let cidx = group.targets[ti].phys_col;
            let mb_idx = active[pos].0;
            let expected_len = anc_by_pair
                .get(&(pos, cidx))
                .map_or(mb_row_count, |a| a.expected_item_count);
            self.inner.ensure_p1_col(
                cidx,
                ctx.rg_idx,
                mb_idx,
                expected_len,
                &on_demand,
                &mut active[pos].2,
            )?;
        }

        // G9: the search inputs, masked by the ancestor chains (eval.rs 943-957).
        let mut entries: Vec<(usize, usize)> = Vec::new();
        let mut inputs: Vec<(Arc<FlatPayloadRefs>, Bitmap)> = Vec::new();
        for &(pos, ti) in &active_pairs {
            let cidx = group.targets[ti].phys_col;
            let imask = match anc_by_pair.get(&(pos, cidx)) {
                Some(anc) => {
                    let m = anc.expand_top_mask(&cs.remaining[pos], true)?;
                    if m.all_zeros() {
                        continue;
                    }
                    Some(m)
                }
                None => None,
            };
            let refs = match active[pos].2.get(&cidx) {
                Some(DecodedPhase1::FlatPayloadRefs(r)) => Arc::clone(r),
                _ => {
                    return Err(FormatError::Corrupt {
                        reason: "unexpected Phase 1 variant for ExternalPayload substring query",
                    });
                }
            };
            entries.push((pos, cidx));
            inputs.push((refs, imask.unwrap_or_else(|| cs.remaining[pos].clone())));
        }
        if inputs.is_empty() {
            return Ok(GroupRun::Skip);
        }
        let batch =
            SubstringBatch::new(&inputs, group.needle, group.case_insensitive, any_projected);
        Ok(GroupRun::Search(Box::new(GroupSearch {
            entries,
            anc_by_pair,
            batch,
        })))
    }

    /// The column evaluation of one CR01 target over the mini-blocks that do not decode it (reference
    /// `eval_cr01_col_in_rg`, eval.rs 1468-1534, surviving-MB list of eval.rs 1484-1496). Captures
    /// `remaining` as it is now, like the reference does at the start of the column.
    fn cr01_new_column(
        &self,
        active: &[ActiveMiniBlock],
        cs: &ClauseState,
        group: &PayloadOrGroup<'_>,
        ctx: &SubCtx<'_>,
        ti: usize,
        plan: Arc<Cr01PackPlan>,
    ) -> Result<Cr01ColEvalStepper, FormatError> {
        let cidx = group.targets[ti].phys_col;
        let mut surviving_mbs = Vec::with_capacity(active.len());
        for (pos, (mb_idx, _, decoded)) in active.iter().enumerate() {
            if decoded.contains_key(&cidx) {
                continue;
            }
            let mb_row_count = self.rg_blocks_at(0, ctx.rg_idx, *mb_idx)?.row_count as usize;
            surviving_mbs.push((pos, *mb_idx, mb_row_count, cs.remaining[pos].clone()));
        }
        let pack_id = self.pack_id_of(0)?;
        let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        Cr01ColEvalStepper::new(
            &self.inner,
            ctx.rg_idx,
            cidx,
            group.needle.to_vec(),
            group.case_insensitive,
            plan,
            pack.toc().chunks.len(),
            pack.postscript().edge_table_len > 0,
            ctx.read_block.clone(),
            surviving_mbs,
            self.read_threads,
            self.is_remote,
            self.is_remote,
            false,
            self.staged_cetra.retained_tail_start(),
            pack.retained_tail_start(),
        )
    }

    /// Drives one CR01 column evaluation as far as its bytes are staged (reference
    /// `eval_cr01_col_in_rg` loop, eval.rs 1494-1507). `Ok(false)`: a wave is pending in
    /// `self.pending`; the caller keeps the stepper and re-enters. `Ok(true)`: the stepper is `Done`.
    fn cr01_column_drive(
        &mut self,
        stepper: &mut Cr01ColEvalStepper,
        pack_id: [u8; 16],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<bool, FormatError> {
        let Some((staged, pack)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        loop {
            match stepper.step(&self.inner, &pack, cancel)? {
                Cr01ColEvalWave::NeedCetraRanges(ranges) => {
                    if let Some(p) = self.cetra_spans_wave(&ranges)? {
                        self.pending = Some(p);
                        return Ok(false);
                    }
                    let bufs = self.staged_cetra.read_ranges(&ranges)?;
                    stepper.feed_cetra(bufs)?;
                }
                Cr01ColEvalWave::NeedPackRanges(ranges) => {
                    if let Some(p) = self.pack_spans_wave(pack_id, &ranges)? {
                        self.pending = Some(p);
                        return Ok(false);
                    }
                    let bufs = staged.read_ranges(&ranges)?;
                    stepper.feed_pack(bufs)?;
                }
                Cr01ColEvalWave::Done => return Ok(true),
            }
        }
    }

    /// `eval_payload_refs_substring_batch` as a resumable stage (see `SubstringBatch`). `None`
    /// means a wave is pending in `self.pending`; the caller keeps `b` and re-enters.
    fn step_substring_batch(
        &mut self,
        b: &mut SubstringBatch,
        ctx: &SubCtx<'_>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Option<Vec<Bitmap>>, FormatError> {
        loop {
            match b.stage {
                BatchStage::Done => return Ok(Some(std::mem::take(&mut b.results))),
                BatchStage::L0 => {
                    let l0 = ctx.l0_local.ok_or(FormatError::Corrupt {
                        reason: "missing L0 local payload region for chunked L0 row",
                    })?;
                    let mut matcher = NeedleMatcher::new(&b.needle, b.case_insensitive);
                    eval_l0_local_chunks_substring(
                        l0,
                        &b.refs,
                        &b.active_chunk_rows,
                        &b.needle,
                        b.case_insensitive,
                        &mut matcher,
                        self.read_threads,
                        cancel,
                        &mut b.results,
                    )?;
                    b.stage = BatchStage::Done;
                }
                BatchStage::PacksInit => {
                    check_cancel(cancel)?;
                    let mut surviving = Vec::with_capacity(b.pack_idxs.len());
                    for &pack_idx in &b.pack_idxs {
                        if let Some(hint) = self.meta.schema_meta.pack_hints.get(pack_idx as usize)
                            && pack_hint_short_circuits_all(hint, &b.needle, b.case_insensitive)
                        {
                            let pack_chunk_count = hint.chunk_count as usize;
                            let no_edges = !hint.has_edges;
                            for (m, refs) in b.refs.iter().enumerate() {
                                let Some(rows) = b.active_chunk_rows.get(m) else {
                                    continue;
                                };
                                validate_pack_refs_against_bounds(
                                    refs,
                                    rows,
                                    pack_idx,
                                    pack_chunk_count,
                                    no_edges,
                                )?;
                            }
                            continue;
                        }
                        surviving.push(pack_idx);
                    }
                    b.pack_idxs = surviving;
                    if b.pack_idxs.is_empty() {
                        b.stage = if b.has_l0 {
                            BatchStage::L0
                        } else {
                            BatchStage::Done
                        };
                        continue;
                    }
                    // `decode_payload_refs` enforces single-`pack_idx`-per-row, so lockstep
                    // multi-pack evaluation is always disjoint and strictly preserves
                    // `machine_gets <= reference_gets`.
                    let surviving_ids: Vec<[u8; 16]> = b
                        .pack_idxs
                        .iter()
                        .map(|&p| self.pack_id_of(p))
                        .collect::<Result<Vec<_>, _>>()?;
                    match self.open_packs_batch(&surviving_ids)? {
                        PackOpenBatchOut::Missing(pack_id) => {
                            return Err(FormatError::MissingPack { pack_id });
                        }
                        PackOpenBatchOut::Need => return Ok(None),
                        PackOpenBatchOut::Ready => {
                            b.stage = BatchStage::PacksTrigram;
                        }
                    }
                }
                BatchStage::PacksTrigram => {
                    check_cancel(cancel)?;
                    let mut targets: Vec<PendingTarget> = Vec::new();
                    for &pack_idx in &b.pack_idxs {
                        let pack_id = self.pack_id_of(pack_idx)?;
                        let Some((staged, pack)) = self.staged_packs.get_open(pack_id) else {
                            return Err(FormatError::MissingPack { pack_id });
                        };
                        if postscript_can_short_circuit_needle(
                            pack.postscript(),
                            &b.needle,
                            b.case_insensitive,
                        ) && pack.toc().cached_trigram_section().is_none()
                        {
                            match pack.plan_trigram_range()? {
                                None => {
                                    pack.install_trigram_section(None)?;
                                }
                                Some(range) => {
                                    if let Some(entry) = self
                                        .pack_spans_target(pack_id, std::slice::from_ref(&range))?
                                    {
                                        if !targets.iter().any(|t| t.target == entry.target) {
                                            targets.push(entry);
                                        }
                                    } else {
                                        let bytes = staged.read_range(range)?;
                                        pack.install_trigram_section(Some(&bytes[..]))?;
                                    }
                                }
                            }
                        }
                    }
                    if !targets.is_empty() {
                        self.pending = Some(Pending::Wire(PendingWire {
                            targets,
                            prefetch_packs: Vec::new(),
                        }));
                        return Ok(None);
                    }
                    b.steppers.clear();
                    for &pack_idx in &b.pack_idxs {
                        let pack_id = self.pack_id_of(pack_idx)?;
                        let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
                            return Err(FormatError::MissingPack { pack_id });
                        };
                        if pack_short_circuits_all(&pack, &b.needle, b.case_insensitive)? {
                            let pack_chunk_count = pack.toc().chunks.len();
                            let no_edges = pack.postscript().edge_table_len == 0;
                            for (m, refs) in b.refs.iter().enumerate() {
                                let Some(rows) = b.active_chunk_rows.get(m) else {
                                    continue;
                                };
                                validate_pack_refs_against_bounds(
                                    refs,
                                    rows,
                                    pack_idx,
                                    pack_chunk_count,
                                    no_edges,
                                )?;
                            }
                            continue;
                        }
                        b.steppers.push((
                            pack_id,
                            Some(PackRowSearchStepper::new(
                                b.refs.clone(),
                                b.active_chunk_rows.clone(),
                                pack_idx,
                                b.needle.clone(),
                                b.case_insensitive,
                                self.read_threads,
                                self.is_remote,
                                pack.retained_tail_start(),
                            )),
                        ));
                    }
                    b.stage = if b.steppers.is_empty() {
                        if b.has_l0 {
                            BatchStage::L0
                        } else {
                            BatchStage::Done
                        }
                    } else {
                        BatchStage::PacksLockstep
                    };
                }
                BatchStage::PacksLockstep => {
                    check_cancel(cancel)?;
                    let mut targets: Vec<PendingTarget> = Vec::new();
                    let mut any_active = false;
                    for (pack_id, slot) in &mut b.steppers {
                        let Some(stepper) = slot.as_mut() else {
                            continue;
                        };
                        let Some((staged, pack)) = self.staged_packs.get_open(*pack_id) else {
                            return Err(FormatError::MissingPack { pack_id: *pack_id });
                        };
                        loop {
                            check_cancel(cancel)?;
                            let retain = b.retain.then_some((*pack_id, ctx.retained));
                            match stepper.step(&pack, retain, cancel)? {
                                PackSearchWave::NeedRanges(spans) => {
                                    if let Some(entry) = self.pack_spans_target(*pack_id, &spans)? {
                                        if !targets.iter().any(|t| t.target == entry.target) {
                                            targets.push(entry);
                                        }
                                        any_active = true;
                                        break;
                                    } else {
                                        let bufs = staged.read_ranges(&spans)?;
                                        stepper.feed(bufs)?;
                                    }
                                }
                                PackSearchWave::Done => {
                                    if let Some(done) = slot.take() {
                                        for (m, bm) in done.into_bitmaps().into_iter().enumerate() {
                                            let Some(target) = b.results.get_mut(m) else {
                                                continue;
                                            };
                                            for bit in bm.iter_ones() {
                                                let _ = target.set(bit, true);
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    if !targets.is_empty() {
                        self.pending = Some(Pending::Wire(PendingWire {
                            targets,
                            prefetch_packs: Vec::new(),
                        }));
                        return Ok(None);
                    }
                    if !any_active {
                        b.steppers.clear();
                        b.stage = if b.has_l0 {
                            BatchStage::L0
                        } else {
                            BatchStage::Done
                        };
                    }
                }
            }
        }
    }

    /// Stages the `TS03` section of `pack_id` (Rule B) and installs it, so the pack's
    /// `pack_short_circuits_all` reads nothing more. `true` when a wave is pending.
    fn stage_trigram(&mut self, pack_id: [u8; 16]) -> Result<bool, FormatError> {
        let Some((staged, pack)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        match pack.plan_trigram_range()? {
            None => {
                pack.install_trigram_section(None)?;
                Ok(false)
            }
            Some(range) => {
                if let Some(p) = self.pack_spans_wave(pack_id, std::slice::from_ref(&range))? {
                    self.pending = Some(p);
                    return Ok(true);
                }
                let bytes = staged.read_range(range)?;
                pack.install_trigram_section(Some(&bytes[..]))?;
                Ok(false)
            }
        }
    }

    /// Builds one [`PendingTarget`] for `spans` (pack-relative) in the staged reader of
    /// `pack_id` (Rule B), or `None` when every byte is already staged.
    fn pack_spans_target(
        &self,
        pack_id: [u8; 16],
        spans: &[Range<u64>],
    ) -> Result<Option<PendingTarget>, FormatError> {
        let Some((staged, _)) = self.staged_packs.get_open(pack_id) else {
            return Err(FormatError::MissingPack { pack_id });
        };
        // Spans with one missing piece trim to that piece; multi-gap spans are requested whole.
        let whole = spans_with_missing_bytes(&staged, spans)?;
        if whole.is_empty() {
            return Ok(None);
        }
        let (target, wire) =
            translate_pack_ranges(self.pack_span(pack_id)?, pack_id, whole.clone())?;
        Ok(Some(PendingTarget {
            target,
            ranges: wire,
            sink: Sink::Pack {
                pack_id,
                rel: whole,
            },
        }))
    }

    /// The pending wave that stages `spans` (pack-relative, already planned or coalesced by the
    /// caller) in the staged reader of `pack_id` (Rule B), or `None` when every byte is staged.
    fn pack_spans_wave(
        &self,
        pack_id: [u8; 16],
        spans: &[Range<u64>],
    ) -> Result<Option<Pending>, FormatError> {
        Ok(self.pack_spans_target(pack_id, spans)?.map(|t| {
            Pending::Wire(PendingWire {
                targets: vec![t],
                prefetch_packs: Vec::new(),
            })
        }))
    }

    /// Opens every unopened pack in `pack_ids` (deduplicated, preserving order).
    /// - Returns `Ok(PackOpenBatchOut::Missing(pack_id))` on the first pack already marked
    ///   `Missing` (caller decides whether to return `Err(MissingPack)` or fall through,
    ///   e.g. `PreProbe` / `InlineState::Probe`).
    /// - If an embedded pack is encountered before any external pack needs opening, drives
    ///   `embedded_open_step` immediately.
    /// - Otherwise collects ALL unopened external packs into ONE `Pending::PackOpens(to_open)`.
    fn open_packs_batch(&mut self, pack_ids: &[[u8; 16]]) -> Result<PackOpenBatchOut, FormatError> {
        let mut to_open: Vec<PackOpenRequest> = Vec::new();
        for &pack_id in pack_ids {
            if self.staged_packs.is_missing(pack_id) {
                return Ok(PackOpenBatchOut::Missing(pack_id));
            }
            if self.staged_packs.is_known(pack_id) {
                continue;
            }
            match resolve_pack_location(&self.meta, pack_id)? {
                PackLocation::Embedded { offset, len } => {
                    if self.embedded_open_step(pack_id, offset, len)? {
                        return Ok(PackOpenBatchOut::Need);
                    }
                }
                PackLocation::RelativePath(relative_path) => {
                    if !to_open.iter().any(|r| r.pack_id == pack_id) {
                        to_open.push(PackOpenRequest {
                            pack_id,
                            relative_path,
                        });
                    }
                }
            }
        }
        if !to_open.is_empty() {
            self.pending = Some(Pending::PackOpens(to_open));
            return Ok(PackOpenBatchOut::Need);
        }
        Ok(PackOpenBatchOut::Ready)
    }

    /// Opens every pack in `pidxs` that is not open yet. Returns `true` when a step is pending
    /// (an external pack to open, or a wave of an embedded pack's header).
    fn open_packs(&mut self, pidxs: impl Iterator<Item = u16>) -> Result<bool, FormatError> {
        let pack_ids: Vec<[u8; 16]> = pidxs
            .map(|p| self.pack_id_of(p))
            .collect::<Result<Vec<_>, _>>()?;
        match self.open_packs_batch(&pack_ids)? {
            PackOpenBatchOut::Missing(pack_id) => Err(FormatError::MissingPack { pack_id }),
            PackOpenBatchOut::Need => Ok(true),
            PackOpenBatchOut::Ready => Ok(false),
        }
    }

    /// Opens `pack_id` if needed. Returns `true` when a step is pending.
    fn ensure_pack_open(&mut self, pack_id: [u8; 16]) -> Result<bool, FormatError> {
        if self.staged_packs.is_known(pack_id) {
            return Ok(false);
        }
        if self.staged_packs.is_missing(pack_id) {
            return Err(FormatError::MissingPack { pack_id });
        }
        match resolve_pack_location(&self.meta, pack_id)? {
            PackLocation::Embedded { offset, len } => self.embedded_open_step(pack_id, offset, len),
            PackLocation::RelativePath(relative_path) => {
                self.pending = Some(Pending::PackOpens(vec![PackOpenRequest {
                    pack_id,
                    relative_path,
                }]));
                Ok(true)
            }
        }
    }

    /// Rule A: drives a [`PackOpenMachine`] over an embedded pack. Its pack-relative ranges are
    /// staged in `.cetra` coordinates, then read back and fed to the machine.
    fn embedded_open_step(
        &mut self,
        pack_id: [u8; 16],
        off: u64,
        len: u64,
    ) -> Result<bool, FormatError> {
        let mut open = match self.embedded_open.take() {
            Some(open) if open.pack_id == pack_id => open,
            Some(_) => {
                return Err(FormatError::Corrupt {
                    reason: "embedded pack open interleaved with another pack",
                });
            }
            None => EmbeddedOpen {
                pack_id,
                machine: PackOpenMachine::new(len, self.is_remote, None)?,
            },
        };
        loop {
            match open.machine.poll()? {
                PackOpenStep::NeedRange(rel) => {
                    let (_, cetra_ranges) =
                        translate_pack_ranges(Some((off, len)), pack_id, vec![rel])?;
                    let Some(range) = cetra_ranges.into_iter().next() else {
                        return Err(FormatError::Corrupt {
                            reason: "embedded pack open produced no range",
                        });
                    };
                    let missing = self
                        .staged_cetra
                        .missing_subranges(std::slice::from_ref(&range))?;
                    if !missing.is_empty() {
                        self.pending = Some(Pending::Wire(PendingWire {
                            targets: vec![PendingTarget {
                                target: IoTarget::Cetra,
                                ranges: missing,
                                sink: Sink::Cetra,
                            }],
                            prefetch_packs: Vec::new(),
                        }));
                        self.embedded_open = Some(open);
                        return Ok(true);
                    }
                    let buf = self.staged_cetra.read_range(range)?;
                    open.machine.feed(buf)?;
                }
                PackOpenStep::Done(opened) => {
                    let retained_tail = embedded_pack_tail(
                        &self.staged_cetra,
                        off,
                        len,
                        opened.retained_tail.clone(),
                    );
                    let opened = OpenedPackToc {
                        retained_tail,
                        ..opened
                    };
                    self.staged_packs
                        .insert_open(pack_id, opened, &self.inner)?;
                    return Ok(false);
                }
            }
        }
    }

    /// The pending wave that stages the frames of `by_pack` in each pack's staged reader
    /// (Rule B), or `None` when every frame is already staged. L0 chunks are already in memory.
    /// Chunks already in `pre_resolved` (retained by the substring search) need no frame.
    fn pack_wire_need(
        &self,
        by_pack: &[(u16, Vec<u32>)],
        pre_resolved: &RetainedChunkMap,
    ) -> Result<Option<Pending>, FormatError> {
        let mut targets: Vec<PendingTarget> = Vec::new();
        for (pidx, cids) in by_pack {
            if *pidx == L0_LOCAL_PACK_IDX || cids.is_empty() {
                continue;
            }
            let pack_id = self.pack_id_of(*pidx)?;
            let missing_cids: Vec<u32> = cids
                .iter()
                .copied()
                .filter(|cid| !pre_resolved.contains_key(&(pack_id, *cid)))
                .collect();
            if missing_cids.is_empty() {
                continue;
            }
            let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
                return Err(FormatError::MissingPack { pack_id });
            };
            let (_, ranges, _, _) = pack.prepare_frame_chunk_groups(&missing_cids)?;
            let spans: Vec<Range<u64>> = if self.is_remote && ranges.len() > 1 {
                plan_pack_coalesced_ranges(
                    &ranges,
                    pack.retained_tail_start(),
                    self.pack_coalesce_mode(),
                )?
                .spans
            } else {
                ranges
            };
            if let Some(entry) = self.pack_spans_target(pack_id, &spans)?
                && !targets.iter().any(|t| t.target == entry.target)
            {
                targets.push(entry);
            }
        }
        Ok((!targets.is_empty()).then(|| {
            Pending::Wire(PendingWire {
                targets,
                prefetch_packs: Vec::new(),
            })
        }))
    }

    /// State 7 step 1: the cumulative chunk budget across L0 and every external pack of `by_pack`,
    /// with the accumulators and order of `resolve_rg_payload_chunks_from_by_pack`. It runs before
    /// any pack frame is staged, so an oversized wave costs no GET.
    fn check_wave_chunks_budget(
        &self,
        cur: &ActiveRg,
        by_pack: &[(u16, Vec<u32>)],
    ) -> Result<(), FormatError> {
        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        for (pidx, cids) in by_pack {
            if cids.is_empty() {
                continue;
            }
            if *pidx == L0_LOCAL_PACK_IDX {
                let l0 = cur.l0_parsed.as_deref().map(L0PayloadSource::Full).ok_or(
                    FormatError::Corrupt {
                        reason: "missing L0 local payload region",
                    },
                )?;
                l0.check_chunks_budget(cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            } else {
                let pack_id = self.pack_id_of(*pidx)?;
                let Some((_, pack)) = self.staged_packs.get_open(pack_id) else {
                    return Err(FormatError::MissingPack { pack_id });
                };
                pack.check_chunks_budget(cids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            }
        }
        Ok(())
    }

    /// Payload step for the current mini-block: decode, open packs, plan waves, stage frames,
    /// resolve and materialize (State 7 with pack staging).
    fn payload_step(&mut self, cur: &mut ActiveRg) -> Result<PayloadOut, FormatError> {
        let rg_idx = cur.rg_idx;
        let threads = self.read_threads;

        if let Some(subs) = cur.multi.as_ref() {
            // A MultiWave sub-wave is in progress: its head mask is the next wave.
            let Some(sub) = subs.front().cloned() else {
                cur.multi = None;
                cur.multi_retained = None;
                cur.current = None;
                cur.current_retained = None;
                return Ok(PayloadOut::Empty);
            };
            let Some(mb) = cur.current.as_ref() else {
                return Ok(PayloadOut::Empty);
            };
            let mut wave: Vec<ActiveMiniBlock> =
                vec![(mb.0, sub, clone_decoded_p1_for_wave(&mb.2))];
            self.inner.ensure_rg_payload_refs_decoded(
                rg_idx,
                &mut wave,
                &self.proj_payload_cols,
                &cur.block_reader,
                threads,
            )?;
            let (ext, l0) = self.inner.collect_chunk_refs_for_mbs(
                rg_idx,
                &wave,
                &self.proj_payload_cols,
                &cur.block_reader,
            )?;
            if self.open_packs(ext.keys().copied())? {
                return Ok(PayloadOut::Need);
            }
            let by_pack = by_pack_of(ext, l0);
            let out = self.finish_payload_wave(cur, wave, by_pack, true)?;
            if !matches!(out, PayloadOut::Need)
                && let Some(subs) = cur.multi.as_mut()
            {
                subs.pop_front();
                if subs.is_empty() {
                    cur.multi = None;
                    cur.multi_retained = None;
                    cur.current = None;
                    cur.current_retained = None;
                }
            }
            return Ok(out);
        }

        let Some(mb) = cur.current.as_mut() else {
            return Ok(PayloadOut::Empty);
        };
        let mb_idx = mb.0;
        self.inner.ensure_rg_payload_refs_decoded(
            rg_idx,
            std::slice::from_mut(mb),
            &self.proj_payload_cols,
            &cur.block_reader,
            threads,
        )?;
        let (ext, _) = self.inner.collect_chunk_refs_for_mbs(
            rg_idx,
            std::slice::from_ref(&*mb),
            &self.proj_payload_cols,
            &cur.block_reader,
        )?;
        if self.open_packs(ext.keys().copied())? {
            return Ok(PayloadOut::Need);
        }
        // Keep the decoded mini-block for re-entry; the wave gets its own copy.
        let plan = self.inner.plan_payload_waves(
            rg_idx,
            std::slice::from_ref(&*mb),
            &self.proj_payload_cols,
            cur.l0_parsed.as_deref(),
            &cur.block_reader,
        )?;
        match plan {
            PayloadWavePlan::SingleWave { by_pack, .. } => {
                let wave: Vec<ActiveMiniBlock> =
                    vec![(mb_idx, mb.1.clone(), clone_decoded_p1_for_wave(&mb.2))];
                let out = self.finish_payload_wave(cur, wave, by_pack, false)?;
                if !matches!(out, PayloadOut::Need) {
                    cur.current = None;
                    cur.current_retained = None;
                }
                Ok(out)
            }
            PayloadWavePlan::MultiWave(waves) => {
                let subs: VecDeque<Bitmap> =
                    waves.into_iter().flatten().map(|(_, mask)| mask).collect();
                // The chunks retained for this mini-block serve every sub-wave (reference
                // `PendingMbWaves.local_retained`).
                cur.multi_retained = cur.current_retained.take();
                if subs.is_empty() {
                    cur.current = None;
                    cur.multi_retained = None;
                } else {
                    cur.multi = Some(subs);
                }
                // The sub-waves recompute their own chunk references (and the packs are open).
                Ok(PayloadOut::Empty)
            }
        }
    }

    /// Stages the frames of `by_pack`, resolves them and materializes `wave`. Returns `Need`
    /// when a staging wave is pending (the caller keeps its state and re-enters). `multi` selects
    /// the chunks retained for the current mini-block of a MultiWave sub-wave.
    fn finish_payload_wave(
        &mut self,
        cur: &ActiveRg,
        wave: Vec<ActiveMiniBlock>,
        by_pack: Vec<(u16, Vec<u32>)>,
        multi: bool,
    ) -> Result<PayloadOut, FormatError> {
        self.check_wave_chunks_budget(cur, &by_pack)?;
        let pre_resolved: &RetainedChunkMap = if multi {
            cur.multi_retained.as_ref()
        } else {
            cur.current_retained.as_ref()
        }
        .unwrap_or(&cur.retained_chunks);
        if let Some(pending) = self.pack_wire_need(&by_pack, pre_resolved)? {
            self.pending = Some(pending);
            return Ok(PayloadOut::Need);
        }
        let first_row = match wave.first() {
            Some(mb) => self.first_row(cur.rg_idx, mb.0)?,
            None => {
                return Ok(PayloadOut::Empty);
            }
        };
        let resolved = self.inner.resolve_rg_payload_chunks_from_by_pack(
            by_pack,
            cur.l0_parsed.as_deref().map(L0PayloadSource::Full),
            pre_resolved,
            self.read_threads,
            self.pack_coalesce_mode(),
        )?;
        let mut batches = self.inner.materialize_phase2_mbs(
            cur.rg_idx,
            wave,
            &cur.plan,
            &self.proj_indices,
            &self.proj_schema,
            &self.map_proj_by_col,
            &self.projected_structs,
            &resolved,
            &cur.block_reader,
            self.read_threads,
        )?;
        self.staged_packs.clear_staged();
        match batches.pop() {
            Some(batch) => Ok(PayloadOut::Batch { batch, first_row }),
            None => Ok(PayloadOut::Empty),
        }
    }

    /// RG-wide payload wave planning, staging, and resolution for `ActivePhase::ReadyPayload`,
    /// yielding 1 mini-block batch per pull (`next_mb_from_ready_state` in `reader/stream.rs`).
    fn step_ready_payload(
        &mut self,
        cur: &mut ActiveRg,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<ReadyPayloadOut, FormatError> {
        let rg_idx = cur.rg_idx;
        let threads = self.read_threads;
        loop {
            check_cancel(cancel)?;
            let ActivePhase::ReadyPayload(stage) = &mut cur.phase else {
                return Err(FormatError::Corrupt {
                    reason: "ready payload step called outside ReadyPayload phase",
                });
            };
            match std::mem::replace(stage, ReadyPayloadStage::Done) {
                ReadyPayloadStage::Done => return Ok(ReadyPayloadOut::Done),
                ReadyPayloadStage::Unplanned {
                    mut mbs,
                    mut refs_decoded,
                } => {
                    if mbs.is_empty() {
                        return Ok(ReadyPayloadOut::Done);
                    }
                    if !refs_decoded {
                        self.inner.ensure_rg_payload_refs_decoded(
                            rg_idx,
                            &mut mbs,
                            &self.proj_payload_cols,
                            &cur.block_reader,
                            threads,
                        )?;
                        refs_decoded = true;
                    }
                    let (ext, _) = self.inner.collect_chunk_refs_for_mbs(
                        rg_idx,
                        &mbs,
                        &self.proj_payload_cols,
                        &cur.block_reader,
                    )?;
                    if self.open_packs(ext.keys().copied())? {
                        cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::Unplanned {
                            mbs,
                            refs_decoded,
                        });
                        return Ok(ReadyPayloadOut::Need);
                    }
                    match self.inner.plan_payload_waves(
                        rg_idx,
                        &mbs,
                        &self.proj_payload_cols,
                        cur.l0_parsed.as_deref(),
                        &cur.block_reader,
                    )? {
                        PayloadWavePlan::SingleWave { by_pack, .. } => {
                            cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::StagingWave {
                                wave_mbs: mbs,
                                by_pack,
                                more: None,
                            });
                        }
                        PayloadWavePlan::MultiWave(waves) => {
                            if waves.is_empty() {
                                return Ok(ReadyPayloadOut::Done);
                            }
                            let mut last_wave_for_pos = vec![0usize; mbs.len()];
                            for (wave_idx, wave) in waves.iter().enumerate() {
                                for &(pos, _) in wave {
                                    last_wave_for_pos[pos] = wave_idx;
                                }
                            }
                            let slots: Vec<Option<ActiveMiniBlock>> =
                                mbs.into_iter().map(Some).collect();
                            cur.phase = ActivePhase::ReadyPayload(
                                ReadyPayloadStage::NextMultiWave(ScanRgMultiWaves {
                                    slots,
                                    last_wave_for_pos,
                                    next_wave_idx: 0,
                                    waves: waves.into(),
                                }),
                            );
                        }
                    }
                }
                ReadyPayloadStage::NextMultiWave(mut plan) => {
                    let Some(wave) = plan.waves.pop_front() else {
                        return Ok(ReadyPayloadOut::Done);
                    };
                    let wave_idx = plan.next_wave_idx;
                    plan.next_wave_idx += 1;
                    let mut wave_mbs = Vec::with_capacity(wave.len());
                    for (pos, sub_mask) in wave {
                        if plan.last_wave_for_pos[pos] == wave_idx {
                            if let Some((mb_idx, _, decoded_p1)) = plan.slots[pos].take() {
                                wave_mbs.push((mb_idx, sub_mask, decoded_p1));
                            }
                        } else if let Some((mb_idx, _, decoded_p1)) = plan.slots[pos].as_ref() {
                            wave_mbs.push((
                                *mb_idx,
                                sub_mask,
                                clone_decoded_p1_for_wave(decoded_p1),
                            ));
                        }
                    }
                    let (ext, l0) = self.inner.collect_chunk_refs_for_mbs(
                        rg_idx,
                        &wave_mbs,
                        &self.proj_payload_cols,
                        &cur.block_reader,
                    )?;
                    let by_pack = by_pack_of(ext, l0);
                    cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::StagingWave {
                        wave_mbs,
                        by_pack,
                        more: (!plan.waves.is_empty()).then_some(plan),
                    });
                }
                ReadyPayloadStage::StagingWave {
                    wave_mbs,
                    by_pack,
                    more,
                } => {
                    self.check_wave_chunks_budget(cur, &by_pack)?;
                    if let Some(pending) = self.pack_wire_need(&by_pack, &cur.retained_chunks)? {
                        cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::StagingWave {
                            wave_mbs,
                            by_pack,
                            more,
                        });
                        self.pending = Some(pending);
                        return Ok(ReadyPayloadOut::Need);
                    }
                    let resolved = self.inner.resolve_rg_payload_chunks_from_by_pack(
                        by_pack,
                        cur.l0_parsed.as_deref().map(L0PayloadSource::Full),
                        &cur.retained_chunks,
                        threads,
                        self.pack_coalesce_mode(),
                    )?;
                    self.staged_packs.clear_staged();
                    cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::Yielding {
                        resolved,
                        mbs: wave_mbs.into(),
                        more,
                    });
                }
                ReadyPayloadStage::Yielding {
                    resolved,
                    mut mbs,
                    more,
                } => {
                    let Some(mb) = mbs.pop_front() else {
                        cur.phase = ActivePhase::ReadyPayload(
                            more.map_or(ReadyPayloadStage::Done, ReadyPayloadStage::NextMultiWave),
                        );
                        continue;
                    };
                    let first_row = self.first_row(rg_idx, mb.0)?;
                    let mut batches = self.inner.materialize_phase2_mbs(
                        rg_idx,
                        vec![mb],
                        &cur.plan,
                        &self.proj_indices,
                        &self.proj_schema,
                        &self.map_proj_by_col,
                        &self.projected_structs,
                        &resolved,
                        &cur.block_reader,
                        threads,
                    )?;
                    if mbs.is_empty() {
                        cur.phase = ActivePhase::ReadyPayload(
                            more.map_or(ReadyPayloadStage::Done, ReadyPayloadStage::NextMultiWave),
                        );
                        drop(resolved);
                    } else {
                        cur.phase = ActivePhase::ReadyPayload(ReadyPayloadStage::Yielding {
                            resolved,
                            mbs,
                            more,
                        });
                    }
                    if let Some(batch) = batches.pop() {
                        return Ok(ReadyPayloadOut::Batch { batch, first_row });
                    }
                }
            }
        }
    }
}

/// Synchronous driver running [`ScanMachine`] over a [`RangeReader`] and an optional
/// [`PackResolver`]. Returns every yielded batch. Packs are opened through `packs`
/// (`opened_pack_toc`); a pack the resolver cannot provide is fed as unavailable. On any error the
/// budget is rolled back to its size at call time.
pub fn drive_scan_sync(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError> {
    let mut budget = budget;
    let before = budget.as_ref().map(|b| b.size());
    let result = drive_scan_inner(machine, reader, packs, cancel, budget.as_deref_mut());
    if result.is_err()
        && let (Some(b), Some(before)) = (budget, before)
        && b.size() > before
    {
        b.shrink(b.size() - before);
    }
    result
}

fn drive_scan_inner(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    mut budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError> {
    let mut out = Vec::new();
    // The packs this drive opened, so each pack is resolved once (as `drive_take_loop` does).
    let mut opened: HashMap<[u8; 16], Arc<ChunkPackReader>> = HashMap::new();
    loop {
        match machine.poll(cancel, budget.as_deref_mut())? {
            ScanStep::Done => return Ok(out),
            ScanStep::Batch { batch, .. } => out.push(batch),
            ScanStep::NeedRanges { requests, .. } => {
                let mut responses = Vec::with_capacity(requests.len());
                for req in requests {
                    let bufs = match req.target {
                        IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                        IoTarget::Pack(pack_id) => {
                            let pack = match opened.get(&pack_id) {
                                Some(pack) => Arc::clone(pack),
                                None => packs
                                    .ok_or(FormatError::MissingPack { pack_id })?
                                    .resolve_with_hint(pack_id, machine.meta.pack_hint(pack_id))?,
                            };
                            pack.read_pack_ranges_raw(&req.ranges)?
                        }
                    };
                    responses.push((req.target, bufs));
                }
                machine.feed_ranges(responses)?;
            }
            ScanStep::NeedPackOpen { packs: to_open } => {
                let mut results = Vec::with_capacity(to_open.len());
                for req in to_open {
                    let resolved = match packs {
                        Some(resolver) => match resolver
                            .resolve_with_hint(req.pack_id, machine.meta.pack_hint(req.pack_id))
                        {
                            Ok(pack) => Some(pack),
                            Err(FormatError::MissingPack { .. }) => None,
                            Err(e) => return Err(e),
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
        }
    }
}

// ----------------------------------------------------------------------------------------------
// `top_k` (State 3 top_k branch, State 8): mirrors `CetraReader::scan_top_k_with_limits_and_keys`
// in `reader/top_k.rs`. Phase 1 runs State 5 (the payload substring search, `Wave1Followup`) for
// each candidate when a payload substring query is set (`has_payload_sub`); it reads the L0
// payload region of the row group and any pack I/O that search needs. Its projected payload
// columns are empty (reference top_k.rs 1506), so CR01 is not blocked by `any_projected`. The take
// in Phase 2 reads the payload of the surviving rows.
// ----------------------------------------------------------------------------------------------

impl ScanMachine {
    /// State 3 (`top_k`) entry: the row groups of `rg_order`, probed by State 2 in order, then
    /// planned by [`Self::plan_top_k_candidates`].
    fn step_top_k_plan(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let run = TopKPlanRun {
            rgs: std::mem::take(&mut self.rg_order),
            kept: Vec::new(),
            probe: None,
        };
        self.advance_top_k_plan(Box::new(run), cancel)
    }

    /// State 3 probing: each row group that survives the bloom and mini-block pruning runs State 2
    /// (`PreProbe`) when it applies (reference `rg_pruned_by_external_packs` with
    /// `allow_pre_wave1_pack_open`, top_k.rs 1664). Row groups that the probe prunes are dropped;
    /// the rest go to the candidate plan, which runs the reference's cached check on them.
    fn advance_top_k_plan(
        &mut self,
        mut run: Box<TopKPlanRun>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let allow_pre_wave1_pack_open = self.resolved_preds.is_empty()
            && self.resolved_filter_exprs.is_empty()
            && self.time_col_idx.is_none()
            && self.resolved_lookups.is_empty();
        loop {
            check_cancel(cancel)?;
            if let Some(mut probe) = run.probe.take() {
                match self.run_pre_probe(&mut probe, cancel)? {
                    ProbeOut::Need => {
                        run.probe = Some(probe);
                        return Ok((ScanState::TopKPlan(run), Some(Emit::Need)));
                    }
                    ProbeOut::Pruned => {}
                    ProbeOut::Unpruned | ProbeOut::MissingPack => run.kept.push(probe.rg_idx),
                }
                continue;
            }
            let Some(rg_idx) = run.rgs.pop_front() else {
                break;
            };
            if !self.lookup_hashes.is_empty()
                && !self.inner.rg_blooms_may_match(rg_idx, &self.lookup_hashes)
            {
                continue;
            }
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                continue;
            }
            let lookup_refs: Vec<(usize, &IdLookup)> = self
                .resolved_lookups
                .iter()
                .map(|(c, lk)| (*c, lk))
                .collect();
            let pred_refs: Vec<(usize, &Predicate)> =
                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
            let subs = Arc::clone(&self.resolved_subs);
            let surviving = self.inner.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                self.time_col_idx,
                &self.time_range,
                &lookup_refs,
                &pred_refs,
                &self.resolved_filter_exprs,
                &subs,
                &self.dict_sub_bitmaps,
            )?;
            if surviving.is_empty() {
                continue;
            }
            if !self.pre_wave1_probe_applies(rg_idx, allow_pre_wave1_pack_open) {
                run.kept.push(rg_idx);
                continue;
            }
            // Evict the transient bytes of the previous row group, as `step_next_rg` does.
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();
            run.probe = Some(Box::new(PreProbe {
                rg_idx,
                surviving,
                clause: 0,
                step: ProbeStep::Analyse,
            }));
        }
        self.plan_top_k_candidates(&run.kept, cancel)
    }

    /// State 3 candidate plan (reference `plan_top_k_candidate_rgs` and the Phase-1 plans of
    /// `scan_top_k_with_limits_and_keys`), over the row groups that the State 2 probe kept.
    fn plan_top_k_candidates(
        &mut self,
        kept: &[usize],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let Some(spec) = self.top_k else {
            return Err(FormatError::Corrupt {
                reason: "top_k plan without a top_k spec",
            });
        };
        let lookup_refs: Vec<(usize, &IdLookup)> = self
            .resolved_lookups
            .iter()
            .map(|(c, lk)| (*c, lk))
            .collect();
        let pred_refs: Vec<(usize, &Predicate)> =
            self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
        let subs = Arc::clone(&self.resolved_subs);
        let candidates = self.inner.plan_top_k_candidate_rgs(
            spec,
            kept,
            self.time_col_idx,
            &self.time_range,
            &lookup_refs,
            &self.lookup_hashes,
            &pred_refs,
            &self.resolved_filter_exprs,
            &subs,
            &self.dict_sub_bitmaps,
            cancel,
        )?;
        if candidates.is_empty() {
            return Ok((ScanState::Done, None));
        }

        let empty_structs = Arc::new(HashMap::new());
        let empty_map: Arc<HashMap<usize, MapReadMode>> = Arc::new(HashMap::new());
        let p1_proj = [spec.col_idx];
        let plans: Vec<Arc<RgIoPlan>> = candidates
            .iter()
            .map(|cand| {
                Arc::new(self.inner.build_rg_io_plan(
                    cand.rg_idx,
                    &cand.surviving_mbs,
                    &p1_proj,
                    &empty_structs,
                    &empty_map,
                    self.time_col_idx,
                    &self.time_range,
                    &lookup_refs,
                    &pred_refs,
                    &self.resolved_filter_exprs,
                    &subs,
                ))
            })
            .collect();
        let shared = self.inner.plan_shared_top_k_p1_wave(
            &candidates,
            &plans,
            spec,
            self.has_payload_sub,
            0,
            self.effective_top_k,
        )?;
        let run = TopKRun {
            spec,
            effective_k: self.effective_top_k,
            candidates,
            plans,
            shared,
            shared_cache: None,
            next: 0,
            cur: false,
            followup: None,
            heap: BinaryHeap::new(),
            null_rows: BinaryHeap::new(),
        };
        Ok((ScanState::TopKScanRg(Box::new(run)), None))
    }

    /// Pushes the evaluated mini-blocks of one candidate into the Top-K heap: each survivor's
    /// order-by column, pruned against the heap cutoff first (reference top_k.rs push loop).
    fn push_top_k_mbs(
        &self,
        run: &mut TopKRun,
        rg_idx: usize,
        active: Vec<ActiveMiniBlock>,
        reader: &BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        let spec = run.spec;
        let effective_k = run.effective_k;
        let order_col = spec.col_idx;
        let order_field =
            self.meta
                .schema_meta
                .schema
                .fields()
                .get(order_col)
                .ok_or(FormatError::Corrupt {
                    reason: "top_k order column out of bounds",
                })?;
        let order_dt = &order_field.data_type;
        let order_dict = self.inner.get_cached_dict(order_col);
        for (mb, mask, mut decoded) in active {
            check_cancel(cancel)?;
            let blk = self.rg_blocks_at(order_col, rg_idx, mb)?;
            if block_pruned_by_heap(blk, order_dt, spec.descending, effective_k, &run.heap) {
                continue;
            }
            let mb_first_row = u64::from(blk.first_row);
            let col = match decoded.remove(&order_col) {
                Some(DecodedPhase1::Col(c)) => c,
                _ => {
                    let raw = if blk.stored_len > 0 {
                        reader.read_block(blk)?
                    } else {
                        Cow::Borrowed(&[][..])
                    };
                    decode_mini_block_selected(&raw, blk, order_dt, order_dict.as_deref(), &mask)?
                }
            };
            push_column_top_k(
                &col,
                &mask,
                mb_first_row,
                spec.descending,
                effective_k,
                &mut run.heap,
                &mut run.null_rows,
            )?;
        }
        Ok(())
    }

    /// State 8, Phase 1: the shared wave (once), then each candidate in bound order, pruned
    /// against the heap. A candidate of a request with substrings runs State 5 (`Wave1Followup`)
    /// before its heap pushes. Ends by planning the Phase-2 take of the winners.
    fn step_top_k_scan(
        &mut self,
        mut run: Box<TopKRun>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&dyn MemoryBudget>,
    ) -> Result<(ScanState, Option<Emit>), FormatError> {
        let spec = run.spec;
        let effective_k = run.effective_k;
        let order_col = spec.col_idx;
        let meta = Arc::clone(&self.meta);
        let order_field =
            meta.schema_meta
                .schema
                .fields()
                .get(order_col)
                .ok_or(FormatError::Corrupt {
                    reason: "top_k order column out of bounds",
                })?;
        let order_dt = &order_field.data_type;

        loop {
            check_cancel(cancel)?;
            // The shared wave covers overlapping candidates; it is fetched before the first one
            // (and again whenever a remote scan dynamically re-batches remaining candidates).
            if run.shared_cache.is_none()
                && let Some(shared) = &run.shared
            {
                let mut wanted: Vec<(u64, u64)> = shared.ranges.clone();
                wanted.extend(self.lazy_wave_ranges(&[], &[], &shared.dict_cols)?);
                if let Some(pending) = self.cetra_wave(&wanted, false)? {
                    self.pending = Some(pending);
                    return Ok((ScanState::TopKScanRg(run), Some(Emit::Need)));
                }
                let cache = self.inner.fetch_blocks_and_lazy(
                    &shared.ranges,
                    &[],
                    &[],
                    &shared.dict_cols,
                )?;
                self.inner
                    .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
                run.shared_cache = Some(Arc::new(cache));
            }
            // Resume the State 5 search of the candidate in flight.
            if let Some(mut f) = run.followup.take() {
                // Reference top_k.rs 1506 passes `&[]` as the projected payload columns.
                if let SubOut::Need = self.drive_followup(&mut f, &[], cancel)? {
                    run.followup = Some(f);
                    return Ok((ScanState::TopKScanRg(run), Some(Emit::Need)));
                }
                let Wave1Followup {
                    rg_idx,
                    p1_reader,
                    active,
                    ..
                } = *f;
                let active: Vec<ActiveMiniBlock> = active.into_iter().collect();
                self.push_top_k_mbs(&mut run, rg_idx, active, &p1_reader, cancel)?;
                run.cur = false;
                continue;
            }
            let ci = if run.cur {
                run.next - 1
            } else {
                if run.next >= run.candidates.len() {
                    break;
                }
                let ci = run.next;
                run.next += 1;
                let rg_idx = run.candidates[ci].rg_idx;
                let heap = &run.heap;
                let mut kept = Vec::with_capacity(run.candidates[ci].surviving_mbs.len());
                for &mb in &run.candidates[ci].surviving_mbs {
                    let blk = self.rg_blocks_at(order_col, rg_idx, mb)?;
                    if !block_pruned_by_heap(blk, order_dt, spec.descending, effective_k, heap) {
                        kept.push(mb);
                    }
                }
                run.candidates[ci].surviving_mbs = kept;
                if run.candidates[ci].surviving_mbs.is_empty() {
                    continue;
                }
                let in_shared = run
                    .shared
                    .as_ref()
                    .is_some_and(|p| p.in_shared_p1.get(ci).copied().unwrap_or(false));
                // Evict transient bytes when leaving a shared wave; keep `.cetra` blocks across
                // candidates of the active shared wave.
                self.staged_packs.clear_staged();
                if !in_shared {
                    self.staged_cetra.clear_staged();
                }
                if !in_shared
                    && self.is_remote
                    && run.heap.len() < run.effective_k
                    && ci + 1 < run.candidates.len()
                    && let Some(next_plan) = self.inner.plan_shared_top_k_p1_wave(
                        &run.candidates,
                        &run.plans,
                        spec,
                        self.has_payload_sub,
                        ci,
                        run.effective_k - run.heap.len(),
                    )?
                {
                    run.shared = Some(next_plan);
                    run.shared_cache = None;
                    run.cur = true;
                    continue;
                }
                run.cur = true;
                ci
            };
            let rg_idx = run.candidates[ci].rg_idx;
            let in_shared = run
                .shared
                .as_ref()
                .is_some_and(|p| p.in_shared_p1.get(ci).copied().unwrap_or(false));
            let shared_hit = if in_shared {
                run.shared_cache.clone()
            } else {
                None
            };
            // The L0 payload region of the row group feeds the substring search (reference
            // `p1_l0_needed`, top_k.rs 1433).
            // The L0 end is checked for every row group, as the reference does (top_k.rs 1434).
            let (l0_offset, l0_end) = match meta.rg_dir.get(rg_idx) {
                Some(rg) => (
                    rg.l0_payload_offset,
                    rg.l0_payload_offset
                        .checked_add(u64::from(rg.l0_payload_len))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "top_k phase1 L0 end overflow",
                        })?,
                ),
                None => {
                    return Err(FormatError::Corrupt {
                        reason: "top_k row group index out of bounds",
                    });
                }
            };
            let l0_span = match meta.rg_dir.get(rg_idx) {
                Some(rg) if self.has_payload_sub && rg.l0_payload_len > 0 => {
                    Some((l0_offset, l0_end))
                }
                _ => None,
            };
            let p1_cache = if let Some(cache) = shared_hit {
                cache
            } else {
                let plan = Arc::clone(&run.plans[ci]);
                let surviving = run.candidates[ci].surviving_mbs.clone();
                let mut p1_ranges: Vec<(u64, u64)> = Vec::new();
                let mut dict_cols: Vec<usize> = Vec::new();
                for &pidx in plan.all_phys_cols() {
                    if (meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                        && surviving.iter().any(|&mb| {
                            meta.rg_blocks(pidx, rg_idx)
                                .get(mb)
                                .is_some_and(|b| b.encoding == Encoding::Dict)
                        })
                    {
                        dict_cols.push(pidx);
                    }
                    for &mb in &surviving {
                        let blk = self.rg_blocks_at(pidx, rg_idx, mb)?;
                        if let Some(span) = block_span(
                            blk.offset,
                            blk.stored_len,
                            "top_k phase1 block length overflow",
                        )? {
                            p1_ranges.push(span);
                        }
                    }
                }
                if let Some(span) = l0_span {
                    p1_ranges.push(span);
                }
                let mut wanted = p1_ranges.clone();
                wanted.extend(self.lazy_wave_ranges(&[], &[], &dict_cols)?);
                if let Some(pending) = self.cetra_wave(&wanted, false)? {
                    self.pending = Some(pending);
                    return Ok((ScanState::TopKScanRg(run), Some(Emit::Need)));
                }
                let cache =
                    Arc::new(
                        self.inner
                            .fetch_blocks_and_lazy(&p1_ranges, &[], &[], &dict_cols)?,
                    );
                self.inner
                    .refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);
                cache
            };

            let plan = Arc::clone(&run.plans[ci]);
            let surviving = run.candidates[ci].surviving_mbs.clone();
            let l0_from_p1 = match l0_span {
                Some((start, end)) => p1_cache
                    .get(&(start, end))
                    .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                    .transpose()?,
                None => None,
            };
            let block_reader = BlockCacheReader::Map {
                primary: Arc::clone(&p1_cache),
                fallback: None,
                missing_reason: "missing top_k phase1 block",
                overflow_reason: "top_k phase1 block key overflow",
            };
            if self.has_payload_sub {
                // Reference dispatch of `eval_phase1_mbs` (stream.rs 1168): one CNF pass over the
                // survivors only with at least two of them, no limit.
                let mode = if surviving.len() >= 2 {
                    FollowupMode::Batched
                } else {
                    FollowupMode::PerMb
                };
                run.followup = Some(Box::new(Wave1Followup {
                    rg_idx,
                    plan,
                    p1_cache,
                    p1_reader: block_reader,
                    l0_from_p1,
                    p1_l0_needed: l0_span.is_some(),
                    p1_l0_end: l0_span.map_or(0, |(_, end)| end),
                    deferred_p1: HashSet::new(),
                    retained: RetainedPackChunks::default(),
                    mode,
                    eval: None,
                    queue: surviving.into(),
                    active: VecDeque::new(),
                    active_rows: 0,
                }));
                continue;
            }
            let retained = RetainedPackChunks::default();
            let lookup_refs: Vec<(usize, &IdLookup)> = self
                .resolved_lookups
                .iter()
                .map(|(c, lk)| (*c, lk))
                .collect();
            let pred_refs: Vec<(usize, &Predicate)> =
                self.resolved_preds.iter().map(|(c, p)| (*c, p)).collect();
            let mut active: Vec<ActiveMiniBlock> = Vec::with_capacity(surviving.len());
            for &mb in &surviving {
                check_cancel(cancel)?;
                let (mask, decoded) = self.inner.eval_phase1_mb(
                    rg_idx,
                    mb,
                    &plan,
                    &[],
                    self.time_col_idx,
                    &self.time_range,
                    &lookup_refs,
                    &pred_refs,
                    &self.resolved_filter_exprs,
                    &self.resolved_subs,
                    &self.dict_sub_bitmaps,
                    None,
                    &block_reader,
                    self.read_threads,
                    &retained,
                    None,
                    cancel,
                )?;
                if mask.count_ones() > 0 {
                    active.push((mb, mask, decoded));
                }
            }
            self.push_top_k_mbs(&mut run, rg_idx, active, &block_reader, cancel)?;
            run.cur = false;
        }

        // Winners in exact ORDER BY order: the non-NULL heap, then NULLS LAST.
        let heap = std::mem::take(&mut run.heap);
        let null_rows = std::mem::take(&mut run.null_rows);
        let mut ordered_rows: Vec<u64> = heap
            .into_sorted_vec()
            .into_iter()
            .map(|e| e.global_row)
            .collect();
        if ordered_rows.len() < effective_k && !null_rows.is_empty() {
            let mut nulls = null_rows.into_vec();
            nulls.sort_unstable();
            let take_nulls = effective_k - ordered_rows.len();
            ordered_rows.extend(nulls.into_iter().take(take_nulls));
        }
        if ordered_rows.is_empty() {
            self.staged_cetra.clear_staged();
            self.staged_packs.clear_staged();
            return Ok((ScanState::Done, None));
        }

        // Phase 2: the winners, taken in row order (`take_rows_inner`'s request).
        let mut sorted_rows = ordered_rows.clone();
        sorted_rows.sort_unstable();
        let already_in_order = ordered_rows == sorted_rows;
        self.staged_packs.clear_staged();
        let take_req = ScanRequest {
            projection: Some(self.proj_indices.clone()),
            map_projections: self.map_projections.clone(),
            field_paths: self.field_paths.clone(),
            read_threads: self.read_threads,
            executor: self.executor.clone(),
            ..ScanRequest::default()
        };
        let take = TakeRowsMachine::new_with_shared_staged(
            Arc::clone(&self.staged_cetra),
            Arc::clone(&self.staged_packs),
            Arc::clone(&self.inner),
            self.is_remote,
            &sorted_rows,
            take_req,
        )?;
        let res_before = budget.as_ref().map(|b| b.size());
        Ok((
            ScanState::TopKTake(Box::new(TopKTakeRun {
                take: Box::new(take),
                taken: Vec::new(),
                ordered_rows,
                sorted_rows,
                already_in_order,
                res_before,
            })),
            None,
        ))
    }

    /// State 8, Phase 2: drives the take to completion, then concatenates and reorders it. Any
    /// error drops the taken batches and rolls the budget back to `res_before`.
    fn advance_top_k_take(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        let ScanState::TopKTake(mut take) = std::mem::replace(&mut self.state, ScanState::Failed)
        else {
            return Err(FormatError::Corrupt {
                reason: "top_k take advanced outside the take state",
            });
        };
        let mut budget = budget;
        match self.drive_top_k_take(&mut take, cancel, budget.as_deref_mut()) {
            Ok(step @ (ScanStep::NeedRanges { .. } | ScanStep::NeedPackOpen { .. })) => {
                self.state = ScanState::TopKTake(take);
                Ok(step)
            }
            Ok(step) => {
                self.state = ScanState::Done;
                Ok(step)
            }
            Err(e) => {
                if let (Some(b), Some(before)) = (budget, take.res_before)
                    && b.size() > before
                {
                    b.shrink(b.size() - before);
                }
                Err(e)
            }
        }
    }

    /// Polls the take until it needs I/O, then concatenates its batches once it is done.
    fn drive_top_k_take(
        &self,
        take: &mut TopKTakeRun,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError> {
        loop {
            match take.take.poll(cancel, budget.as_deref_mut())? {
                ScanStep::Batch { batch, .. } => take.taken.push(batch),
                ScanStep::Done => {
                    let taken = std::mem::take(&mut take.taken);
                    let mut out = concat_and_reorder_top_k_batches(
                        &self.proj_schema,
                        &self.proj_indices,
                        &take.ordered_rows,
                        &take.sorted_rows,
                        take.already_in_order,
                        taken,
                        budget.as_deref_mut(),
                        take.res_before,
                    )?;
                    return Ok(match out.pop() {
                        Some(batch) if !batch.is_empty() => ScanStep::Batch {
                            batch,
                            row_ids: self
                                .include_row_ids
                                .then(|| std::mem::take(&mut take.ordered_rows)),
                        },
                        _ => ScanStep::Done,
                    });
                }
                step => return Ok(step),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::codec::{WriteProfile, ZonePred, ZoneValue};
    use crate::column::{
        DecodedColumn, DecodedFlat, DecodedFlatColumn, FixedBinaryBuffer, MapUtf8Buffer,
        RawUtf8Buffer, Utf8Buffer,
    };
    use crate::io::SliceReader;
    use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
    use crate::reader::SubstringQuery;
    use crate::reader::{IdLookup, InMemoryPackResolver, Predicate, TimeRange};
    use crate::sans_io::{OpenMachine, OpenStep, OpenedCetraMeta};
    use crate::types::{FormatField, PhysicalType, ScalarValue};
    use crate::writer::{
        CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions, test_spans_write_options,
    };

    fn test_schema(nullable_ts: bool) -> Arc<FormatSchema> {
        FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), nullable_ts),
            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
            FormatField::new("status", PhysicalType::Utf8, false),
            FormatField::new("name", PhysicalType::Utf8, false),
            FormatField::new("metadata", PhysicalType::map_utf8(), true),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap()
    }

    /// A written `.cetra` file and, for L1Compact, its external `.ctpk` pack.
    struct Fixture {
        bytes: Vec<u8>,
        pack: Option<([u8; 16], Vec<u8>)>,
    }

    /// Pseudo-random lowercase text of `len` bytes, so payloads do not compress away and the
    /// file stays larger than the 256 KiB retained tail (remote reads then really issue ranges).
    fn noise(seed: usize, len: usize) -> String {
        let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                char::from(b'a' + (x % 26) as u8)
            })
            .collect()
    }

    /// Mirrors `reader::stream` test fixtures (map column, needles in payloads, time-ordered rows,
    /// several row groups). `embedded` writes the L1Compact pack inside the `.cetra` file (Rule A).
    /// How the `start_time` column is laid out in a fixture.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TsLayout {
        /// Ascending, sorted on disk: row groups have disjoint `start_time` ranges.
        Sorted,
        /// A permutation, unsorted on disk: row-group bounds overlap (shared Top-K wave).
        Shuffled,
        /// `Shuffled`, with every 11th `start_time` NULL and the first row group all NULL (NULLS
        /// LAST in Top-K, and a candidate row group without order-by bounds).
        ShuffledNullable,
    }

    fn build_fixture(profile: WriteProfile, embedded: bool) -> Fixture {
        build_fixture_with(profile, embedded, TsLayout::Sorted)
    }

    fn build_fixture_with(profile: WriteProfile, embedded: bool, layout: TsLayout) -> Fixture {
        let schema = test_schema(layout == TsLayout::ShuffledNullable);
        let mut ts_nulls: Vec<bool> = Vec::with_capacity(1_500);
        let n = 1_500usize;
        let mut ts = Vec::with_capacity(n);
        let mut tids: Vec<[u8; 16]> = Vec::with_capacity(n);
        let mut statuses = Vec::with_capacity(n);
        let mut names = Vec::with_capacity(n);
        let mut map_offsets = vec![0u32];
        let mut map_keys = Vec::new();
        let mut map_vals = Vec::new();
        let mut inputs = Vec::with_capacity(n);
        for i in 0..n {
            let slot = match layout {
                TsLayout::Sorted => i,
                TsLayout::Shuffled | TsLayout::ShuffledNullable => (i * 7_919) % n,
            };
            ts.push(10_000 + slot as i64 * 100);
            ts_nulls.push(!(layout == TsLayout::ShuffledNullable && (i % 11 == 0 || i < 96)));
            let mut tid = [0u8; 16];
            tid[0..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
            tids.push(tid);
            statuses.push(if i % 3 == 0 { "ERROR" } else { "OK" });
            names.push(format!("span-op-{}", i % 10));
            map_keys.push("env");
            map_vals.push(if i % 2 == 0 { "prod" } else { "staging" });
            map_keys.push("tier");
            map_vals.push("gold");
            map_offsets.push(map_keys.len() as u32);
            if i % 15 == 0 {
                inputs.push(format!("NEEDLE_HIT_{i}_payload_{}", noise(i, 3_000)));
            } else {
                inputs.push(format!("normal_row_{i}_payload_{}", noise(i + n, 3_000)));
            }
        }
        let map_data = MapUtf8Buffer::try_new(
            map_offsets,
            RawUtf8Buffer::try_from_slices(map_keys).unwrap(),
            RawUtf8Buffer::try_from_slices(map_vals).unwrap(),
            None,
        )
        .unwrap();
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
                        (layout == TsLayout::ShuffledNullable)
                            .then(|| Bitmap::from_bools(&ts_nulls)),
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
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(statuses).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(names.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_data)), None)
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
            n,
        )
        .unwrap();

        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = if layout == TsLayout::Sorted {
            vec![0]
        } else {
            Vec::new()
        };
        opts.row_group_size = 96;
        opts.mini_block_size = 32;

        if profile == WriteProfile::L1Compact && !embedded {
            let pack_id = [0x42u8; 16];
            opts.pack_id = Some(pack_id);
            let pb = ChunkPackBuilder::new_streaming(
                pack_id,
                PackWriteOptions {
                    target_frame_raw_bytes: 32 * 1024,
                    ..PackWriteOptions::default()
                },
                Cursor::new(Vec::new()),
            )
            .unwrap();
            let mut writer =
                CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb))
                    .unwrap();
            writer.write_batch(&batch).unwrap();
            let (statam_cursor, _stats, owned_pack) = writer.finish_into_inner().unwrap();
            let (pack_cursor, _pstats) = owned_pack.unwrap();
            Fixture {
                bytes: statam_cursor.into_inner(),
                pack: Some((pack_id, pack_cursor.into_inner())),
            }
        } else {
            if embedded {
                opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
            }
            let mut out = Vec::new();
            let mut writer = CetraWriter::new(Cursor::new(&mut out), schema, opts, None).unwrap();
            writer.write_batch(&batch).unwrap();
            writer.finish().unwrap();
            Fixture {
                bytes: out,
                pack: None,
            }
        }
    }

    fn resolver_of(fx: &Fixture) -> InMemoryPackResolver {
        let mut resolver = InMemoryPackResolver::new();
        if let Some((pid, pbytes)) = &fx.pack {
            resolver.insert_bytes(*pid, pbytes.clone()).unwrap();
        }
        resolver
    }

    /// A remote-flavoured reader that counts every requested range: one range is one GET on a
    /// real object store. `SimulatedS3Reader` is not used for counting because its 1 MiB block
    /// cache absorbs whole small fixtures at open, which makes every GET count zero.
    struct CountingReader {
        inner: SliceReader,
        remote: bool,
        requests: std::sync::atomic::AtomicU64,
    }

    impl RangeReader for CountingReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.read_range(range)
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.requests
                .fetch_add(ranges.len() as u64, std::sync::atomic::Ordering::Relaxed);
            self.inner.read_ranges(ranges)
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
    }

    /// The external pack of `fx` behind a [`CountingReader`], so its GETs are counted like the
    /// `.cetra` GETs. The pack is opened here; callers reset its counter before the scan.
    fn counted_resolver(
        fx: &Fixture,
        remote: bool,
    ) -> (InMemoryPackResolver, Option<Arc<CountingReader>>) {
        let mut resolver = InMemoryPackResolver::new();
        let mut counter = None;
        if let Some((pid, pbytes)) = &fx.pack {
            let reader = Arc::new(CountingReader {
                inner: SliceReader::new(pbytes.clone()),
                remote,
                requests: std::sync::atomic::AtomicU64::new(0),
            });
            let pack = ChunkPackReader::open(reader.clone()).unwrap();
            resolver.insert(*pid, Arc::new(pack));
            counter = Some(reader);
        }
        (resolver, counter)
    }

    /// A byte source over `fx`, plus its request counter when `remote`.
    fn source(fx: &Fixture, remote: bool) -> (Arc<dyn RangeReader>, Option<Arc<CountingReader>>) {
        let counting = Arc::new(CountingReader {
            inner: SliceReader::new(fx.bytes.clone()),
            remote,
            requests: std::sync::atomic::AtomicU64::new(0),
        });
        (counting.clone(), Some(counting))
    }

    fn gets_of(counter: &Option<Arc<CountingReader>>) -> u64 {
        counter
            .as_ref()
            .map_or(0, |c| c.requests.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn reset_gets(counter: &Option<Arc<CountingReader>>) {
        if let Some(c) = counter {
            c.requests.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Reads the `.cetra` tail with [`OpenMachine`], as a real caller does.
    fn open_meta(src: &dyn RangeReader) -> OpenedCetraMeta {
        let mut machine = OpenMachine::new(src.file_len(), None).unwrap();
        loop {
            match machine.poll().unwrap() {
                OpenStep::NeedRange(range) => {
                    let buf = src.read_range(range).unwrap();
                    machine.feed(buf).unwrap();
                }
                OpenStep::Done(opened) => return *opened,
            }
        }
    }

    type Batches = Vec<(DecodedBatch, Option<Vec<u64>>)>;

    /// Runs the reference `CetraScanIter` and returns its batches with row IDs, the `.cetra` GETs
    /// and the pack GETs of the scan alone (the opens are excluded on both sides).
    fn run_reference(
        fx: &Fixture,
        remote: bool,
        req: ScanRequest,
        with_ids: bool,
    ) -> (Batches, u64, u64) {
        let (src, sim) = source(fx, remote);
        let (resolver, pack_sim) = counted_resolver(fx, remote);
        let reader = Arc::new(CetraReader::open(src, Some(Arc::new(resolver))).unwrap());
        reset_gets(&sim);
        reset_gets(&pack_sim);
        let mut iter = reader.scan_iter(req).unwrap();
        let mut out = Vec::new();
        if with_ids {
            while let Some((batch, ids)) = iter.next_batch_with_row_ids(None, None).unwrap() {
                out.push((batch, Some(ids)));
            }
        } else {
            while let Some(batch) = iter.next_batch(None, None).unwrap() {
                out.push((batch, None));
            }
        }
        (out, gets_of(&sim), gets_of(&pack_sim))
    }

    /// Drives a [`ScanMachine`] to completion, keeping row IDs. Mirrors [`drive_scan_sync`].
    fn drive_collect(
        machine: &mut ScanMachine,
        reader: &dyn RangeReader,
        packs: Option<&dyn PackResolver>,
    ) -> Result<Batches, FormatError> {
        let mut out = Vec::new();
        loop {
            match machine.poll(None, None)? {
                ScanStep::Done => return Ok(out),
                ScanStep::Batch { batch, row_ids } => out.push((batch, row_ids)),
                ScanStep::NeedRanges { requests, .. } => {
                    let mut responses = Vec::with_capacity(requests.len());
                    for req in requests {
                        let bufs = match req.target {
                            IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                            IoTarget::Pack(pack_id) => packs
                                .ok_or(FormatError::MissingPack { pack_id })?
                                .resolve(pack_id)?
                                .read_pack_ranges_raw(&req.ranges)?,
                        };
                        responses.push((req.target, bufs));
                    }
                    machine.feed_ranges(responses)?;
                }
                ScanStep::NeedPackOpen { packs: to_open } => {
                    let opened = to_open
                        .into_iter()
                        .map(|req| {
                            let toc = packs
                                .and_then(|p| p.resolve(req.pack_id).ok())
                                .map(|pack| pack.opened_pack_toc());
                            (req.pack_id, toc)
                        })
                        .collect();
                    machine.feed_pack_opens(opened)?;
                }
            }
        }
    }

    /// Runs a [`ScanMachine`] over the same source. With row IDs it uses [`drive_collect`],
    /// otherwise [`drive_scan_sync`]. Returns the `.cetra` GETs and the pack GETs of the scan.
    fn run_machine(
        fx: &Fixture,
        remote: bool,
        req: ScanRequest,
        with_ids: bool,
    ) -> (Batches, u64, u64) {
        let (src, sim) = source(fx, remote);
        let OpenedCetraMeta {
            meta,
            tail_start,
            tail,
        } = open_meta(src.as_ref());
        let (resolver, pack_sim) = counted_resolver(fx, remote);
        reset_gets(&sim);
        reset_gets(&pack_sim);
        let retained = remote.then_some((tail_start, tail));
        let mut machine =
            ScanMachine::new(Arc::new(meta), remote, retained, req, with_ids).unwrap();
        let out = if with_ids {
            drive_collect(&mut machine, src.as_ref(), Some(&resolver)).unwrap()
        } else {
            drive_scan_sync(&mut machine, src.as_ref(), Some(&resolver), None, None)
                .unwrap()
                .into_iter()
                .map(|b| (b, None))
                .collect()
        };
        (out, gets_of(&sim), gets_of(&pack_sim))
    }

    fn flatten_rows(batches: &[(DecodedBatch, Option<Vec<u64>>)]) -> Vec<Vec<ScalarValue>> {
        let mut rows = Vec::new();
        for (b, _) in batches {
            let c = b.compact().unwrap();
            for r in 0..c.num_rows() {
                let mut vals = Vec::with_capacity(c.columns().len());
                for col in c.columns() {
                    vals.push(col.get_scalar(r).unwrap());
                }
                rows.push(vals);
            }
        }
        rows
    }

    /// Asserts bit-identical batches (count, rows, row IDs when requested) and, on remote
    /// readers, `machine .cetra GETs + machine pack GETs <= reference .cetra GETs + reference pack
    /// GETs`. A payload projection over an external pack must issue pack GETs on the reference.
    fn assert_parity(
        fx: &Fixture,
        remote: bool,
        label: &str,
        mk: &dyn Fn() -> ScanRequest,
        with_ids: bool,
    ) {
        let payload_projected = mk().projection.is_none_or(|p| p.contains(&5));
        let (expected, ref_cetra, ref_pack) = run_reference(fx, remote, mk(), with_ids);
        let (actual, machine_cetra, machine_pack) = run_machine(fx, remote, mk(), with_ids);
        assert_eq!(
            actual.len(),
            expected.len(),
            "{label}: batch count differs (remote={remote})"
        );
        assert_eq!(
            flatten_rows(&actual),
            flatten_rows(&expected),
            "{label}: rows differ (remote={remote})"
        );
        if with_ids {
            let exp_ids: Vec<_> = expected.iter().map(|(_, ids)| ids.clone()).collect();
            let act_ids: Vec<_> = actual.iter().map(|(_, ids)| ids.clone()).collect();
            assert_eq!(
                act_ids, exp_ids,
                "{label}: row IDs differ (remote={remote})"
            );
        }
        let reference_gets = ref_cetra + ref_pack;
        let machine_gets = machine_cetra + machine_pack;
        assert!(
            machine_gets <= reference_gets,
            "{label} (remote={remote}): machine GETs {machine_gets} (cetra {machine_cetra} + pack {machine_pack}) \
             > reference GETs {reference_gets} (cetra {ref_cetra} + pack {ref_pack})"
        );
        // Top-K winners can be served with no pack GET at all (small remote reads come from the
        // retained tail), so the sanity check below does not apply to `top_k` requests. The parity
        // and GET-count checks above still do.
        if remote && fx.pack.is_some() && payload_projected && mk().top_k.is_none() {
            assert!(
                ref_pack > 0,
                "{label}: reference issued no pack GET for an external-pack payload case"
            );
        }
    }

    /// `(name, request builder, with row IDs)`.
    type Case = (&'static str, Box<dyn Fn() -> ScanRequest>, bool);

    fn cases() -> Vec<Case> {
        let mut target_tid = [0u8; 16];
        target_tid[0..8].copy_from_slice(&42u64.to_le_bytes());
        let error_pred =
            || Predicate::new("status", ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())));
        vec![
            (
                "unfiltered",
                Box::new(ScanRequest::default) as Box<dyn Fn() -> ScanRequest>,
                false,
            ),
            (
                "count_star",
                Box::new(|| ScanRequest {
                    projection: Some(vec![]),
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "filtered_narrow",
                Box::new(move || {
                    ScanRequest {
                        projection: Some(vec![0, 2, 4]),
                        time_range: TimeRange::new("start_time", Some(15_000), Some(35_000)),
                        predicates: vec![error_pred()],
                        ..ScanRequest::default()
                    }
                    .with_map_keys("metadata", vec!["env".to_owned()])
                }),
                false,
            ),
            (
                "point_lookup",
                Box::new(move || ScanRequest {
                    id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
                    coalesce_mode: CoalesceMode::Point,
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "auto_lookup",
                Box::new(move || ScanRequest {
                    id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "payload_projection",
                Box::new(|| ScanRequest {
                    projection: Some(vec![0, 5]),
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "payload_projection_filtered",
                Box::new(move || ScanRequest {
                    projection: Some(vec![0, 5]),
                    predicates: vec![error_pred()],
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "reverse_limit",
                Box::new(|| ScanRequest {
                    projection: Some(vec![0, 2]),
                    sort_desc_hint: true,
                    limit: Some(50),
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "forward_limit_filter",
                Box::new(move || ScanRequest {
                    projection: Some(vec![0, 2, 5]),
                    predicates: vec![error_pred()],
                    limit: Some(25),
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "row_groups_subset",
                Box::new(|| ScanRequest {
                    projection: Some(vec![0, 2]),
                    rg_indices: Some(vec![1]),
                    ..ScanRequest::default()
                }),
                false,
            ),
            (
                "row_ids_unfiltered",
                Box::new(|| ScanRequest {
                    projection: Some(vec![0, 2]),
                    limit: Some(40),
                    ..ScanRequest::default()
                }),
                true,
            ),
            (
                "row_ids_filtered",
                Box::new(move || ScanRequest {
                    projection: Some(vec![0, 5]),
                    predicates: vec![error_pred()],
                    ..ScanRequest::default()
                }),
                true,
            ),
        ]
    }

    #[test]
    fn scan_machine_is_send_and_debug_is_privacy_safe() {
        fn assert_send<T: Send>() {}
        assert_send::<ScanMachine>();

        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let req = ScanRequest {
            predicates: vec![Predicate::new(
                "status",
                ZonePred::Eq(ZoneValue::Bytes(b"SECRET_NEEDLE_VALUE".to_vec())),
            )],
            ..ScanRequest::default()
        };
        let machine = ScanMachine::new(Arc::new(opened.meta), false, None, req, false).unwrap();
        let dbg = format!("{machine:?}");
        assert!(dbg.contains("ScanMachine"));
        assert!(
            !dbg.contains("SECRET_NEEDLE"),
            "Debug leaked a predicate value: {dbg}"
        );
    }

    #[test]
    fn scan_machine_matches_reference_across_scan_modes() {
        for (profile, embedded) in [
            (WriteProfile::L0Fast, false),
            (WriteProfile::L1Compact, false),
            (WriteProfile::L1Compact, true),
        ] {
            let fx = build_fixture(profile, embedded);
            for remote in [false, true] {
                for (name, mk, with_ids) in cases() {
                    let label = format!("profile={profile:?} embedded={embedded} case={name}");
                    assert_parity(&fx, remote, &label, mk.as_ref(), with_ids);
                }
            }
        }
    }

    #[test]
    fn scan_machine_limit_zero_and_count_star_cost_no_data_gets() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (empty, gets, _) = run_machine(
            &fx,
            true,
            ScanRequest {
                limit: Some(0),
                ..ScanRequest::default()
            },
            false,
        );
        assert!(empty.is_empty());
        assert_eq!(gets, 0, "limit 0 must not issue any GET");

        let (_, count_gets, _) = run_machine(
            &fx,
            true,
            ScanRequest {
                projection: Some(vec![]),
                ..ScanRequest::default()
            },
            false,
        );
        let (_, reference_gets, _) = run_reference(
            &fx,
            true,
            ScanRequest {
                projection: Some(vec![]),
                ..ScanRequest::default()
            },
            false,
        );
        assert!(count_gets <= reference_gets);
    }

    #[test]
    fn scan_machine_post_done_poll_is_idempotent_and_feeds_are_validated() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (src, _) = source(&fx, true);
        let opened = open_meta(src.as_ref());
        // No retained tail, so the first wave really needs I/O.
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            true,
            None,
            ScanRequest {
                projection: Some(vec![0, 2]),
                ..ScanRequest::default()
            },
            false,
        )
        .unwrap();

        assert_eq!(machine.proj_schema().len(), 2);
        // Feeding before any request is pending is Corrupt.
        let bogus = machine.feed_ranges(vec![(IoTarget::Cetra, vec![Bytes::new()])]);
        assert!(matches!(bogus, Err(FormatError::Corrupt { .. })));

        // The first request is a range read. A wrong target is rejected and keeps the request.
        let (target, ranges) = match machine.poll(None, None).unwrap() {
            ScanStep::NeedRanges { mut requests, .. } => {
                assert_eq!(requests.len(), 1);
                let req = requests.pop().unwrap();
                (req.target, req.ranges)
            }
            other => panic!("expected NeedRanges, got {other:?}"),
        };
        let wrong = if target == IoTarget::Cetra {
            IoTarget::Pack([1u8; 16])
        } else {
            IoTarget::Cetra
        };
        let bufs = src.read_ranges(&ranges).unwrap();
        assert!(matches!(
            machine.feed_ranges(vec![(wrong, bufs.clone())]),
            Err(FormatError::Corrupt { .. })
        ));
        // A poll before feeding repeats the same request.
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedRanges { .. }
        ));
        machine.feed_ranges(vec![(target, bufs)]).unwrap();

        // Drain the machine, then polls after `Done` keep returning `Done`.
        let mut batches = 0usize;
        loop {
            match machine.poll(None, None).unwrap() {
                ScanStep::Done => break,
                ScanStep::Batch { .. } => batches += 1,
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| (req.target, src.read_ranges(&req.ranges).unwrap()))
                        .collect();
                    machine.feed_ranges(responses).unwrap();
                }
                ScanStep::NeedPackOpen { .. } => panic!("unfiltered scan without packs"),
            }
        }
        assert!(batches > 0);
        assert!(matches!(machine.poll(None, None).unwrap(), ScanStep::Done));
        assert!(matches!(machine.poll(None, None).unwrap(), ScanStep::Done));
    }

    #[test]
    fn scan_machine_reports_missing_external_pack() {
        let fx = build_fixture(WriteProfile::L1Compact, false);
        if fx.pack.is_none() {
            return;
        }
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            ScanRequest {
                projection: Some(vec![0, 5]),
                ..ScanRequest::default()
            },
            false,
        )
        .unwrap();
        let err = drive_scan_sync(&mut machine, src.as_ref(), None, None, None).unwrap_err();
        assert!(
            matches!(err, FormatError::MissingPack { .. }),
            "expected MissingPack, got {err:?}"
        );
    }

    #[test]
    fn scan_machine_cancel_and_budget_match_the_reference() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let mk = || ScanRequest {
            projection: Some(vec![0, 5]),
            predicates: vec![Predicate::new(
                "status",
                ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
            )],
            ..ScanRequest::default()
        };

        // Cancellation: a cancelled flag fails the first poll with `Cancelled`, like the reference.
        let cancelled: Arc<dyn CancelFlag> = {
            let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
            flag.cancel();
            flag
        };
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine =
            ScanMachine::new(Arc::new(opened.meta), false, None, mk(), false).unwrap();
        assert!(matches!(
            machine.poll(Some(&cancelled), None),
            Err(FormatError::Cancelled)
        ));
        let reader =
            Arc::new(CetraReader::open(src.clone(), Some(Arc::new(resolver_of(&fx)))).unwrap());
        let mut iter = reader.scan_iter(mk()).unwrap();
        assert!(matches!(
            iter.next_batch(Some(&cancelled), None),
            Err(FormatError::Cancelled)
        ));

        // Budget: a successful scan reserves exactly the batches it yields.
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let resolver = resolver_of(&fx);
        let mut machine =
            ScanMachine::new(Arc::new(opened.meta), false, None, mk(), false).unwrap();
        let mut budget = crate::hooks::FixedMemoryBudget::new(usize::MAX);
        let batches = drive_scan_sync(
            &mut machine,
            src.as_ref(),
            Some(&resolver),
            None,
            Some(&mut budget),
        )
        .unwrap();
        let reserved: usize = batches.iter().map(DecodedBatch::memory_bytes).sum();
        assert!(!batches.is_empty());
        assert_eq!(budget.size(), reserved);

        let reader =
            Arc::new(CetraReader::open(src.clone(), Some(Arc::new(resolver_of(&fx)))).unwrap());
        let mut ref_budget = crate::hooks::FixedMemoryBudget::new(usize::MAX);
        let mut iter = reader.scan_iter(mk()).unwrap();
        while iter
            .next_batch(None, Some(&mut ref_budget))
            .unwrap()
            .is_some()
        {}
        assert_eq!(budget.size(), ref_budget.size());

        // Out of memory: the first batch does not fit, and the budget is back at its start size.
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine =
            ScanMachine::new(Arc::new(opened.meta), false, None, mk(), false).unwrap();
        let mut tiny = crate::hooks::FixedMemoryBudget::new(1);
        let err = drive_scan_sync(
            &mut machine,
            src.as_ref(),
            Some(&resolver),
            None,
            Some(&mut tiny),
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
        assert_eq!(tiny.size(), 0);
    }

    /// A cancel that `poll` sees while the top_k take waits on I/O, after it has reserved batches,
    /// fails the take like any other error: the taken batches are dropped, the budget goes back to
    /// `res_before`, and the machine is `Failed`, so the next poll reports `Corrupt`.
    #[test]
    fn scan_machine_top_k_take_cancel_rolls_the_budget_back_to_res_before() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            top_k_req(0, false, 50),
            false,
        )
        .unwrap();
        let mut budget = crate::hooks::FixedMemoryBudget::new(usize::MAX);
        let mut step = machine.poll(None, Some(&mut budget)).unwrap();
        // Feed the reads until the take first waits on I/O in `TopKTake`.
        let res_before = loop {
            let ScanStep::NeedRanges { requests, .. } = step else {
                panic!("the take ended without waiting on I/O");
            };
            if let ScanState::TopKTake(take) = &machine.state
                && let Some(before) = take.res_before
            {
                break before;
            }
            let responses = requests
                .into_iter()
                .map(|req| (req.target, src.read_ranges(&req.ranges).unwrap()))
                .collect();
            machine.feed_ranges(responses).unwrap();
            step = machine.poll(None, Some(&mut budget)).unwrap();
        };
        // Stand-in for the bytes of batches the take has already reserved: this one-wave fixture
        // queues no batch before its first read, so the reservation is simulated on the budget.
        budget.try_grow(4096).unwrap();
        assert_eq!(budget.size(), res_before + 4096);

        let cancelled: Arc<dyn CancelFlag> = {
            let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
            flag.cancel();
            flag
        };
        let err = machine
            .poll(Some(&cancelled), Some(&mut budget))
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled), "got {err:?}");
        assert_eq!(
            budget.size(),
            res_before,
            "the budget returns to res_before"
        );
        assert!(matches!(machine.state, ScanState::Failed));
        let err = machine.poll(None, Some(&mut budget)).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "got {err:?}");
        assert_eq!(budget.size(), res_before);
    }

    /// After `Done`, `poll` keeps returning `Done` even when the cancel flag is set later.
    #[test]
    fn scan_machine_done_ignores_a_cancel_set_later() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            ScanRequest::default(),
            false,
        )
        .unwrap();
        drive_scan_sync(&mut machine, src.as_ref(), None, None, None).unwrap();
        let cancelled: Arc<dyn CancelFlag> = {
            let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
            flag.cancel();
            flag
        };
        assert!(matches!(
            machine.poll(Some(&cancelled), None),
            Ok(ScanStep::Done)
        ));
    }

    /// The fixture profiles of the substring tests: L0Fast (L0 local payload chunks), L1Compact
    /// with an external pack, and L1Compact with the pack embedded (Rule A).
    fn substring_fixtures() -> Vec<(WriteProfile, bool)> {
        vec![
            (WriteProfile::L0Fast, false),
            (WriteProfile::L1Compact, false),
            (WriteProfile::L1Compact, true),
        ]
    }

    /// `assert_parity` over every substring fixture, local and remote readers.
    fn assert_parity_everywhere(label: &str, mk: &dyn Fn() -> ScanRequest, with_ids: bool) {
        for (profile, embedded) in substring_fixtures() {
            let fx = build_fixture(profile, embedded);
            for remote in [false, true] {
                let label = format!("{label} profile={profile:?} embedded={embedded}");
                assert_parity(&fx, remote, &label, mk, with_ids);
            }
        }
    }

    fn substring_req(
        substrings: Vec<Vec<SubstringQuery>>,
        limit: Option<usize>,
        projection: Option<Vec<usize>>,
    ) -> ScanRequest {
        ScanRequest {
            substrings,
            limit,
            projection,
            ..ScanRequest::default()
        }
    }

    /// The `input` text of row `i` in `build_fixture`, for needles that really occur in payloads.
    fn fixture_input(i: usize) -> String {
        format!("NEEDLE_HIT_{i}_payload_{}", noise(i, 3_000))
    }

    #[test]
    fn scan_machine_substring_matches_reference_short_needle_with_limit() {
        assert_parity_everywhere(
            "short needle with limit",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_substring_ilike_and_long_needle() {
        // 100 bytes: longer than MAX_EDGE_NEEDLE_LEN, so the edge windows split the needle.
        let long: String = fixture_input(30).chars().take(100).collect();
        let long_lower = long.to_ascii_lowercase();
        assert_parity_everywhere(
            "long like",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", long.as_bytes())]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            false,
        );
        assert_parity_everywhere(
            "long ilike",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::ilike("input", long_lower.as_bytes())]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            false,
        );
    }

    #[test]
    fn scan_machine_substring_empty_needle_opens_no_pack() {
        assert_parity_everywhere(
            "empty needle",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", b"")]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            false,
        );

        // Without any pack resolver, the scan must still finish: no pack is ever needed.
        let fx = build_fixture(WriteProfile::L1Compact, false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", b"")]],
                None,
                Some(vec![0, 2]),
            ),
            false,
        )
        .unwrap();
        let mut pack_opens = 0usize;
        loop {
            match machine.poll(None, None).unwrap() {
                ScanStep::Done => break,
                ScanStep::Batch { .. } => {}
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| (req.target, src.read_ranges(&req.ranges).unwrap()))
                        .collect();
                    machine.feed_ranges(responses).unwrap();
                }
                ScanStep::NeedPackOpen { packs: to_open } => {
                    pack_opens += to_open.len();
                    let opened = to_open.into_iter().map(|req| (req.pack_id, None)).collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
            }
        }
        assert_eq!(pack_opens, 0, "an empty needle must not open a pack");
    }

    #[test]
    fn scan_machine_substring_two_byte_needle_matches_reference() {
        assert_parity_everywhere(
            "two-byte needle",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", "NE")]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_substring_mixed_narrow_and_payload_or_clause() {
        assert_parity_everywhere(
            "narrow OR payload",
            &|| {
                substring_req(
                    vec![vec![
                        SubstringQuery::like("name", "span-op-3"),
                        SubstringQuery::like("input", "NEEDLE_HIT_"),
                    ]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_substring_narrow_only_clause_matches_reference() {
        assert_parity_everywhere(
            "narrow only",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("name", "span-op-3")]],
                    Some(20),
                    Some(vec![0, 2]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_substring_retained_chunks_reach_state7() {
        // Payload projected: the chunks the substring search retained must feed State 7, so the
        // remote machine issues no more GETs than the reference (`assert_parity` checks it).
        assert_parity_everywhere(
            "retained chunks",
            &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                    Some(20),
                    Some(vec![0, 5]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_substring_point_lookup_with_payload_needle() {
        // Row 45 has `trace_id` 46 (little-endian, first 8 bytes) and the needle `NEEDLE_HIT_45_`.
        let mut tid = [0u8; 16];
        tid[0..8].copy_from_slice(&46u64.to_le_bytes());
        for needle in ["NEEDLE_HIT_45_", "NEEDLE_HIT_46_"] {
            assert_parity_everywhere(
                &format!("point lookup {needle}"),
                &|| ScanRequest {
                    id_lookups: vec![IdLookup::eq("trace_id", tid)],
                    substrings: vec![vec![SubstringQuery::like("input", needle)]],
                    projection: Some(vec![0, 5]),
                    coalesce_mode: CoalesceMode::Point,
                    ..ScanRequest::default()
                },
                true,
            );
        }
    }

    #[test]
    fn scan_machine_substring_missing_pack_when_needed() {
        let fx = build_fixture(WriteProfile::L1Compact, false);
        if fx.pack.is_none() {
            return;
        }
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                Some(20),
                Some(vec![0, 2]),
            ),
            false,
        )
        .unwrap();
        let err = drive_scan_sync(&mut machine, src.as_ref(), None, None, None).unwrap_err();
        assert!(
            matches!(err, FormatError::MissingPack { .. }),
            "expected MissingPack, got {err:?}"
        );
    }

    #[test]
    fn scan_machine_substring_pruned_by_narrow_filter_needs_no_pack() {
        // No mini-block survives the narrow predicate, so no pack is ever needed.
        let fx = build_fixture(WriteProfile::L1Compact, false);
        if fx.pack.is_none() {
            return;
        }
        let mk = || ScanRequest {
            predicates: vec![Predicate::new(
                "status",
                ZonePred::Eq(ZoneValue::Bytes(b"ZZZ".to_vec())),
            )],
            ..substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                Some(20),
                Some(vec![0, 2]),
            )
        };
        let (expected, _, _) = run_reference(&fx, false, mk(), false);
        assert!(expected.is_empty());
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine =
            ScanMachine::new(Arc::new(opened.meta), false, None, mk(), false).unwrap();
        let batches = drive_scan_sync(&mut machine, src.as_ref(), None, None, None).unwrap();
        assert!(batches.iter().all(|b| b.is_empty()));
    }

    #[test]
    fn scan_machine_substring_cancel_is_honoured_after_first_wave() {
        let fx = build_fixture(WriteProfile::L1Compact, false);
        let (src, _) = source(&fx, true);
        let opened = open_meta(src.as_ref());
        // No retained tail, so the first wave really needs I/O.
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            true,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                Some(20),
                Some(vec![0, 5]),
            ),
            false,
        )
        .unwrap();
        // State 2 opens the pack before the first range wave (reference `rg_pruned_by_external_packs`).
        let resolver = resolver_of(&fx);
        let requests = loop {
            match machine.poll(None, None).unwrap() {
                ScanStep::NeedRanges { requests, .. } => break requests,
                ScanStep::NeedPackOpen { packs: to_open } => {
                    let opened = to_open
                        .into_iter()
                        .map(|req| {
                            let toc = resolver.resolve(req.pack_id).unwrap().opened_pack_toc();
                            (req.pack_id, Some(toc))
                        })
                        .collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
                other => panic!("expected NeedRanges, got {other:?}"),
            }
        };
        let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let cancel: Arc<dyn CancelFlag> = flag.clone();
        flag.cancel();
        let responses = requests
            .into_iter()
            .map(|req| {
                let bufs = match req.target {
                    IoTarget::Pack(id) => resolver
                        .resolve(id)
                        .unwrap()
                        .read_pack_ranges_raw(&req.ranges)
                        .unwrap(),
                    _ => src.read_ranges(&req.ranges).unwrap(),
                };
                (req.target, bufs)
            })
            .collect();
        machine.feed_ranges(responses).unwrap();
        assert!(matches!(
            machine.poll(Some(&cancel), None),
            Err(FormatError::Cancelled)
        ));
    }

    #[test]
    fn scan_machine_substring_debug_never_shows_the_needle() {
        let fx = build_fixture(WriteProfile::L1Compact, false);
        let (src, _) = source(&fx, true);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            true,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", "SECRET_NEEDLE_VALUE")]],
                Some(20),
                Some(vec![0, 5]),
            ),
            false,
        )
        .unwrap();
        for _ in 0..3 {
            let dbg = format!("{machine:?}");
            assert!(
                !dbg.contains("SECRET_NEEDLE"),
                "Debug leaked a substring needle: {dbg}"
            );
            match machine.poll(None, None).unwrap() {
                ScanStep::NeedRanges { requests, .. } => {
                    let responses = requests
                        .into_iter()
                        .map(|req| (req.target, src.read_ranges(&req.ranges).unwrap()))
                        .collect();
                    machine.feed_ranges(responses).unwrap();
                }
                ScanStep::NeedPackOpen { .. } | ScanStep::Batch { .. } | ScanStep::Done => {}
            }
        }
    }

    /// One unlimited, unprojected CR01 case on local and remote readers, with row IDs. The needle
    /// must hit, and the batches and row IDs must match the reference. Returns `(reference cetra,
    /// reference pack, machine cetra, machine pack)` GET counts of the remote run.
    fn cr01_case(fx: &Fixture, label: &str, mk: &dyn Fn() -> ScanRequest) -> (u64, u64, u64, u64) {
        for remote in [false, true] {
            assert_parity(fx, remote, label, mk, true);
        }
        let (expected, _, _) = run_reference(fx, false, mk(), true);
        assert!(
            !flatten_rows(&expected).is_empty(),
            "{label}: the needle must hit"
        );
        let (_, ref_cetra, ref_pack) = run_reference(fx, true, mk(), false);
        let (_, m_cetra, m_pack) = run_machine(fx, true, mk(), false);
        (ref_cetra, ref_pack, m_cetra, m_pack)
    }

    /// `text` sliced to `len` bytes from the start of the hit row `row` (`build_cr01_fixture`).
    fn cr01_needle(row: usize, len: usize) -> String {
        cr01_row_text(row)[..len].to_string()
    }

    #[test]
    fn scan_machine_cr01_short_needle() {
        // 15 bytes: `Cr01PackPlan::Short`. Projection `[0, 1]` leaves `input` unprojected.
        let fx = build_cr01_fixture(false);
        cr01_case(&fx, "cr01 short", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_exact_64_byte_needle() {
        // 64 bytes is the longest needle of the short plan (`MAX_EDGE_NEEDLE_LEN`).
        let fx = build_cr01_fixture(false);
        let needle = cr01_needle(1001, 64);
        cr01_case(&fx, "cr01 exact 64", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", needle.as_str())]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_long_needle() {
        // 80 bytes: `Cr01PackPlan::Long`, the best short window of the needle drives the probes.
        let fx = build_cr01_fixture(false);
        let needle = cr01_needle(1501, 80);
        cr01_case(&fx, "cr01 long 80", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", needle.as_str())]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_multi_chunk_boundary() {
        // 70-byte needles cut at different offsets of the 10 KiB row 3, so some straddle chunk
        // boundaries of the pack (the edge table path, `pack_has_edges`).
        let fx = build_cr01_fixture(false);
        let row = cr01_row_text(3);
        for off in [600usize, 1_400, 2_300, 2_900] {
            let needle = row[off..off + 70].to_string();
            cr01_case(&fx, "cr01 boundary", &|| {
                substring_req(
                    vec![vec![SubstringQuery::like("input", needle.as_str())]],
                    None,
                    Some(vec![0, 1]),
                )
            });
        }
    }

    #[test]
    fn scan_machine_cr01_ilike() {
        // Case-insensitive: the probes are the folded trigrams of the needle.
        let fx = build_cr01_fixture(false);
        cr01_case(&fx, "cr01 ilike", &|| {
            substring_req(
                vec![vec![SubstringQuery::ilike("input", "needle_hit_1001_")]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_two_byte_needle_skips_cr01() {
        // Q3: a needle under three bytes never takes CR01; the machine runs 5c and must read no more
        // than the reference.
        let fx = build_cr01_fixture(false);
        assert_parity_everywhere_on(&fx, "cr01 two byte", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", "_9")]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_non_probeable_needle_falls_back_to_5c() {
        // A 3-byte ILIKE needle of punctuation: the CR01 pack plan is `None`, so every target goes
        // to 5c. The results must still match the reference (no rows hit here).
        let fx = build_cr01_fixture(false);
        assert_parity_everywhere_on(&fx, "cr01 non-probeable", &|| {
            substring_req(
                vec![vec![SubstringQuery::ilike("input", "~~~")]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_skips_ctpk_when_header_proves_no_match() {
        // A needle that occurs nowhere: the CR01 header or the probes prove no match.
        let fx = build_cr01_fixture(false);
        let mk = || {
            substring_req(
                vec![vec![SubstringQuery::like("input", "ZZZ_NOT_IN_ANY_ROW_QQ")]],
                None,
                Some(vec![0, 1]),
            )
        };
        assert_parity_everywhere_on(&fx, "cr01 no match", &mk);
        let (expected, _, _) = run_reference(&fx, true, mk(), false);
        assert!(flatten_rows(&expected).is_empty());
    }

    #[test]
    fn scan_machine_cr01_falls_back_to_5c_when_projected() {
        // A projection that contains the payload column (3): `any_projected`, so no CR01 hoist.
        let fx = build_cr01_fixture(false);
        assert_parity_everywhere_on(&fx, "cr01 projected", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
                None,
                Some(vec![0, 3]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_mixed_projected_group_is_5c() {
        // One OR group over `input` (projected) and `input2` (not projected): the group has a
        // projected target, so it never takes CR01 (reference `!any_projected`).
        let fx = build_cr01_fixture(false);
        let or_group = || {
            vec![
                SubstringQuery::like("input", "NEEDLE_HIT_501_"),
                SubstringQuery::like("input2", "NEEDLE_HIT_501_"),
            ]
        };
        assert_parity_everywhere_on(&fx, "cr01 mixed group", &|| {
            substring_req(vec![or_group()], None, Some(vec![0, 3]))
        });
    }

    #[test]
    fn scan_machine_cr01_multi_column_group() {
        // The same needle on two unprojected payload columns: one group with two CR01 targets.
        let fx = build_cr01_fixture(false);
        cr01_case(&fx, "cr01 multi column", &|| {
            substring_req(
                vec![vec![
                    SubstringQuery::like("input", "NEEDLE_HIT_501_"),
                    SubstringQuery::like("input2", "NEEDLE_HIT_501_"),
                ]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn cetra_spans_wave_requests_a_partly_staged_span_whole() {
        // A span whose middle is already staged is one GET of the whole span (reference
        // `read_ranges`), not the two missing edges.
        let fx = build_cr01_fixture(false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                None,
                Some(vec![0, 3]),
            ),
            false,
        )
        .unwrap();
        let span = 1_000u64..9_000u64;
        let mid = 4_000u64..5_000u64;
        let bytes = src.read_range(mid.clone()).unwrap();
        machine
            .staged_cetra
            .insert_ranges(std::slice::from_ref(&mid), vec![bytes])
            .unwrap();
        match machine
            .cetra_spans_wave(std::slice::from_ref(&span))
            .unwrap()
        {
            Some(Pending::Wire(wire)) => assert_eq!(wire.targets[0].ranges, vec![span.clone()]),
            _ => panic!("the partly staged span must still be requested"),
        }
        // Fully staged: no wave.
        let whole = src.read_range(span.clone()).unwrap();
        machine
            .staged_cetra
            .insert_ranges(std::slice::from_ref(&span), vec![whole])
            .unwrap();
        assert!(
            machine
                .cetra_spans_wave(std::slice::from_ref(&span))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn spans_with_missing_bytes_trims_single_gap_and_keeps_multi_gap_whole() {
        let staged =
            StagedRangeReader::new(100, false, Some((80, Bytes::from(vec![0u8; 20])))).unwrap();
        // Single gap overlapping the retained tail trims to the uncovered prefix.
        assert_eq!(
            spans_with_missing_bytes(&staged, std::slice::from_ref(&(40..100))).unwrap(),
            vec![40..80]
        );
        // Fully covered by the retained tail yields empty.
        assert!(
            spans_with_missing_bytes(&staged, std::slice::from_ref(&(85..100)))
                .unwrap()
                .is_empty()
        );
        // Staging an interior range creates two missing pieces (20..40 and 60..80), so 20..100
        // is requested whole instead of splitting into 2 GETs.
        staged
            .insert_ranges(
                std::slice::from_ref(&(40..60)),
                vec![Bytes::from(vec![1u8; 20])],
            )
            .unwrap();
        assert_eq!(
            spans_with_missing_bytes(&staged, std::slice::from_ref(&(20..100))).unwrap(),
            vec![20..100]
        );
    }

    #[test]
    fn scan_machine_top_k_cr01_with_projected_payload_matches_reference() {
        // Phase 1 of top_k passes no projected payload columns (reference top_k.rs 1506), so the
        // projected `input` (column 3) does not block CR01 in the batched search. The needle hits
        // rows 1, 501, 1001, ..., which span several mini-blocks.
        let fx = build_cr01_fixture(false);
        let mk = || ScanRequest {
            top_k: Some(TopKSpec {
                col_idx: 0,
                descending: false,
                limit: 2_000,
            }),
            ..substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                None,
                Some(vec![0, 3]),
            )
        };
        assert_parity_everywhere_on(&fx, "top_k cr01 projected", &mk);
        let (expected, ref_cetra, ref_pack) = run_reference(&fx, true, mk(), false);
        assert!(!flatten_rows(&expected).is_empty(), "the needle must hit");
        let (actual, m_cetra, m_pack) = run_machine(&fx, true, mk(), false);
        assert_eq!(flatten_rows(&actual), flatten_rows(&expected));
        assert!(
            m_cetra <= ref_cetra,
            "cetra GETs {m_cetra} > reference {ref_cetra}"
        );
        assert!(
            m_pack <= ref_pack,
            "pack GETs {m_pack} > reference {ref_pack}"
        );
    }

    #[test]
    fn scan_machine_cr01_nested_column() {
        // `messages.content` under a `List<Struct<..>>`: CR01 with the ancestor chain map.
        let fx = build_nested_fixture();
        cr01_case(&fx, "cr01 nested", &|| {
            substring_req(
                vec![vec![SubstringQuery::like(
                    "messages.content",
                    "NEEDLE_HIT_",
                )]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_cr01_missing_pack_falls_through_to_5c() {
        // The pack is reported unavailable: the hoist skips CR01, 5c then needs the pack for the
        // needle's chunk rows and fails with `MissingPack`, as the reference does.
        let fx = build_cr01_fixture(false);
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_501_")]],
                None,
                Some(vec![0, 1]),
            ),
            false,
        )
        .unwrap();
        let err = drive_scan_sync(&mut machine, src.as_ref(), None, None, None).unwrap_err();
        assert!(
            matches!(err, FormatError::MissingPack { .. }),
            "expected MissingPack, got {err:?}"
        );
    }

    #[test]
    fn scan_machine_cr01_embedded_pack() {
        // The pack lives inside `.cetra`: the same CR01 cases, with `.cetra` reads.
        let fx = build_cr01_fixture(true);
        assert!(fx.pack.is_none());
        let needle = cr01_needle(501, 15);
        assert_parity_everywhere_on(&fx, "cr01 embedded", &|| {
            substring_req(
                vec![vec![SubstringQuery::like("input", needle.as_str())]],
                None,
                Some(vec![0, 1]),
            )
        });
        let (expected, _, _) = run_reference(
            &fx,
            true,
            substring_req(
                vec![vec![SubstringQuery::like("input", needle.as_str())]],
                None,
                Some(vec![0, 1]),
            ),
            false,
        );
        assert!(!flatten_rows(&expected).is_empty());
    }

    /// `len` bytes of text drawn from a 64-word vocabulary by a seeded walk. Random lowercase text
    /// (the older fixtures) left the pack frames unindexed (`unindexed_frames`), which makes the
    /// CR01 pack plan `None`; this text keeps every frame indexed, so the plan is `Some`.
    fn cr01_words(seed: usize, len: usize) -> String {
        let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = String::with_capacity(len + 8);
        while out.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.push_str(&noise((x % 64) as usize, 6));
            out.push(' ');
        }
        out.truncate(len);
        out
    }

    /// The text of row `row` of `build_cr01_fixture` (a hit row: `NEEDLE_HIT_<row>_` and filler).
    fn cr01_row_text(row: usize) -> String {
        if row == 3 {
            format!("NEEDLE_HIT_3_{}", cr01_words(3, 10_240))
        } else {
            format!("NEEDLE_HIT_{row}_{}", cr01_words(row, 300))
        }
    }

    /// The CR01 fixture, after `reader::eval`'s `cr01_wave_fixture`: 8,192 L1Compact rows in one row
    /// group of eight 1,024-row mini-blocks, with `input` (column 3) an external payload in one pack.
    /// Its frames are trigram-indexed, which the CR01 plan needs (`unindexed_frames`). Rows 1, 501,
    /// 1001, ... hold `NEEDLE_HIT_<row>_` and 300 bytes of low-entropy text, row 3 a 10 KiB payload
    /// that starts with `NEEDLE_HIT_3_`, and every 16th row a short inline value.
    fn build_cr01_fixture(embedded: bool) -> Fixture {
        build_cr01_fixture_with(embedded, true, true)
    }

    /// [`build_cr01_fixture`] with its inline rows (`inline_rows`) and its 10 KiB row 3 (`big_row`)
    /// optional. Without inline rows every payload is external, so the blocks carry
    /// `BLOCK_FLAG_NO_INLINE_PAYLOADS` and State 2 applies. Without the 10 KiB row the pack has no
    /// chunk-boundary edges (`edge_table_len == 0`), which `pack_short_circuits_all` requires for
    /// a pack-level short-circuit.
    fn build_cr01_fixture_with(embedded: bool, inline_rows: bool, big_row: bool) -> Fixture {
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("trace_tag", PhysicalType::Utf8, false),
                FormatField::new("day", PhysicalType::Date32, false),
                FormatField::new("input", PhysicalType::Utf8, true),
                FormatField::new("input2", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );
        let n = 8_192usize;
        let mut ids = Vec::with_capacity(n);
        let mut tags = Vec::with_capacity(n);
        let mut days = Vec::with_capacity(n);
        let mut inputs = Vec::with_capacity(n);
        for i in 0..n {
            ids.push(i as i64);
            tags.push(format!("trace_{:04}", i % 64));
            days.push((i % 30) as i32);
            inputs.push(if inline_rows && i % 16 == 0 {
                format!("in_{i:05}")
            } else if (big_row && i == 3) || i % 500 == 1 {
                cr01_row_text(i)
            } else {
                format!("row_{i:06}_{}", cr01_words(i, 300))
            });
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(tags.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Date32(days), None).unwrap(),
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
            n,
        )
        .unwrap();
        let pack_id = [0x77u8; 16];
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.payload_cols = vec!["input".to_owned(), "input2".to_owned()];
        opts.mini_block_size = 1_024;
        opts.row_group_size = 8_192;
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                target_frame_raw_bytes: 16 * 1024,
                codec: crate::format::Codec::Zstd,
                zstd_level: 1,
                compress_toc_lz4: true,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        if embedded {
            opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
            let mut out = Vec::new();
            let mut writer =
                CetraWriter::new(Cursor::new(&mut out), Arc::clone(&schema), opts, None).unwrap();
            writer.write_batch(&batch).unwrap();
            writer.finish().unwrap();
            return Fixture {
                bytes: out,
                pack: None,
            };
        }
        let mut statam = Vec::new();
        {
            let mut writer = CetraWriter::new(
                Cursor::new(&mut statam),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            writer.write_batch(&batch).unwrap();
            writer.finish().unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        Fixture {
            bytes: statam,
            pack: Some((pack_id, pack_bytes)),
        }
    }

    /// `messages: List<Struct<role, content>>` with `content` an external payload (the shape of
    /// take.rs `take_rows_machine_nested_list_struct_payload_matches_reader_with_field_paths`).
    /// Rows 0..16 are NULL lists, 16..32 empty ones, 32..48 hold one message each. Every third
    /// message starts with `NEEDLE_HIT_<row>`, and each content is 160 KiB of noise, so the pack
    /// exceeds the 1 MiB remote S3 block prefetch (`S3_CACHE_BLOCK_BYTES`) and remote reads issue ranges.
    fn build_nested_fixture() -> Fixture {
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
        .unwrap();

        let n = 48usize;
        let mut list_nulls = Bitmap::new_ones(n);
        for r in 0..16 {
            list_nulls.set(r, false).unwrap();
        }
        let mut offsets = Vec::with_capacity(n + 1);
        offsets.push(0u32);
        let mut roles: Vec<&str> = Vec::new();
        let mut contents: Vec<String> = Vec::new();
        for r in 0..n {
            if r >= 32 {
                roles.push(if r % 2 == 0 { "user" } else { "assistant" });
                let marker = if r % 3 == 0 {
                    format!("NEEDLE_HIT_{r}_")
                } else {
                    format!("plain_{r}_")
                };
                contents.push(format!("{marker}{}", noise(r, 160 * 1024)));
            }
            offsets.push(roles.len() as u32);
        }
        let content_refs: Vec<&str> = contents.iter().map(String::as_str).collect();
        let struct_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(crate::column::DecodedStruct {
                    fields: msg_fields,
                    columns: vec![
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(roles).unwrap()),
                                None,
                            )
                            .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(content_refs).unwrap(),
                                ),
                                Some(Bitmap::new_ones(contents.len())),
                            )
                            .unwrap(),
                        ),
                    ],
                    row_count: contents.len(),
                })),
                None,
            )
            .unwrap(),
        );
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .unwrap(),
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
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let pack_id = [0x51u8; 16];
        let mut pack_builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.pack_id = Some(pack_id);
        opts.mini_block_size = 16;
        opts.row_group_size = n;
        opts.payload_cols = vec!["messages.content".to_owned()];
        let mut bytes = Vec::new();
        {
            let mut writer = CetraWriter::new(
                Cursor::new(&mut bytes),
                schema,
                opts,
                Some(&mut pack_builder),
            )
            .unwrap();
            writer.write_batch(&batch).unwrap();
            writer.finish().unwrap();
        }
        let mut pack = Vec::new();
        pack_builder.finish(&mut pack).unwrap();
        Fixture {
            bytes,
            pack: Some((pack_id, pack)),
        }
    }

    /// `assert_parity` with row IDs on local and remote readers. Returns the reference's
    /// `.cetra` and pack GETs of the remote scan.
    fn assert_parity_and_gets(
        fx: &Fixture,
        label: &str,
        mk: &dyn Fn() -> ScanRequest,
    ) -> (u64, u64) {
        for remote in [false, true] {
            assert_parity(fx, remote, label, mk, true);
        }
        let (_, ref_cetra, ref_pack) = run_reference(fx, true, mk(), false);
        (ref_cetra, ref_pack)
    }

    #[test]
    fn scan_machine_batched_substring_unlimited_l0_fast() {
        // Unlimited, several row groups with three mini-blocks each: the batched CNF pass.
        let fx = build_fixture(WriteProfile::L0Fast, false);
        for remote in [false, true] {
            assert_parity(
                &fx,
                remote,
                "batched unlimited l0 fast",
                &|| {
                    substring_req(
                        vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                        None,
                        Some(vec![0, 2]),
                    )
                },
                true,
            );
        }
    }

    #[test]
    fn scan_machine_batched_substring_dedups_pack_waves_across_mbs() {
        // The error predicate keeps about a third of every mini-block, so several mini-blocks
        // survive per row group. One stepper pass over all of them must not read more pack
        // GETs than the reference (`assert_parity` checks `<=`).
        assert_parity_everywhere(
            "batched dedup pack waves",
            &|| ScanRequest {
                predicates: vec![Predicate::new(
                    "status",
                    ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
                )],
                ..substring_req(
                    vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                    None,
                    Some(vec![0, 5]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_batched_substring_nested_and_mixed_or() {
        // A nested external payload, and a clause that ORs a narrow child column with it.
        let fx = build_nested_fixture();
        let (_, ref_pack) = assert_parity_and_gets(&fx, "batched nested", &|| {
            substring_req(
                vec![vec![SubstringQuery::like(
                    "messages.content",
                    "NEEDLE_HIT_",
                )]],
                None,
                Some(vec![0, 1]),
            )
        });
        assert!(ref_pack > 0, "the reference must read the nested pack");
        assert_parity_and_gets(&fx, "batched nested OR narrow", &|| {
            substring_req(
                vec![vec![
                    SubstringQuery::like("messages.role", "assist"),
                    SubstringQuery::like("messages.content", "NEEDLE_HIT_"),
                ]],
                None,
                Some(vec![0, 1]),
            )
        });
    }

    #[test]
    fn scan_machine_batched_substring_two_groups_same_column() {
        // Two disjuncts on `input` with different needles and case folding: two payload groups
        // in one clause, the second one searched over what the first one left.
        assert_parity_everywhere(
            "batched two groups",
            &|| {
                substring_req(
                    vec![vec![
                        SubstringQuery::like("input", "NEEDLE_HIT_3"),
                        SubstringQuery::ilike("input", "needle_hit_30_"),
                    ]],
                    None,
                    Some(vec![0, 5]),
                )
            },
            true,
        );
    }

    #[test]
    fn scan_machine_batched_substring_narrow_filters_to_zero_skips_pack_reads() {
        // The first clause (narrow only) matches no row, so the scan reads no pack and returns
        // nothing, on remote and local readers. On this fixture the trigram pruning of the row
        // group fires before Wave 1, so this test does not reach the batched narrow stage; no
        // fixture reaches it yet (`kept.is_empty()` in `followup_batched`).
        let fx = build_fixture(WriteProfile::L1Compact, false);
        let mk = || {
            substring_req(
                vec![
                    vec![SubstringQuery::like("name", "no-such-span-zzz")],
                    vec![SubstringQuery::like("input", "NEEDLE_HIT_")],
                ],
                None,
                Some(vec![0, 5]),
            )
        };
        for remote in [false, true] {
            let (expected, _, ref_pack) = run_reference(&fx, remote, mk(), false);
            let (actual, _, machine_pack) = run_machine(&fx, remote, mk(), false);
            assert!(flatten_rows(&expected).is_empty());
            assert!(flatten_rows(&actual).is_empty());
            assert_eq!(ref_pack, 0, "the reference reads no pack");
            assert_eq!(
                machine_pack, 0,
                "the machine reads no pack (remote={remote})"
            );
        }
    }

    #[test]
    fn scan_machine_substring_nested_external_payload() {
        // Nested `List<Struct<..., ExternalPayload>>`: the ancestor chain map and the item to row
        // folding run, with and without a limit. Five rows hold the needle.
        let fx = build_nested_fixture();
        let mk_limit = || {
            substring_req(
                vec![vec![SubstringQuery::like(
                    "messages.content",
                    "NEEDLE_HIT_",
                )]],
                Some(3),
                Some(vec![0, 1]),
            )
        };
        let mk_all = || {
            substring_req(
                vec![vec![SubstringQuery::like(
                    "messages.content",
                    "NEEDLE_HIT_",
                )]],
                None,
                Some(vec![0, 1]),
            )
        };
        assert_parity_and_gets(&fx, "nested limit", &mk_limit);
        let (expected, _, _) = run_reference(&fx, true, mk_all(), false);
        assert_eq!(flatten_rows(&expected).len(), 5);
        assert_parity_and_gets(&fx, "nested unlimited", &mk_all);
    }

    /// `assert_parity` on one fixture, local and remote readers, with row IDs.
    fn assert_parity_everywhere_on(fx: &Fixture, label: &str, mk: &dyn Fn() -> ScanRequest) {
        for remote in [false, true] {
            assert_parity(fx, remote, label, mk, true);
        }
    }

    #[test]
    fn scan_machine_substring_l0_local_chunks() {
        // L0Fast rows over 256 bytes (`INLINE_PAYLOAD_THRESHOLD`) are chunked into the L0-local
        // region and no pack exists, so every hit lives in L0-local chunks. The hit rows
        // (0, 15, ..., 1485) can therefore only come from `eval_l0_local_chunks_substring`.
        let fx = build_fixture(WriteProfile::L0Fast, false);
        assert!(fx.pack.is_none());
        let mk_limit = || {
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                Some(20),
                Some(vec![0, 2]),
            )
        };
        let mk_all = || {
            substring_req(
                vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                None,
                Some(vec![0, 2]),
            )
        };
        assert_parity_everywhere_on(&fx, "l0 local limit", &mk_limit);
        let (expected, ref_cetra, _) = run_reference(&fx, true, mk_all(), false);
        assert!(ref_cetra > 0, "the reference must read the L0 region");
        assert_eq!(flatten_rows(&expected).len(), 100);
        let (actual, machine_cetra, _) = run_machine(&fx, true, mk_all(), false);
        assert!(machine_cetra > 0, "the machine must read the L0 region");
        assert_eq!(flatten_rows(&actual), flatten_rows(&expected));
    }

    fn top_k_req(col_idx: usize, descending: bool, limit: usize) -> ScanRequest {
        ScanRequest {
            top_k: Some(TopKSpec {
                col_idx,
                descending,
                limit,
            }),
            ..ScanRequest::default()
        }
    }

    const TOP_K_SHAPES: [(WriteProfile, bool); 3] = [
        (WriteProfile::L0Fast, false),
        (WriteProfile::L1Compact, false),
        (WriteProfile::L1Compact, true),
    ];

    #[test]
    fn scan_machine_top_k_matches_reference_asc_desc_and_projections() {
        for (profile, embedded) in TOP_K_SHAPES {
            for layout in [TsLayout::Sorted, TsLayout::Shuffled] {
                let fx = build_fixture_with(profile, embedded, layout);
                for remote in [false, true] {
                    let shapes: Vec<Case> = vec![
                        ("asc7_ids", Box::new(|| top_k_req(0, false, 7)), true),
                        ("desc7_ids", Box::new(|| top_k_req(0, true, 7)), true),
                        ("desc50", Box::new(|| top_k_req(0, true, 50)), false),
                        (
                            "asc_k_above_rows",
                            Box::new(|| top_k_req(0, false, 2_000)),
                            true,
                        ),
                        (
                            "count_only_ids",
                            Box::new(|| ScanRequest {
                                projection: Some(vec![]),
                                ..top_k_req(0, false, 20)
                            }),
                            true,
                        ),
                        (
                            "payload_projection",
                            Box::new(|| ScanRequest {
                                projection: Some(vec![0, 5]),
                                ..top_k_req(0, true, 30)
                            }),
                            true,
                        ),
                        (
                            "req_limit_caps_spec",
                            Box::new(|| ScanRequest {
                                limit: Some(5),
                                ..top_k_req(0, false, 20)
                            }),
                            true,
                        ),
                    ];
                    for (name, mk, with_ids) in shapes {
                        let label = format!(
                            "top_k profile={profile:?} embedded={embedded} layout={layout:?} case={name}"
                        );
                        assert_parity(&fx, remote, &label, mk.as_ref(), with_ids);
                    }
                }
            }
        }
    }

    #[test]
    fn scan_machine_top_k_with_narrow_filters_matches_reference() {
        for (profile, embedded) in TOP_K_SHAPES {
            let fx = build_fixture(profile, embedded);
            let error_only = || ScanRequest {
                predicates: vec![Predicate::new(
                    "status",
                    ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
                )],
                ..top_k_req(0, true, 10)
            };
            let no_match = || ScanRequest {
                predicates: vec![Predicate::new(
                    "status",
                    ZonePred::Eq(ZoneValue::Bytes(b"MISSING".to_vec())),
                )],
                ..top_k_req(0, false, 10)
            };
            for remote in [false, true] {
                assert_parity(&fx, remote, "top_k narrow ERROR", &error_only, true);
                assert_parity(&fx, remote, "top_k narrow no match", &no_match, true);
            }
        }
    }

    #[test]
    fn scan_machine_top_k_overlapping_row_groups_match_reference() {
        for (profile, embedded) in TOP_K_SHAPES {
            let fx = build_fixture_with(profile, embedded, TsLayout::Shuffled);
            for remote in [false, true] {
                assert_parity(&fx, remote, "overlap asc", &|| top_k_req(0, false, 7), true);
                assert_parity(
                    &fx,
                    remote,
                    "overlap desc",
                    &|| top_k_req(0, true, 300),
                    true,
                );
            }
        }
    }

    #[test]
    fn scan_machine_top_k_nulls_sort_last_like_the_reference() {
        for (profile, embedded) in TOP_K_SHAPES {
            let fx = build_fixture_with(profile, embedded, TsLayout::ShuffledNullable);
            for remote in [false, true] {
                // More rows than there are non-NULL `start_time`s: the NULL rows fill the tail.
                assert_parity(
                    &fx,
                    remote,
                    "nulls asc all",
                    &|| top_k_req(0, false, 2_000),
                    true,
                );
                assert_parity(
                    &fx,
                    remote,
                    "nulls desc all",
                    &|| top_k_req(0, true, 2_000),
                    true,
                );
                let error_rows_k480 = || ScanRequest {
                    predicates: vec![Predicate::new(
                        "status",
                        ZonePred::Eq(ZoneValue::Bytes(b"ERROR".to_vec())),
                    )],
                    ..top_k_req(0, false, 480)
                };
                assert_parity(&fx, remote, "nulls narrow k480", &error_rows_k480, true);
            }
        }
    }

    #[test]
    fn scan_machine_top_k_limit_zero_costs_no_get() {
        let fx = build_fixture(WriteProfile::L0Fast, false);
        let (empty, gets, _) = run_machine(&fx, true, top_k_req(0, true, 0), false);
        assert!(empty.is_empty());
        assert_eq!(gets, 0, "top_k limit 0 must not issue any GET");
        let (empty, gets, _) = run_machine(
            &fx,
            true,
            ScanRequest {
                limit: Some(0),
                ..top_k_req(0, true, 9)
            },
            true,
        );
        assert!(empty.is_empty());
        assert_eq!(gets, 0, "req.limit 0 must not issue any GET");
    }

    #[test]
    fn scan_machine_top_k_out_of_memory_rolls_the_budget_back() {
        let fx = build_fixture_with(WriteProfile::L1Compact, false, TsLayout::Shuffled);
        let (src, _) = source(&fx, true);
        let opened = open_meta(src.as_ref());
        let (resolver, _) = counted_resolver(&fx, true);
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            true,
            Some((opened.tail_start, opened.tail)),
            top_k_req(0, false, 300),
            false,
        )
        .unwrap();
        let mut tiny = crate::hooks::FixedMemoryBudget::new(64);
        let err = drive_scan_sync(
            &mut machine,
            src.as_ref(),
            Some(&resolver),
            None,
            Some(&mut tiny),
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
        assert_eq!(tiny.size(), 0, "a failed top_k leaves no reservation");
    }

    /// Polls (no cancel) until the machine is in a state whose `Debug` name contains `state` and
    /// it asks for bytes there. Feeds nothing: the caller decides what to do with the wait.
    /// Returns `false` if the machine finishes or fails first.
    fn poll_until_awaiting(machine: &mut ScanMachine, state: &str, src: &dyn RangeReader) -> bool {
        for _ in 0..10_000 {
            let in_state = format!("{machine:?}").contains(state);
            match machine.poll(None, None) {
                Ok(ScanStep::NeedRanges { requests, .. }) => {
                    if in_state && requests.iter().any(|r| matches!(r.target, IoTarget::Cetra)) {
                        return true;
                    }
                    let responses = requests
                        .into_iter()
                        .map(|req| (req.target, src.read_ranges(&req.ranges).unwrap()))
                        .collect();
                    machine.feed_ranges(responses).unwrap();
                }
                Ok(ScanStep::NeedPackOpen { packs: to_open }) => {
                    let opened = to_open.into_iter().map(|req| (req.pack_id, None)).collect();
                    machine.feed_pack_opens(opened).unwrap();
                }
                Ok(ScanStep::Done | ScanStep::Batch { .. }) | Err(_) => return false,
            }
        }
        false
    }

    #[test]
    fn scan_machine_top_k_cancel_during_phase_one_and_take() {
        let fx = build_fixture_with(WriteProfile::L0Fast, false, TsLayout::Shuffled);
        for state in ["TopKScanRg", "TopKTake"] {
            let (src, _) = source(&fx, true);
            let opened = open_meta(src.as_ref());
            let mut machine = ScanMachine::new(
                Arc::new(opened.meta),
                true,
                Some((opened.tail_start, opened.tail)),
                top_k_req(0, true, 40),
                true,
            )
            .unwrap();
            assert!(
                poll_until_awaiting(&mut machine, state, src.as_ref()),
                "machine never awaited I/O in {state}"
            );
            let cancelled: Arc<dyn CancelFlag> = {
                let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
                flag.cancel();
                flag
            };
            assert!(
                matches!(
                    machine.poll(Some(&cancelled), None),
                    Err(FormatError::Cancelled)
                ),
                "cancel in {state} must fail with Cancelled"
            );
        }
    }

    #[test]
    fn scan_machine_top_k_wrong_feed_in_take_fails_the_machine() {
        let fx = build_fixture_with(WriteProfile::L0Fast, false, TsLayout::Shuffled);
        let (src, _) = source(&fx, true);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            true,
            Some((opened.tail_start, opened.tail)),
            top_k_req(0, true, 40),
            true,
        )
        .unwrap();
        assert!(
            poll_until_awaiting(&mut machine, "TopKTake", src.as_ref()),
            "machine never awaited I/O in TopKTake"
        );
        // The take awaits bytes from `.cetra`; feeding a pack target is a protocol error.
        let err = machine
            .feed_ranges(vec![(IoTarget::Pack([0x11; 16]), Vec::new())])
            .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }), "got {err:?}");
        assert!(format!("{machine:?}").contains("Failed"));
        assert!(matches!(
            machine.poll(None, None),
            Err(FormatError::Corrupt { .. })
        ));
    }
    /// What a [`drive_traced`] run observed.
    #[derive(Default)]
    struct Trace {
        /// The state the machine was in for each `NeedPackOpen` it emitted.
        pack_opens: Vec<&'static str>,
        /// Every `.cetra` range the machine requested, with the state that requested it. An
        /// embedded pack is read this way, so its open shows here rather than in `pack_opens`.
        cetra_ranges: Vec<(&'static str, Range<u64>)>,
    }

    impl Trace {
        /// Whether `state` opened a pack, by a pack open or by reading an embedded pack's bytes.
        fn opened_in(&self, state: &'static str) -> bool {
            self.pack_opens.contains(&state) || self.cetra_ranges.iter().any(|(s, _)| *s == state)
        }
    }

    /// Drives `machine` like [`drive_collect`], recording the pack opens (with their state) and
    /// the `.cetra` ranges. `packs: None` answers every pack open with "missing".
    fn drive_traced(
        machine: &mut ScanMachine,
        reader: &dyn RangeReader,
        packs: Option<&dyn PackResolver>,
        trace: &mut Trace,
    ) -> Result<Batches, FormatError> {
        let mut out = Vec::new();
        loop {
            match machine.poll(None, None)? {
                ScanStep::Done => return Ok(out),
                ScanStep::Batch { batch, row_ids } => out.push((batch, row_ids)),
                ScanStep::NeedRanges { requests, .. } => {
                    let state = machine.state.name();
                    let mut responses = Vec::with_capacity(requests.len());
                    for req in requests {
                        if matches!(req.target, IoTarget::Cetra) {
                            trace
                                .cetra_ranges
                                .extend(req.ranges.iter().cloned().map(|r| (state, r)));
                        }
                        let bufs = match req.target {
                            IoTarget::Cetra => reader.read_ranges(&req.ranges)?,
                            IoTarget::Pack(pack_id) => packs
                                .ok_or(FormatError::MissingPack { pack_id })?
                                .resolve(pack_id)?
                                .read_pack_ranges_raw(&req.ranges)?,
                        };
                        responses.push((req.target, bufs));
                    }
                    machine.feed_ranges(responses)?;
                }
                ScanStep::NeedPackOpen { packs: to_open } => {
                    let state = machine.state.name();
                    let opened = to_open
                        .into_iter()
                        .map(|req| {
                            trace.pack_opens.push(state);
                            let toc = packs
                                .and_then(|p| p.resolve(req.pack_id).ok())
                                .map(|pack| pack.opened_pack_toc());
                            (req.pack_id, toc)
                        })
                        .collect();
                    machine.feed_pack_opens(opened)?;
                }
            }
        }
    }

    /// The `.cetra` byte spans of every column block of every row group: the Wave-1 and Phase-2
    /// data reads of a scan.
    fn rg_block_spans(meta: &CetraFileMeta) -> Vec<Range<u64>> {
        let mut spans = Vec::new();
        for pidx in 0..meta.col_dir.len() {
            for rg_idx in 0..meta.rg_dir.len() {
                for blk in meta.rg_blocks(pidx, rg_idx) {
                    if let Ok(Some((start, end))) =
                        block_span(blk.offset, blk.stored_len, "test block span")
                    {
                        spans.push(start..end);
                    }
                }
            }
        }
        spans
    }

    /// Asserts that no `.cetra` range the machine requested overlaps a row group's data block.
    fn assert_no_rg_block_reads(trace: &Trace, spans: &[Range<u64>], label: &str) {
        for (state, r) in &trace.cetra_ranges {
            assert!(
                !spans.iter().any(|s| r.start < s.end && s.start < r.end),
                "{label}: state {state} read row-group block bytes {r:?}"
            );
        }
    }

    /// Runs a traced machine over `fx` (remote reader, resolver present) and returns its trace.
    /// It keeps no retained tail, so every data read it makes reaches the trace: with the tail the
    /// small test files are served from memory and their reads are not recorded.
    fn traced_machine(
        fx: &Fixture,
        remote: bool,
        req: ScanRequest,
    ) -> (Batches, Trace, Vec<Range<u64>>) {
        let (src, _) = source(fx, remote);
        let OpenedCetraMeta { meta, .. } = open_meta(src.as_ref());
        let spans = rg_block_spans(&meta);
        let (resolver, _) = counted_resolver(fx, remote);
        let mut machine = ScanMachine::new(Arc::new(meta), remote, None, req, true).unwrap();
        let mut trace = Trace::default();
        let out = drive_traced(&mut machine, src.as_ref(), Some(&resolver), &mut trace).unwrap();
        (out, trace, spans)
    }

    /// Top-K over `id` (ascending or descending, limit 5) with the substring `NEEDLE_HIT_` on
    /// `input`, unprojected (CR01-eligible) and projected. Rows 1, 3, 501, ..., 7501 hit.
    #[test]
    fn scan_machine_top_k_with_substrings_asc_and_desc() {
        for embedded in [false, true] {
            let fx = build_cr01_fixture(embedded);
            for descending in [false, true] {
                for projection in [vec![0, 1], vec![0, 1, 3]] {
                    let label = format!(
                        "top_k substrings embedded={embedded} desc={descending} proj={projection:?}"
                    );
                    cr01_case(&fx, &label, &|| ScanRequest {
                        projection: Some(projection.clone()),
                        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                        ..top_k_req(0, descending, 5)
                    });
                }
            }
        }
    }

    /// `top_k` with substrings on multi-row-group files (external and embedded packs, sorted and
    /// shuffled layouts: the shared Phase-1 wave), ascending and descending, row IDs included.
    #[test]
    fn scan_machine_top_k_with_substrings_multi_row_group() {
        for embedded in [false, true] {
            for layout in [TsLayout::Sorted, TsLayout::Shuffled] {
                let fx = build_fixture_with(WriteProfile::L1Compact, embedded, layout);
                for descending in [false, true] {
                    let label = format!(
                        "top_k multi-rg embedded={embedded} layout={layout:?} desc={descending}"
                    );
                    let mk = || ScanRequest {
                        substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]],
                        ..top_k_req(0, descending, 7)
                    };
                    cr01_case(&fx, &label, &mk);
                }
            }
        }
    }

    /// State 2 during `top_k` planning: a needle absent from every pack prunes every candidate row
    /// group before Phase 1. The probe opens the packs in `TopKPlan` and reads no row-group block.
    #[test]
    fn scan_machine_top_k_with_substrings_state2_prunes_row_groups() {
        for (name, fx, probes, prunes) in state2_fixtures() {
            for descending in [false, true] {
                let mk = || ScanRequest {
                    substrings: vec![vec![SubstringQuery::like("input", "QXZ")]],
                    ..top_k_req(0, descending, 5)
                };
                let label = format!("top_k state2 {name} desc={descending}");
                assert_parity(&fx, false, &label, &mk, true);
                assert_parity(&fx, true, &label, &mk, true);
                let (out, trace, spans) = traced_machine(&fx, true, mk());
                assert!(flatten_rows(&out).is_empty(), "{label}: needle is absent");
                assert_eq!(
                    trace.opened_in("TopKPlan"),
                    probes,
                    "{label}: the top_k probe runs (or not) as the fixture expects"
                );
                if prunes {
                    assert!(
                        trace.pack_opens.iter().all(|s| *s == "TopKPlan"),
                        "{label}: pack opens outside the top_k probe: {:?}",
                        trace.pack_opens
                    );
                    assert_no_rg_block_reads(&trace, &spans, &label);
                }
            }
        }
    }

    /// State 2 (`PrePlanPackShortCircuit`): a needle absent from every pack prunes every row group
    /// before its Wave 1. The probe opens the packs, and no row-group block is read.
    #[test]
    fn scan_machine_state2_zero_hit_pack_short_circuit_reads_no_rg_blocks() {
        for (name, fx, probes, prunes) in state2_fixtures() {
            let mk = || {
                substring_req(
                    vec![vec![SubstringQuery::like("input", "QXZ")]],
                    None,
                    Some(vec![0, 1]),
                )
            };
            let label = format!("state2 zero hit {name}");
            cr01_case_or_parity(&fx, &label, &mk);
            let (out, trace, spans) = traced_machine(&fx, true, mk());
            assert!(flatten_rows(&out).is_empty(), "{label}: needle is absent");
            assert_eq!(
                trace.opened_in("PrePlanPackShortCircuit"),
                probes,
                "{label}: State 2 runs (or not) as the fixture expects"
            );
            if prunes {
                assert!(
                    trace
                        .pack_opens
                        .iter()
                        .all(|s| *s == "PrePlanPackShortCircuit"),
                    "{label}: pack opens outside State 2: {:?}",
                    trace.pack_opens
                );
                assert_no_rg_block_reads(&trace, &spans, &label);
            }
        }
    }

    /// The State 2 fixtures `(name, fixture, probes, prunes)`, for remote readers. `probes`: the
    /// probe runs (it opens a pack or reads its trigram section). `prunes`: a needle absent from the
    /// pack prunes the row group before its Wave 1 (no block read). The CR01 layout without inline
    /// rows and without its 10 KiB row has no chunk-boundary edges, and its trigram section
    /// short-circuits the needle, on external and embedded packs alike. The external multi-row-group
    /// `build_fixture` pack uses high-entropy payloads so its `ExternalPackHint` has
    /// `ts03_len == 0` and State 2 skips opening it upfront (`probes: false`), whereas the embedded
    /// multi-row-group pack has no external hint, so it is probed without short-circuiting.
    fn state2_fixtures() -> Vec<(&'static str, Fixture, bool, bool)> {
        vec![
            (
                "external multi-rg",
                build_fixture(WriteProfile::L1Compact, false),
                false,
                false,
            ),
            (
                "cr01 external",
                build_cr01_fixture_with(false, false, false),
                true,
                true,
            ),
            (
                "cr01 embedded",
                build_cr01_fixture_with(true, false, false),
                true,
                true,
            ),
            (
                "embedded multi-rg",
                build_fixture(WriteProfile::L1Compact, true),
                true,
                false,
            ),
        ]
    }

    /// Parity on local and remote readers, and the GET counts of the remote run. An empty result
    /// is allowed (no `cr01_case` hit check).
    fn cr01_case_or_parity(
        fx: &Fixture,
        label: &str,
        mk: &dyn Fn() -> ScanRequest,
    ) -> (u64, u64, u64, u64) {
        for remote in [false, true] {
            assert_parity(fx, remote, label, mk, true);
        }
        let (_, ref_cetra, ref_pack) = run_reference(fx, true, mk(), false);
        let (_, m_cetra, m_pack) = run_machine(fx, true, mk(), false);
        (ref_cetra, ref_pack, m_cetra, m_pack)
    }

    /// State 2 never opens a pack for a needle under three bytes: no `PrePlanPackShortCircuit`
    /// pack open, and the results match the reference.
    #[test]
    fn scan_machine_state2_short_needle_opens_no_pack() {
        for embedded in [false, true] {
            let fx = build_fixture(WriteProfile::L1Compact, embedded);
            for needle in ["QZ", ""] {
                let mk = || {
                    substring_req(
                        vec![vec![SubstringQuery::like("input", needle)]],
                        None,
                        Some(vec![0, 2]),
                    )
                };
                let label = format!("state2 short needle {needle:?} embedded={embedded}");
                let _ = cr01_case_or_parity(&fx, &label, &mk);
                let (_, trace, _) = traced_machine(&fx, true, mk());
                assert!(
                    !trace.opened_in("PrePlanPackShortCircuit"),
                    "{label}: State 2 opened a pack: {:?}",
                    trace.pack_opens
                );
            }
        }
    }

    /// A pack State 2 cannot open ("missing") is not a prune: the row group falls through to
    /// Wave 1, and the scan fails with `MissingPack` where it needs the pack's rows. With the
    /// resolver present the result matches the reference.
    #[test]
    fn scan_machine_state2_missing_pack_falls_through_to_wave1() {
        let fx = build_cr01_fixture_with(false, false, false);
        let mk = || {
            substring_req(
                vec![vec![SubstringQuery::like("input", "QXZ")]],
                None,
                Some(vec![0, 2]),
            )
        };
        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(Arc::new(opened.meta), false, None, mk(), true).unwrap();
        let mut trace = Trace::default();
        let err = drive_traced(&mut machine, src.as_ref(), None, &mut trace).unwrap_err();
        assert!(
            matches!(err, FormatError::MissingPack { .. }),
            "expected MissingPack, got {err:?}"
        );
        assert_eq!(
            trace.pack_opens.first().copied(),
            Some("PrePlanPackShortCircuit"),
            "the probe must try the pack first: {:?}",
            trace.pack_opens
        );
        let _ = cr01_case_or_parity(&fx, "state2 missing pack", &mk);
    }

    /// The inline fast path (5a): `in_` (3 bytes) is in no pack, so every pack short-circuits it,
    /// and it matches only inline payloads (every 16th row of `build_cr01_fixture`). The inline
    /// stepper runs; unlimited (batched) and with a limit (per mini-block).
    #[test]
    fn scan_machine_inline_fast_path_runs_unlimited_and_limited() {
        for embedded in [false, true] {
            let fx = build_cr01_fixture_with(embedded, true, false);
            for limit in [None, Some(10)] {
                let mk = || {
                    substring_req(
                        vec![vec![SubstringQuery::like("input", "in_")]],
                        limit,
                        Some(vec![0, 1]),
                    )
                };
                let label = format!("inline fast path embedded={embedded} limit={limit:?}");
                cr01_case(&fx, &label, &mk);
            }
        }
    }

    #[test]
    fn scan_machine_multi_entry_feed_errors_restore_pending_atomically() {
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};

        let fx = build_fixture(WriteProfile::L1Compact, false);
        let (pack0_id, pack0_bytes) = fx.pack.as_ref().expect("L1Compact external pack").clone();
        let pack1_id = [0x99u8; 16];
        let mut pb1 = ChunkPackBuilder::new(pack1_id, PackWriteOptions::default());
        pb1.intern_chunk(b"second-pack-chunk").unwrap();
        let mut pack1_bytes = Vec::new();
        pb1.finish(&mut pack1_bytes).unwrap();

        let pack0 = ChunkPackReader::open(Arc::new(SliceReader::new(pack0_bytes.clone()))).unwrap();
        let pack1 = ChunkPackReader::open(Arc::new(SliceReader::new(pack1_bytes.clone()))).unwrap();
        let toc0 = pack0.opened_pack_toc();
        let toc1 = pack1.opened_pack_toc();

        let (src, _) = source(&fx, false);
        let opened = open_meta(src.as_ref());
        let mut machine = ScanMachine::new(
            Arc::new(opened.meta),
            false,
            None,
            ScanRequest::default(),
            false,
        )
        .unwrap();

        // Part 1: multi-entry `Pending::PackOpens`.
        let pending_opens = vec![
            PackOpenRequest {
                pack_id: pack0_id,
                relative_path: "p0.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: pack1_id,
                relative_path: "p1.ctpk".to_owned(),
            },
        ];
        machine.pending = Some(Pending::PackOpens(pending_opens.clone()));

        // Wrong-variant `feed_ranges` must not drop `Pending::PackOpens`.
        assert!(matches!(
            machine.feed_ranges(vec![(IoTarget::Cetra, Vec::new())]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedPackOpen { ref packs } if *packs == pending_opens
        ));

        // Bad count in `feed_pack_opens` restores `self.pending` without mutating `staged_packs`.
        assert!(matches!(
            machine.feed_pack_opens(vec![(pack0_id, Some(toc0.clone()))]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!machine.staged_packs.is_known(pack0_id));
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedPackOpen { ref packs } if *packs == pending_opens
        ));

        // Wrong `pack_id` in second entry restores `self.pending` without registering entry 0.
        assert!(matches!(
            machine.feed_pack_opens(vec![
                (pack0_id, Some(toc0.clone())),
                ([0xEEu8; 16], Some(toc1.clone())),
            ]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!machine.staged_packs.is_known(pack0_id));
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedPackOpen { ref packs } if *packs == pending_opens
        ));

        // Mismatched TOC `postscript.pack_id` in second entry also fails atomically.
        assert!(matches!(
            machine.feed_pack_opens(vec![
                (pack0_id, Some(toc0.clone())),
                (pack1_id, Some(toc0.clone())),
            ]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(!machine.staged_packs.is_known(pack0_id));
        assert!(!machine.staged_packs.is_known(pack1_id));
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedPackOpen { ref packs } if *packs == pending_opens
        ));

        // Valid feed registers both packs and clears `self.pending`.
        machine
            .feed_pack_opens(vec![(pack0_id, Some(toc0)), (pack1_id, Some(toc1))])
            .unwrap();
        assert!(machine.staged_packs.is_known(pack0_id));
        assert!(machine.staged_packs.is_known(pack1_id));
        assert!(machine.pending.is_none());

        // Part 2: multi-target `Pending::Wire` across `Cetra` and `Pack(pack0_id)`.
        let cetra_range = 0..16u64;
        let pack_range = 0..16u64;
        let cetra_buf = src.read_range(cetra_range.clone()).unwrap();
        let pack_buf = Bytes::copy_from_slice(&pack0_bytes[0..16]);

        machine.pending = Some(Pending::Wire(PendingWire {
            targets: vec![
                PendingTarget {
                    target: IoTarget::Cetra,
                    ranges: vec![cetra_range.clone()],
                    sink: Sink::Cetra,
                },
                PendingTarget {
                    target: IoTarget::Pack(pack0_id),
                    ranges: vec![pack_range.clone()],
                    sink: Sink::Pack {
                        pack_id: pack0_id,
                        rel: vec![pack_range.clone()],
                    },
                },
            ],
            prefetch_packs: Vec::new(),
        }));

        // Wrong-variant `feed_pack_opens` must not drop `Pending::Wire`.
        assert!(matches!(
            machine.feed_pack_opens(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedRanges { ref requests, .. } if requests.len() == 2
        ));

        // Bad count restores `self.pending` without mutating `staged_cetra` or `staged_packs`.
        assert!(matches!(
            machine.feed_ranges(vec![(IoTarget::Cetra, vec![cetra_buf.clone()])]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(
            machine
                .staged_cetra
                .read_range(cetra_range.clone())
                .is_err()
        );
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedRanges { ref requests, .. } if requests.len() == 2
        ));

        // Wrong target in second entry leaves `staged_cetra` unstaged and restores `self.pending`.
        assert!(matches!(
            machine.feed_ranges(vec![
                (IoTarget::Cetra, vec![cetra_buf.clone()]),
                (IoTarget::Pack(pack1_id), vec![pack_buf.clone()]),
            ]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(
            machine
                .staged_cetra
                .read_range(cetra_range.clone())
                .is_err()
        );
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedRanges { ref requests, .. } if requests.len() == 2
        ));

        // Wrong buffer length in second entry leaves `staged_cetra` unstaged and restores `self.pending`.
        let (staged_p0, _) = machine.staged_packs.get_open(pack0_id).unwrap();
        assert!(matches!(
            machine.feed_ranges(vec![
                (IoTarget::Cetra, vec![cetra_buf.clone()]),
                (IoTarget::Pack(pack0_id), vec![pack_buf.slice(..15)]),
            ]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(
            machine
                .staged_cetra
                .read_range(cetra_range.clone())
                .is_err()
        );
        assert!(staged_p0.read_range(pack_range.clone()).is_err());
        assert!(matches!(
            machine.poll(None, None).unwrap(),
            ScanStep::NeedRanges { ref requests, .. } if requests.len() == 2
        ));

        // Valid feed commits both targets atomically.
        machine
            .feed_ranges(vec![
                (IoTarget::Cetra, vec![cetra_buf.clone()]),
                (IoTarget::Pack(pack0_id), vec![pack_buf.clone()]),
            ])
            .unwrap();
        assert_eq!(
            machine.staged_cetra.read_range(cetra_range).unwrap(),
            cetra_buf
        );
        assert_eq!(staged_p0.read_range(pack_range).unwrap(), pack_buf);
        assert!(machine.pending.is_none());
    }
}
