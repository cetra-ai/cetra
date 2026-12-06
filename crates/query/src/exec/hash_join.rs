//! Spillable Grace `HashJoin`, `LeftSemi`, `LeftAnti`, and bounded `CrossJoin` execution.

use std::cmp::Ordering;
use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use cetra_column::{
    Batch, Bitmap, CancelToken, Column, ColumnError, DataType, Field, FlatData, Reservation,
    ScalarValue, Schema, Selection,
};

use crate::error::QueryError;
use crate::eval::{
    ElemRef, EventsRef, LinksRef, MapRef, bitmap_mem_bytes, build_flat_from_sources,
    compare_decimals, eval_expr, eval_filter, f64_canonical_bits, f64_cmp, list_ref_at,
    list_ref_elem, list_ref_len,
};
use crate::exec::{
    ExecContext, PartitionStream, SpillAppender, SpillFile, SpillManager, SpillReader,
};
use crate::ir::{EvalContext, Expr};

use super::pipeline::transfer_or_grow;

/// Number of hash partitions created on each Grace spill pass.
pub const NUM_JOIN_PARTITIONS: usize = 32;
const _: () = assert!(NUM_JOIN_PARTITIONS == 32);

#[inline]
fn join_partition(h: u64) -> usize {
    (h >> 59) as usize
}

/// Maximum recursive salted re-partitioning depth before failing with [`QueryError::TooLarge`].
pub const MAX_JOIN_SPILL_DEPTH: usize = 4;

const CANCEL_CHECK_MASK: usize = 1023;
const SPILL_FRAME_MIN_BYTES: usize = 4096;
/// Upper bound on the frame-budget component of in-memory join headroom (4 MiB).
/// Prevents a large query memory cap (e.g. 2 GiB) from inflating `pull_headroom` to
/// hundreds of MiB when sibling spillable consumers (e.g. `PartitionSortStream`)
/// register lazily after RHS draining begins.
const MAX_JOIN_HEADROOM_FRAME_BYTES: usize = 4 * 1024 * 1024;
const PARALLEL_RIGHT_DRAIN_PER_TASK_MIN_BYTES: usize = 256 * 1024;

#[inline]
fn live_join_frame_budget(pool: &cetra_column::ScopedPool) -> usize {
    (pool.spill_share() / 8).clamp(SPILL_FRAME_MIN_BYTES, MAX_JOIN_HEADROOM_FRAME_BYTES)
}

/// Physical join type executed by [`execute_hash_join`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    /// Inner equi-join.
    Inner,
    /// Left outer join (unmatched left rows padded with `NULL`s on the right).
    Left,
    /// Right outer join (unmatched right rows padded with `NULL`s on the left).
    Right,
    /// Full outer join (unmatched rows on either side padded with `NULL`s).
    Full,
    /// Left semi-join (emits each matching left row at most once; output schema is `left` only).
    LeftSemi,
    /// Left anti-join (emits each non-matching left row once; output schema is `left` only).
    LeftAnti,
    /// Null-aware left anti-join for SQL `NOT IN (SELECT ...)`:
    /// - if the build side has any `NULL` key, emits 0 rows;
    /// - else if the build side is non-empty, drops left rows with `NULL` key and emits unmatched non-null left rows;
    /// - else (build side is empty), emits all left rows including those with `NULL` key.
    LeftAntiNullAware,
    /// Cartesian product (empty keys; unspillable build buffer).
    Cross,
}

/// Specification for [`execute_hash_join`].
#[derive(Debug, Clone, PartialEq)]
pub struct HashJoinSpec {
    /// Join variant.
    pub join_type: JoinType,
    /// Equi-join key expressions evaluated on the left (probe) side (empty iff [`JoinType::Cross`]).
    pub left_keys: Vec<Expr>,
    /// Equi-join key expressions evaluated on the right (build) side (empty iff [`JoinType::Cross`]).
    pub right_keys: Vec<Expr>,
    /// Whether `NULL` keys compare equal (`false` for SQL `ON a = b`, `true` for `INTERSECT`/`EXCEPT`).
    pub null_equals_null: bool,
    /// Optional non-equi residual predicate bound against combined `(left_cols..., right_cols...)` schema.
    pub residual_filter: Option<Expr>,
}

/// Computes the output schema of a join between `left` and `right`.
///
/// - [`JoinType::LeftSemi`] / [`JoinType::LeftAnti`] / [`JoinType::LeftAntiNullAware`]: returns `left` schema only.
/// - [`JoinType::Inner`] / [`JoinType::Cross`]: concatenates `left` + `right` unchanged.
/// - [`JoinType::Left`] / [`JoinType::Right`] / [`JoinType::Full`]: concatenates `left` + `right`,
///   widening non-matching side(s) to `nullable: true`.
pub fn join_output_schema(join_type: JoinType, left: &Schema, right: &Schema) -> Arc<Schema> {
    if matches!(
        join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) {
        return Arc::new(left.clone());
    }
    let widen_left = matches!(join_type, JoinType::Right | JoinType::Full);
    let widen_right = matches!(join_type, JoinType::Left | JoinType::Full);
    let mut fields = Vec::with_capacity(left.len() + right.len());
    for f in left.fields() {
        fields.push(Field::new(
            f.name.clone(),
            f.data_type.clone(),
            f.nullable || widen_left,
        ));
    }
    for f in right.fields() {
        fields.push(Field::new(
            f.name.clone(),
            f.data_type.clone(),
            f.nullable || widen_right,
        ));
    }
    Schema::try_new_arc(fields).unwrap_or_else(|_| Arc::new(left.clone()))
}

/// Executes a join between `left` (probe) and `right` (build) partition streams, returning
/// a single [`PartitionStream`] with schema [`join_output_schema`].
pub fn execute_hash_join(
    left: Vec<Box<dyn PartitionStream>>,
    left_schema: Arc<Schema>,
    right: Vec<Box<dyn PartitionStream>>,
    right_schema: Arc<Schema>,
    spec: HashJoinSpec,
    ctx: &ExecContext,
) -> Result<Box<dyn PartitionStream>, QueryError> {
    validate_spec(&spec, &left_schema, &right_schema)?;

    let output_schema = join_output_schema(spec.join_type, &left_schema, &right_schema);
    let combined_schema = if matches!(
        spec.join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) {
        join_output_schema(JoinType::Inner, &left_schema, &right_schema)
    } else {
        Arc::clone(&output_schema)
    };

    let left_key_evals = compile_key_evals(&spec.left_keys, &left_schema)?;
    let right_key_evals = compile_key_evals(&spec.right_keys, &right_schema)?;
    let batch_size = ctx.batch_size.max(1);

    let phase = if spec.join_type == JoinType::Cross {
        let build_res = ctx.pool.register("cross_join_build", false);
        Phase::Cross(Box::new(CrossState {
            right_streams: right.into(),
            left_streams: left.into(),
            right_batches: Vec::new(),
            total_right_rows: 0,
            build_res,
            built: false,
            cur_left: None,
            left_row: 0,
            right_batch_idx: 0,
            right_row: 0,
        }))
    } else {
        let build_res = ctx.pool.register("hash_join_build", true);
        Phase::BuildRight(Box::new(BuildRightState {
            right_streams: right.into(),
            left_streams: Some(left.into()),
            buffered_batches: Vec::new(),
            buffered_computed_keys: Vec::new(),
            buffered_rows: 0,
            max_batch_bytes: 0,
            spilled: false,
            spill_immediately: false,
            build_writers: new_writer_array(),
            build_res,
        }))
    };

    let pull_res = ctx.pool.register("hash_join_pull", false);
    let scratch_res = ctx.pool.register("hash_join_scratch", false);
    let pending_res = ctx.pool.register("hash_join_pending", false);

    Ok(Box::new(HashJoinStream {
        spec,
        left_schema,
        right_schema,
        output_schema,
        combined_schema,
        left_key_evals,
        right_key_evals,
        ctx: ctx.clone(),
        batch_size,
        pull_res,
        scratch_res,
        pending_res,
        pending_out: VecDeque::new(),
        phase,
    }))
}

/// Immutable in-memory probe table shared across parallel [`JoinType::LeftSemi`],
/// [`JoinType::LeftAnti`], and [`JoinType::LeftAntiNullAware`] probe streams.
pub struct SharedProbeTable {
    join_type: JoinType,
    null_equals_null: bool,
    right_key_types: Vec<DataType>,
    inner: ProbeTableInner,
    _build_res: Reservation,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedProbeTable>();
};

impl fmt::Debug for SharedProbeTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedProbeTable")
            .field("join_type", &self.join_type)
            .field("null_equals_null", &self.null_equals_null)
            .field("key_count", &self.right_key_types.len())
            .field("reserved_bytes", &self._build_res.size())
            .finish()
    }
}

enum ProbeTableInner {
    Fixed16(Fixed16HashSet),
    General(GeneralProbeTable),
}

struct GeneralProbeTable {
    table: BuildTable,
    right_key_evals: Vec<KeyEval>,
    seed: u64,
}

/// Outcome of [`try_build_semi_anti_probe_table`].
#[derive(Debug)]
pub enum ProbeTableBuildOutcome {
    /// Build side produced zero non-null rows (and no `NULL` keys for `LeftAntiNullAware`).
    Empty,
    /// `LeftAntiNullAware` encountered at least one `NULL` key on the build side, so every
    /// probe row is rejected.
    AlwaysEmpty,
    /// Build side fit in memory; probe table is ready for [`probe_semi_anti_streams`].
    Ready(Arc<SharedProbeTable>),
    /// Build side exceeded the query memory share or cap; caller should fall back to spillable
    /// [`execute_hash_join`].
    TooLargeForMemory,
}

#[inline]
fn hash_fixed16(k: &[u8; 16], seed: u64) -> u64 {
    let lo = u64::from_le_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
    let hi = u64::from_le_bytes([k[8], k[9], k[10], k[11], k[12], k[13], k[14], k[15]]);
    splitmix64(mix_u64(mix_u64(seed, lo), hi))
}

struct Fixed16HashSet {
    keys: Vec<[u8; 16]>,
    hashes: Vec<u64>,
    buckets: Vec<u32>,
    next: Vec<u32>,
    seed: u64,
}

impl fmt::Debug for Fixed16HashSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fixed16HashSet")
            .field("len", &self.keys.len())
            .field("buckets", &self.buckets.len())
            .finish()
    }
}

enum ProbeResult {
    None,
    All,
    Mask { mask: Bitmap },
}

#[inline]
fn try_for_each_selected_row(
    selection: &Selection,
    raw_len: usize,
    cancel: &CancelToken,
    mut f: impl FnMut(usize) -> Result<bool, QueryError>,
) -> Result<usize, QueryError> {
    let mut matched = 0usize;
    match selection {
        Selection::All => {
            for r in 0..raw_len {
                if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                if f(r)? {
                    matched += 1;
                }
            }
        }
        Selection::Mask(mask) => {
            for (step, r) in mask.iter_ones().enumerate() {
                if (step & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                if f(r)? {
                    matched += 1;
                }
            }
        }
        Selection::Indices(indices) => {
            for (step, &idx) in indices.iter().enumerate() {
                if (step & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                if f(idx as usize)? {
                    matched += 1;
                }
            }
        }
    }
    Ok(matched)
}

impl Fixed16HashSet {
    fn max_index_bytes(total_rows: usize) -> (usize, usize) {
        let num_buckets = (total_rows.saturating_mul(2)).next_power_of_two().max(16);
        let bytes = total_rows
            .saturating_mul(size_of::<[u8; 16]>() + size_of::<u64>() + 4)
            .saturating_add(num_buckets.saturating_mul(4));
        (bytes, num_buckets)
    }

    fn memory_bytes(&self) -> usize {
        self.keys.len() * size_of::<[u8; 16]>()
            + self.hashes.len() * size_of::<u64>()
            + self.next.len() * 4
            + self.buckets.len() * 4
    }

    #[inline]
    fn insert(&mut self, k: [u8; 16]) {
        let h = hash_fixed16(&k, self.seed);
        let mask = self.buckets.len() - 1;
        let slot = (h as usize) & mask;
        let mut cur = self.buckets[slot];
        while cur != 0 {
            let idx = (cur - 1) as usize;
            if self.hashes[idx] == h && self.keys[idx] == k {
                return;
            }
            cur = self.next[idx];
        }
        let idx = self.keys.len();
        self.keys.push(k);
        self.hashes.push(h);
        self.next.push(self.buckets[slot]);
        self.buckets[slot] = (idx as u32) + 1;
    }

    #[inline]
    fn contains(&self, k: &[u8; 16]) -> bool {
        let h = hash_fixed16(k, self.seed);
        let mask = self.buckets.len() - 1;
        let mut cur = self.buckets[(h as usize) & mask];
        while cur != 0 {
            let idx = (cur - 1) as usize;
            if self.hashes[idx] == h && self.keys[idx] == *k {
                return true;
            }
            cur = self.next[idx];
        }
        false
    }

    fn insert_column(&mut self, col: &Column, cancel: &CancelToken) -> Result<(), QueryError> {
        match col {
            Column::Flat(fc) => {
                if let FlatData::FixedBytes16(vals) = fc.data() {
                    match fc.nulls() {
                        Some(nulls) => {
                            for (r, &k) in vals.iter().enumerate() {
                                if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                                    return Err(QueryError::Cancelled);
                                }
                                if nulls.get(r) {
                                    self.insert(k);
                                }
                            }
                        }
                        None => {
                            for (r, &k) in vals.iter().enumerate() {
                                if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                                    return Err(QueryError::Cancelled);
                                }
                                self.insert(k);
                            }
                        }
                    }
                    return Ok(());
                }
            }
            Column::Const { value, len } => {
                if *len > 0
                    && let ScalarValue::FixedBytes16(k) = value
                {
                    self.insert(*k);
                }
                return Ok(());
            }
            Column::Dict(d) => {
                if let FlatData::FixedBytes16(vals) = d.values().data() {
                    let code_nulls = d.nulls();
                    let val_nulls = d.values().nulls();
                    for (r, &code) in d.codes().iter().enumerate() {
                        if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                            return Err(QueryError::Cancelled);
                        }
                        if code_nulls.is_some_and(|bm| !bm.get(r)) {
                            continue;
                        }
                        let c = code as usize;
                        if val_nulls.is_some_and(|bm| !bm.get(c)) {
                            continue;
                        }
                        self.insert(vals[c]);
                    }
                    return Ok(());
                }
            }
            Column::Rle(_) => {}
        }
        for r in 0..col.len() {
            if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            if col.is_null(r) {
                continue;
            }
            if let Some(bytes) = ElemRef::Col(col, r).read_bytes()
                && let Ok(k) = <[u8; 16]>::try_from(bytes)
            {
                self.insert(k);
            }
        }
        Ok(())
    }

    fn build_from_batches(
        batches: &[Batch],
        computed_keys: &[ComputedKeyCols],
        right_key_evals: &[KeyEval],
        total_rows: usize,
        num_buckets: usize,
        seed: u64,
        cancel: &CancelToken,
    ) -> Result<Self, QueryError> {
        if total_rows >= u32::MAX as usize {
            return Err(QueryError::TooLarge);
        }
        let init_cap = total_rows.min(4096);
        let mut set = Self {
            keys: Vec::with_capacity(init_cap),
            hashes: Vec::with_capacity(init_cap),
            buckets: vec![0u32; num_buckets],
            next: Vec::with_capacity(init_cap),
            seed,
        };
        for (b_idx, batch) in batches.iter().enumerate() {
            let krefs = resolve_key_refs(right_key_evals, batch, &computed_keys[b_idx])?;
            set.insert_column(krefs[0], cancel)?;
        }
        Ok(set)
    }

    fn probe_batch(
        &self,
        batch: &Batch,
        key_col: &Column,
        join_type: JoinType,
        cancel: &CancelToken,
    ) -> Result<ProbeResult, QueryError> {
        let is_semi = matches!(join_type, JoinType::LeftSemi);
        let keep_null = matches!(join_type, JoinType::LeftAnti);

        if let Column::Const { value, .. } = key_col {
            let keep_all = match value {
                ScalarValue::Null(_) => keep_null,
                ScalarValue::FixedBytes16(k) => {
                    let hit = self.contains(k);
                    if is_semi { hit } else { !hit }
                }
                ScalarValue::Binary(b) => {
                    let hit = <[u8; 16]>::try_from(b.as_slice())
                        .ok()
                        .is_some_and(|k| self.contains(&k));
                    if is_semi { hit } else { !hit }
                }
                _ => !is_semi,
            };
            return Ok(if keep_all {
                ProbeResult::All
            } else {
                ProbeResult::None
            });
        }

        let mut keep_mask = Bitmap::new_zeroed(batch.raw_len());
        let active_len = batch.num_rows();
        let matched = match key_col {
            Column::Flat(fc) => match fc.data() {
                FlatData::FixedBytes16(vals) => match fc.nulls() {
                    None => try_for_each_selected_row(
                        batch.selection(),
                        batch.raw_len(),
                        cancel,
                        |r| {
                            let hit = self.contains(&vals[r]);
                            let keep = if is_semi { hit } else { !hit };
                            if keep {
                                let _ = keep_mask.set(r, true);
                            }
                            Ok(keep)
                        },
                    )?,
                    Some(nulls) => try_for_each_selected_row(
                        batch.selection(),
                        batch.raw_len(),
                        cancel,
                        |r| {
                            let keep = if !nulls.get(r) {
                                keep_null
                            } else {
                                let hit = self.contains(&vals[r]);
                                if is_semi { hit } else { !hit }
                            };
                            if keep {
                                let _ = keep_mask.set(r, true);
                            }
                            Ok(keep)
                        },
                    )?,
                },
                _ => self.probe_batch_fallback(
                    batch,
                    key_col,
                    is_semi,
                    keep_null,
                    cancel,
                    &mut keep_mask,
                )?,
            },
            Column::Dict(d) => match d.values().data() {
                FlatData::FixedBytes16(vals) => {
                    let code_nulls = d.nulls();
                    let val_nulls = d.values().nulls();
                    let codes = d.codes();
                    try_for_each_selected_row(batch.selection(), batch.raw_len(), cancel, |r| {
                        let keep = if code_nulls.is_some_and(|bm| !bm.get(r)) {
                            keep_null
                        } else {
                            let c = codes[r] as usize;
                            if val_nulls.is_some_and(|bm| !bm.get(c)) {
                                keep_null
                            } else {
                                let hit = self.contains(&vals[c]);
                                if is_semi { hit } else { !hit }
                            }
                        };
                        if keep {
                            let _ = keep_mask.set(r, true);
                        }
                        Ok(keep)
                    })?
                }
                _ => self.probe_batch_fallback(
                    batch,
                    key_col,
                    is_semi,
                    keep_null,
                    cancel,
                    &mut keep_mask,
                )?,
            },
            _ => self.probe_batch_fallback(
                batch,
                key_col,
                is_semi,
                keep_null,
                cancel,
                &mut keep_mask,
            )?,
        };

        if matched == 0 {
            Ok(ProbeResult::None)
        } else if matched == active_len {
            Ok(ProbeResult::All)
        } else {
            Ok(ProbeResult::Mask { mask: keep_mask })
        }
    }

    fn probe_batch_fallback(
        &self,
        batch: &Batch,
        key_col: &Column,
        is_semi: bool,
        keep_null: bool,
        cancel: &CancelToken,
        keep_mask: &mut Bitmap,
    ) -> Result<usize, QueryError> {
        try_for_each_selected_row(batch.selection(), batch.raw_len(), cancel, |r| {
            let keep = if key_col.is_null(r) {
                keep_null
            } else if let Some(bytes) = ElemRef::Col(key_col, r).read_bytes() {
                let hit = <[u8; 16]>::try_from(bytes)
                    .ok()
                    .is_some_and(|k| self.contains(&k));
                if is_semi { hit } else { !hit }
            } else {
                !is_semi
            };
            if keep {
                let _ = keep_mask.set(r, true);
            }
            Ok(keep)
        })
    }
}

struct SharedBuildState {
    res: Reservation,
    total_rows: usize,
    max_batch_bytes: usize,
}

struct RightDrainChunk {
    buffered_batches: Vec<Batch>,
    buffered_keys: Vec<ComputedKeyCols>,
    overflow_batch: Option<Batch>,
    remaining_stream: Option<Box<dyn PartitionStream>>,
}

impl RightDrainChunk {
    fn empty() -> Self {
        Self {
            buffered_batches: Vec::new(),
            buffered_keys: Vec::new(),
            overflow_batch: None,
            remaining_stream: None,
        }
    }
}

struct RightDrainResult {
    chunks: Vec<RightDrainChunk>,
    build_res: Reservation,
    total_rows: usize,
    max_batch_bytes: usize,
    hit_mem_limit: bool,
    rhs_saw_null: bool,
}

fn can_spill_on_oom(shared_build: &Mutex<SharedBuildState>, batch: &Batch) -> bool {
    batch.num_rows() > 1
        || shared_build
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total_rows
            > 0
}

struct RightDrainCtx<'a> {
    right_key_evals: &'a [KeyEval],
    join_type: JoinType,
    null_equals_null: bool,
    ctx: &'a ExecContext,
    child_cancel: &'a CancelToken,
    shared_build: &'a Mutex<SharedBuildState>,
    hit_mem_limit: &'a AtomicBool,
    rhs_saw_null: &'a AtomicBool,
    num_tasks: usize,
}

fn drain_one_right_stream(
    mut stream: Box<dyn PartitionStream>,
    dctx: &RightDrainCtx<'_>,
) -> Result<RightDrainChunk, QueryError> {
    let right_key_evals = dctx.right_key_evals;
    let join_type = dctx.join_type;
    let null_equals_null = dctx.null_equals_null;
    let ctx = dctx.ctx;
    let child_cancel = dctx.child_cancel;
    let shared_build = dctx.shared_build;
    let hit_mem_limit = dctx.hit_mem_limit;
    let rhs_saw_null = dctx.rhs_saw_null;
    let num_tasks = dctx.num_tasks;
    let mut pull_res = ctx.pool.register("hash_join_right_pull", false);
    let mut scratch_res = ctx.pool.register("hash_join_right_scratch", false);
    let eval_ctx = ctx.eval.with_cancel(child_cancel.clone());
    let mut buffered_batches = Vec::new();
    let mut buffered_keys = Vec::new();

    loop {
        if child_cancel.is_cancelled() || hit_mem_limit.load(AtomicOrdering::Acquire) {
            pull_res.free();
            scratch_res.free();
            return Ok(RightDrainChunk {
                buffered_batches,
                buffered_keys,
                overflow_batch: None,
                remaining_stream: Some(stream),
            });
        }

        let next = match stream.next_batch(child_cancel, Some(&mut pull_res)) {
            Ok(Some(b)) => b,
            Ok(None) => {
                pull_res.free();
                scratch_res.free();
                return Ok(RightDrainChunk {
                    buffered_batches,
                    buffered_keys,
                    overflow_batch: None,
                    remaining_stream: None,
                });
            }
            Err(QueryError::Cancelled) if child_cancel.is_cancelled() => {
                pull_res.free();
                scratch_res.free();
                return Ok(RightDrainChunk {
                    buffered_batches,
                    buffered_keys,
                    overflow_batch: None,
                    remaining_stream: Some(stream),
                });
            }
            Err(err) => {
                pull_res.free();
                scratch_res.free();
                return Err(err);
            }
        };

        if next.is_empty() {
            drop(next);
            pull_res.free();
            continue;
        }

        if hit_mem_limit.load(AtomicOrdering::Acquire) {
            pull_res.free();
            scratch_res.free();
            return Ok(RightDrainChunk {
                buffered_batches,
                buffered_keys,
                overflow_batch: Some(next),
                remaining_stream: Some(stream),
            });
        }

        let batch = if next.selection().is_all(next.raw_len()) {
            next
        } else {
            match next.compact(Some(&mut pull_res)) {
                Ok(c) => {
                    drop(next);
                    let c_bytes = c.memory_bytes();
                    if pull_res.size() > c_bytes {
                        pull_res.shrink(pull_res.size() - c_bytes);
                    }
                    c
                }
                Err(ColumnError::MemoryLimit { .. }) if can_spill_on_oom(shared_build, &next) => {
                    pull_res.free();
                    scratch_res.free();
                    hit_mem_limit.store(true, AtomicOrdering::Release);
                    return Ok(RightDrainChunk {
                        buffered_batches,
                        buffered_keys,
                        overflow_batch: Some(next),
                        remaining_stream: Some(stream),
                    });
                }
                Err(err) => {
                    pull_res.free();
                    scratch_res.free();
                    return Err(err.into());
                }
            }
        };

        let key_cols_eval =
            match evaluate_owned_keys(right_key_evals, &batch, &eval_ctx, Some(&mut scratch_res)) {
                Ok(k) => k,
                Err(QueryError::TooLarge) if can_spill_on_oom(shared_build, &batch) => {
                    pull_res.free();
                    scratch_res.free();
                    hit_mem_limit.store(true, AtomicOrdering::Release);
                    return Ok(RightDrainChunk {
                        buffered_batches,
                        buffered_keys,
                        overflow_batch: Some(batch),
                        remaining_stream: Some(stream),
                    });
                }
                Err(err) => {
                    pull_res.free();
                    scratch_res.free();
                    return Err(err);
                }
            };

        let (non_null_batch, non_null_keys) = if !null_equals_null {
            let mut null_count = 0usize;
            let mut non_null_idx = Vec::new();
            {
                let krefs = resolve_key_refs(right_key_evals, &batch, &key_cols_eval)?;
                if krefs.iter().any(|c| c.has_nulls()) {
                    for r in 0..batch.num_rows() {
                        if row_has_null_key(&krefs, r) {
                            null_count += 1;
                        } else {
                            non_null_idx.push(r as u32);
                        }
                    }
                }
            }

            if null_count > 0 {
                rhs_saw_null.store(true, AtomicOrdering::Release);
                if join_type == JoinType::LeftAntiNullAware {
                    child_cancel.cancel();
                    drop(key_cols_eval);
                    drop(batch);
                    pull_res.free();
                    scratch_res.free();
                    return Ok(RightDrainChunk::empty());
                }
                if non_null_idx.is_empty() {
                    drop(key_cols_eval);
                    drop(batch);
                    scratch_res.free();
                    pull_res.free();
                    continue;
                }
                drop(key_cols_eval);
                scratch_res.free();
                let sub_b = match take_batch_rows(&batch, &non_null_idx, Some(&mut scratch_res)) {
                    Ok(b) => b,
                    Err(QueryError::TooLarge) if can_spill_on_oom(shared_build, &batch) => {
                        pull_res.free();
                        scratch_res.free();
                        hit_mem_limit.store(true, AtomicOrdering::Release);
                        return Ok(RightDrainChunk {
                            buffered_batches,
                            buffered_keys,
                            overflow_batch: Some(batch),
                            remaining_stream: Some(stream),
                        });
                    }
                    Err(err) => {
                        pull_res.free();
                        scratch_res.free();
                        return Err(err);
                    }
                };
                drop(batch);
                pull_res.free();
                let sub_keys = match evaluate_owned_keys(
                    right_key_evals,
                    &sub_b,
                    &eval_ctx,
                    Some(&mut scratch_res),
                ) {
                    Ok(k) => k,
                    Err(QueryError::TooLarge) if can_spill_on_oom(shared_build, &sub_b) => {
                        scratch_res.free();
                        hit_mem_limit.store(true, AtomicOrdering::Release);
                        return Ok(RightDrainChunk {
                            buffered_batches,
                            buffered_keys,
                            overflow_batch: Some(sub_b),
                            remaining_stream: Some(stream),
                        });
                    }
                    Err(err) => {
                        scratch_res.free();
                        return Err(err);
                    }
                };
                (sub_b, sub_keys)
            } else {
                (batch, key_cols_eval)
            }
        } else {
            (batch, key_cols_eval)
        };

        let batch_bytes = non_null_batch.memory_bytes();
        let key_bytes: usize = non_null_keys
            .iter()
            .filter_map(Option::as_ref)
            .map(|c| c.memory_bytes())
            .sum();
        let needed = batch_bytes.saturating_add(key_bytes);

        scratch_res.free();
        pull_res.free();

        let mut guard = shared_build.lock().unwrap_or_else(PoisonError::into_inner);
        if hit_mem_limit.load(AtomicOrdering::Acquire) {
            drop(guard);
            return Ok(RightDrainChunk {
                buffered_batches,
                buffered_keys,
                overflow_batch: Some(non_null_batch),
                remaining_stream: Some(stream),
            });
        }
        if join_type == JoinType::LeftAntiNullAware && rhs_saw_null.load(AtomicOrdering::Acquire) {
            drop(guard);
            return Ok(RightDrainChunk::empty());
        }
        let next_max = guard.max_batch_bytes.max(batch_bytes);
        let live_frame = live_join_frame_budget(&ctx.pool);
        let headroom = if guard.total_rows > 0 || num_tasks > 1 {
            HashJoinStream::pull_headroom(next_max, live_frame)
        } else {
            0
        };
        let mut reserved_headroom = headroom;
        let grow_res = match guard.res.try_grow(needed.saturating_add(headroom)) {
            Ok(()) => Ok(()),
            Err(ColumnError::MemoryLimit { .. }) if guard.total_rows == 0 && headroom > 0 => {
                reserved_headroom = 0;
                guard.res.try_grow(needed)
            }
            Err(err) => Err(err),
        };
        match grow_res {
            Ok(()) => {
                if reserved_headroom > 0 {
                    guard.res.shrink(reserved_headroom);
                }
                guard.total_rows = guard.total_rows.saturating_add(non_null_batch.num_rows());
                guard.max_batch_bytes = next_max;
                drop(guard);
                buffered_batches.push(non_null_batch);
                buffered_keys.push(non_null_keys);
            }
            Err(ColumnError::MemoryLimit { .. })
                if guard.total_rows > 0 || non_null_batch.num_rows() > 1 =>
            {
                hit_mem_limit.store(true, AtomicOrdering::Release);
                drop(guard);
                return Ok(RightDrainChunk {
                    buffered_batches,
                    buffered_keys,
                    overflow_batch: Some(non_null_batch),
                    remaining_stream: Some(stream),
                });
            }
            Err(err) => {
                drop(guard);
                return Err(err.into());
            }
        }
    }
}

fn drain_right_streams_parallel(
    right: Vec<Box<dyn PartitionStream>>,
    right_key_evals: &[KeyEval],
    join_type: JoinType,
    null_equals_null: bool,
    ctx: &ExecContext,
) -> Result<RightDrainResult, QueryError> {
    let build_res = ctx.pool.register("hash_join_build", true);
    if right.is_empty() {
        if ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        return Ok(RightDrainResult {
            chunks: Vec::new(),
            build_res,
            total_rows: 0,
            max_batch_bytes: 0,
            hit_mem_limit: false,
            rhs_saw_null: false,
        });
    }

    let child_cancel = CancelToken::new();
    let _link = ctx.eval.cancel.register_waker({
        let c = child_cancel.clone();
        move || c.cancel()
    });
    let shared_build = Arc::new(Mutex::new(SharedBuildState {
        res: build_res,
        total_rows: 0,
        max_batch_bytes: 0,
    }));
    let hit_mem_limit = Arc::new(AtomicBool::new(false));
    let rhs_saw_null = Arc::new(AtomicBool::new(false));
    let num_tasks = right.len();
    let run_parallel = num_tasks > 1
        && ctx.pool.spill_share()
            >= (num_tasks + 1).saturating_mul(PARALLEL_RIGHT_DRAIN_PER_TASK_MIN_BYTES);

    let chunks_res = if !run_parallel {
        let dctx = RightDrainCtx {
            right_key_evals,
            join_type,
            null_equals_null,
            ctx,
            child_cancel: &child_cancel,
            shared_build: &shared_build,
            hit_mem_limit: &hit_mem_limit,
            rhs_saw_null: &rhs_saw_null,
            num_tasks: 1,
        };
        let mut chunks = Vec::with_capacity(num_tasks);
        let mut seq_res = Ok(());
        for stream in right {
            match drain_one_right_stream(stream, &dctx) {
                Ok(chunk) => chunks.push(chunk),
                Err(err) => {
                    seq_res = Err(err);
                    break;
                }
            }
        }
        seq_res.map(|()| chunks)
    } else {
        let key_evals_arc: Arc<[KeyEval]> = Arc::from(right_key_evals.to_vec());
        let tasks = right
            .into_iter()
            .map(|stream| {
                let evals_c = Arc::clone(&key_evals_arc);
                let ctx_c = ctx.clone();
                let cancel_c = child_cancel.clone();
                let build_c = Arc::clone(&shared_build);
                let mem_c = Arc::clone(&hit_mem_limit);
                let null_c = Arc::clone(&rhs_saw_null);
                move |_| {
                    let dctx = RightDrainCtx {
                        right_key_evals: &evals_c,
                        join_type,
                        null_equals_null,
                        ctx: &ctx_c,
                        child_cancel: &cancel_c,
                        shared_build: &build_c,
                        hit_mem_limit: &mem_c,
                        rhs_saw_null: &null_c,
                        num_tasks,
                    };
                    drain_one_right_stream(stream, &dctx)
                }
            })
            .collect();
        ctx.workers.run_scoped(&child_cancel, tasks)
    };

    if ctx.eval.cancel.is_cancelled() {
        drop(chunks_res);
        drop(shared_build);
        return Err(QueryError::Cancelled);
    }

    let saw_null = rhs_saw_null.load(AtomicOrdering::Acquire);
    let chunks = match chunks_res {
        Ok(c) => c,
        Err(QueryError::Cancelled) if join_type == JoinType::LeftAntiNullAware && saw_null => {
            Vec::new()
        }
        Err(err) => {
            drop(shared_build);
            return Err(err);
        }
    };

    let state = match Arc::try_unwrap(shared_build) {
        Ok(mutex) => mutex.into_inner().unwrap_or_else(PoisonError::into_inner),
        Err(arc) => {
            // Invariant: `run_scoped` has joined every worker task before returning.
            let mut guard = arc.lock().unwrap_or_else(PoisonError::into_inner);
            SharedBuildState {
                res: std::mem::replace(&mut guard.res, ctx.pool.register("hash_join_empty", true)),
                total_rows: guard.total_rows,
                max_batch_bytes: guard.max_batch_bytes,
            }
        }
    };

    Ok(RightDrainResult {
        chunks,
        build_res: state.res,
        total_rows: state.total_rows,
        max_batch_bytes: state.max_batch_bytes,
        hit_mem_limit: hit_mem_limit.load(AtomicOrdering::Acquire),
        rhs_saw_null: saw_null,
    })
}

struct ReplayRightStream {
    first: Option<Batch>,
    rest: Option<Box<dyn PartitionStream>>,
}

impl PartitionStream for ReplayRightStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        if cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        if let Some(batch) = self.first.take() {
            if let Some(r) = res.as_deref_mut() {
                let before = r.size();
                reconcile_res(Some(r), before, batch.memory_bytes())?;
            }
            return Ok(Some(batch));
        }
        if let Some(stream) = self.rest.as_mut() {
            let next = stream.next_batch(cancel, res)?;
            if next.is_none() {
                self.rest = None;
            }
            return Ok(next);
        }
        Ok(None)
    }
}

struct ParallelSemiAntiStream {
    left_stream: Box<dyn PartitionStream>,
    left_key_evals: Vec<KeyEval>,
    table: Arc<SharedProbeTable>,
    ctx: ExecContext,
    pull_res: Reservation,
    scratch_res: Reservation,
    done: bool,
}

impl ParallelSemiAntiStream {
    fn cleanup(&mut self) {
        self.pull_res.free();
        self.scratch_res.free();
        self.done = true;
    }

    fn eval_ctx(&self, cancel: &CancelToken) -> EvalContext {
        if self.ctx.eval.cancel.is_cancelled() {
            self.ctx.eval.clone()
        } else {
            self.ctx.eval.with_cancel(cancel.clone())
        }
    }

    fn probe_general(
        &mut self,
        left_batch: &Batch,
        gen_tbl: &GeneralProbeTable,
        cancel: &CancelToken,
        eval_ctx: &EvalContext,
    ) -> Result<ProbeResult, QueryError> {
        let left_computed = evaluate_owned_keys(
            &self.left_key_evals,
            left_batch,
            eval_ctx,
            Some(&mut self.scratch_res),
        )?;
        let l_krefs = resolve_key_refs(&self.left_key_evals, left_batch, &left_computed)?;
        let mut rhs_krefs = Vec::with_capacity(gen_tbl.table.batches.len());
        for b_idx in 0..gen_tbl.table.batches.len() {
            rhs_krefs.push(
                gen_tbl
                    .table
                    .key_cols_for_batch(b_idx, &gen_tbl.right_key_evals)?,
            );
        }

        let is_semi = matches!(self.table.join_type, JoinType::LeftSemi);
        let keep_null = matches!(self.table.join_type, JoinType::LeftAnti);
        let null_equals_null = self.table.null_equals_null;
        let bucket_mask = gen_tbl.table.buckets.len() - 1;
        let mut keep_mask = Bitmap::new_zeroed(left_batch.raw_len());
        let active_len = left_batch.num_rows();

        let matched = try_for_each_selected_row(
            left_batch.selection(),
            left_batch.raw_len(),
            cancel,
            |lr| {
                let keep = if !null_equals_null && row_has_null_key(&l_krefs, lr) {
                    keep_null
                } else {
                    let h = hash_key_row(&l_krefs, lr, gen_tbl.seed);
                    let mut cur = gen_tbl.table.buckets[(h as usize) & bucket_mask];
                    let mut hit = false;
                    while cur != 0 {
                        let bid = (cur - 1) as usize;
                        cur = gen_tbl.table.next[bid];
                        if gen_tbl.table.row_hashes[bid] != h {
                            continue;
                        }
                        let (b_idx, r_idx) = gen_tbl.table.row_locs[bid];
                        if keys_equal(
                            &l_krefs,
                            lr,
                            &rhs_krefs[b_idx as usize],
                            r_idx as usize,
                            null_equals_null,
                        )? {
                            hit = true;
                            break;
                        }
                    }
                    if is_semi { hit } else { !hit }
                };
                if keep {
                    let _ = keep_mask.set(lr, true);
                }
                Ok(keep)
            },
        )?;

        drop(rhs_krefs);
        drop(l_krefs);
        drop(left_computed);
        self.scratch_res.free();

        if matched == 0 {
            Ok(ProbeResult::None)
        } else if matched == active_len {
            Ok(ProbeResult::All)
        } else {
            Ok(ProbeResult::Mask { mask: keep_mask })
        }
    }

    fn next_batch_inner(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        loop {
            if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            if self.done {
                return Ok(None);
            }

            let Some(left_batch) = self
                .left_stream
                .next_batch(cancel, Some(&mut self.pull_res))?
            else {
                self.pull_res.free();
                self.done = true;
                return Ok(None);
            };
            if left_batch.is_empty() {
                drop(left_batch);
                self.pull_res.free();
                continue;
            }

            let eval_ctx = self.eval_ctx(cancel);
            let table = Arc::clone(&self.table);
            let probe_res = match &table.inner {
                ProbeTableInner::Fixed16(set) => match &self.left_key_evals[0] {
                    KeyEval::Column { index, .. } => {
                        let key_col =
                            left_batch.column(*index).ok_or(ColumnError::InvalidBatch {
                                reason: "join key column index out of bounds",
                            })?;
                        set.probe_batch(&left_batch, key_col, table.join_type, cancel)?
                    }
                    KeyEval::Computed(expr) => {
                        let key_col =
                            eval_expr(expr, &left_batch, &eval_ctx, Some(&mut self.scratch_res))?;
                        let res =
                            set.probe_batch(&left_batch, &key_col, table.join_type, cancel)?;
                        drop(key_col);
                        self.scratch_res.free();
                        res
                    }
                },
                ProbeTableInner::General(gen_tbl) => {
                    self.probe_general(&left_batch, gen_tbl, cancel, &eval_ctx)?
                }
            };

            match probe_res {
                ProbeResult::None => {
                    drop(left_batch);
                    self.pull_res.free();
                    continue;
                }
                ProbeResult::All => {
                    let bytes = left_batch.memory_bytes();
                    if let Some(cr) = res.as_deref_mut() {
                        transfer_or_grow(&mut self.pull_res, cr, bytes)?;
                    }
                    self.pull_res.free();
                    return Ok(Some(left_batch));
                }
                ProbeResult::Mask { mask } => {
                    let filtered = left_batch.into_filter_mask(&mask)?;
                    drop(mask);
                    reconcile_res(Some(&mut self.pull_res), 0, filtered.memory_bytes())?;
                    let active = filtered.num_rows();
                    let out = if active.saturating_mul(4) < filtered.raw_len() {
                        let compacted = filtered.compact(Some(&mut self.pull_res))?;
                        drop(filtered);
                        reconcile_res(Some(&mut self.pull_res), 0, compacted.memory_bytes())?;
                        compacted
                    } else {
                        filtered
                    };
                    let bytes = out.memory_bytes();
                    if let Some(cr) = res.as_deref_mut() {
                        transfer_or_grow(&mut self.pull_res, cr, bytes)?;
                    }
                    self.pull_res.free();
                    return Ok(Some(out));
                }
            }
        }
    }
}

impl PartitionStream for ParallelSemiAntiStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        match self.next_batch_inner(cancel, res.as_deref_mut()) {
            Ok(Some(batch)) => Ok(Some(batch)),
            Ok(None) => {
                rollback_res(res, before);
                Ok(None)
            }
            Err(err) => {
                rollback_res(res, before);
                self.cleanup();
                Err(err)
            }
        }
    }
}

struct ProbeTableBuildInput {
    batches: Vec<Batch>,
    computed_keys: Vec<ComputedKeyCols>,
    right_key_evals: Vec<KeyEval>,
    null_equals_null: bool,
    total_rows: usize,
    max_batch_bytes: usize,
    use_fixed16: bool,
}

fn try_build_probe_table_inner(
    input: ProbeTableBuildInput,
    build_res: &mut Reservation,
    pool: &cetra_column::ScopedPool,
    cancel: &CancelToken,
) -> Result<ProbeTableInner, QueryError> {
    let table_seed = table_hash_seed(0);
    let headroom =
        HashJoinStream::pull_headroom(input.max_batch_bytes, live_join_frame_budget(pool));
    if input.use_fixed16 {
        let (max_bytes, num_buckets) = Fixed16HashSet::max_index_bytes(input.total_rows);
        build_res.try_grow(max_bytes.saturating_add(headroom))?;
        if headroom > 0 {
            build_res.shrink(headroom);
        }
        let set = Fixed16HashSet::build_from_batches(
            &input.batches,
            &input.computed_keys,
            &input.right_key_evals,
            input.total_rows,
            num_buckets,
            table_seed,
            cancel,
        )?;
        drop(input.computed_keys);
        drop(input.batches);
        reconcile_res(Some(build_res), 0, set.memory_bytes())?;
        Ok(ProbeTableInner::Fixed16(set))
    } else {
        let (_, num_buckets) = BuildTable::index_bytes(input.total_rows, false);
        BuildTable::try_reserve_index(input.total_rows, false, headroom, build_res)?;
        let cfg = BuildTableConfig {
            total_rows: input.total_rows,
            num_buckets,
            key_evals: &input.right_key_evals,
            null_equals_null: input.null_equals_null,
            track_matched: false,
            seed: table_seed,
        };
        let table =
            BuildTable::populate_from_buffers(input.batches, input.computed_keys, &cfg, cancel)?;
        Ok(ProbeTableInner::General(GeneralProbeTable {
            table,
            right_key_evals: input.right_key_evals,
            seed: table_seed,
        }))
    }
}

/// Drains `right` in parallel and builds a reusable immutable [`SharedProbeTable`] for
/// [`JoinType::LeftSemi`], [`JoinType::LeftAnti`], or [`JoinType::LeftAntiNullAware`]
/// without cancelling `ctx.eval.cancel` if the build side exceeds memory.
pub fn try_build_semi_anti_probe_table(
    right: Vec<Box<dyn PartitionStream>>,
    right_schema: &Schema,
    right_keys: &[Expr],
    join_type: JoinType,
    null_equals_null: bool,
    ctx: &ExecContext,
) -> Result<ProbeTableBuildOutcome, QueryError> {
    if !matches!(
        join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) {
        return Err(QueryError::failed(
            "try_build_semi_anti_probe_table requires LeftSemi, LeftAnti, or LeftAntiNullAware",
        ));
    }
    if right_keys.is_empty() {
        return Err(QueryError::failed(
            "hash join requires non-empty right key list",
        ));
    }
    if join_type == JoinType::LeftAntiNullAware {
        if right_keys.len() != 1 {
            return Err(QueryError::failed(
                "LeftAntiNullAware join requires a single equi-join key",
            ));
        }
        if null_equals_null {
            return Err(QueryError::failed(
                "LeftAntiNullAware join cannot have null_equals_null = true",
            ));
        }
    }

    let right_key_evals = compile_key_evals(right_keys, right_schema)?;
    let right_key_types: Vec<DataType> = right_keys.iter().map(Expr::data_type).collect();

    let mut drain = match drain_right_streams_parallel(
        right,
        &right_key_evals,
        join_type,
        null_equals_null,
        ctx,
    ) {
        Ok(d) => d,
        Err(QueryError::TooLarge) if !ctx.eval.cancel.is_cancelled() => {
            return Ok(ProbeTableBuildOutcome::TooLargeForMemory);
        }
        Err(err) => return Err(err),
    };

    if join_type == JoinType::LeftAntiNullAware && drain.rhs_saw_null {
        drain.build_res.free();
        return Ok(ProbeTableBuildOutcome::AlwaysEmpty);
    }
    if drain.hit_mem_limit {
        drain.build_res.free();
        return Ok(ProbeTableBuildOutcome::TooLargeForMemory);
    }
    if drain.total_rows == 0 {
        drain.build_res.free();
        return Ok(ProbeTableBuildOutcome::Empty);
    }

    let mut buffered_batches = Vec::new();
    let mut buffered_keys = Vec::new();
    for chunk in drain.chunks {
        buffered_batches.extend(chunk.buffered_batches);
        buffered_keys.extend(chunk.buffered_keys);
    }

    let use_fixed16 = right_key_evals.len() == 1
        && !null_equals_null
        && matches!(
            right_key_evals[0],
            KeyEval::Column {
                data_type: DataType::FixedBytes16,
                ..
            }
        );

    match try_build_probe_table_inner(
        ProbeTableBuildInput {
            batches: buffered_batches,
            computed_keys: buffered_keys,
            right_key_evals,
            null_equals_null,
            total_rows: drain.total_rows,
            max_batch_bytes: drain.max_batch_bytes,
            use_fixed16,
        },
        &mut drain.build_res,
        &ctx.pool,
        &ctx.eval.cancel,
    ) {
        Ok(inner) => Ok(ProbeTableBuildOutcome::Ready(Arc::new(SharedProbeTable {
            join_type,
            null_equals_null,
            right_key_types,
            inner,
            _build_res: drain.build_res,
        }))),
        Err(QueryError::TooLarge) if !ctx.eval.cancel.is_cancelled() => {
            drain.build_res.free();
            Ok(ProbeTableBuildOutcome::TooLargeForMemory)
        }
        Err(_) if ctx.eval.cancel.is_cancelled() => {
            drain.build_res.free();
            Err(QueryError::Cancelled)
        }
        Err(err) => {
            drain.build_res.free();
            Err(err)
        }
    }
}

/// Probes `left` partition streams in parallel against an immutable [`SharedProbeTable`],
/// preserving `left` partition count, `left_schema`, and row order within each partition.
pub fn probe_semi_anti_streams(
    left: Vec<Box<dyn PartitionStream>>,
    left_schema: &Schema,
    left_keys: &[Expr],
    table: &Arc<SharedProbeTable>,
    ctx: &ExecContext,
) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
    if left_keys.len() != table.right_key_types.len() {
        return Err(QueryError::failed(
            "hash join requires equal non-empty left and right key lists",
        ));
    }
    for (lk, rk_dt) in left_keys.iter().zip(&table.right_key_types) {
        if !keys_type_compatible(&lk.data_type(), rk_dt) {
            return Err(QueryError::failed(
                "incompatible join key types between left and right",
            ));
        }
    }
    let left_key_evals = compile_key_evals(left_keys, left_schema)?;
    Ok(left
        .into_iter()
        .map(|left_stream| {
            Box::new(ParallelSemiAntiStream {
                left_stream,
                left_key_evals: left_key_evals.clone(),
                table: Arc::clone(table),
                ctx: ctx.clone(),
                pull_res: ctx.pool.register("hash_join_probe_pull", false),
                scratch_res: ctx.pool.register("hash_join_probe_scratch", false),
                done: false,
            }) as Box<dyn PartitionStream>
        })
        .collect())
}

struct SharedInnerLeftTable {
    table: BuildTable, // `matched` is always `None` (immutable during probe)
    right_key_evals: Vec<KeyEval>,
    seed: u64,
    join_type: JoinType, // Inner or Left
    null_equals_null: bool,
    residual_filter: Option<Expr>,
    output_schema: Arc<Schema>,
    combined_schema: Arc<Schema>,
    _build_res: Reservation,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedInnerLeftTable>();
};

/// Wraps a left partition stream when `JoinType::Left` has an empty RHS,
/// appending constant-NULL right columns without copying left column buffers.
struct LeftEmptyRightStream {
    left_stream: Box<dyn PartitionStream>,
    output_schema: Arc<Schema>,
    right_types: Vec<DataType>,
    done: bool,
}

impl PartitionStream for LeftEmptyRightStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        loop {
            if cancel.is_cancelled() {
                rollback_res(res, before);
                self.done = true;
                return Err(QueryError::Cancelled);
            }
            if self.done {
                rollback_res(res, before);
                return Ok(None);
            }
            let batch = match self.left_stream.next_batch(cancel, res.as_deref_mut()) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    rollback_res(res, before);
                    self.done = true;
                    return Ok(None);
                }
                Err(err) => {
                    rollback_res(res, before);
                    self.done = true;
                    return Err(err);
                }
            };
            if batch.is_empty() {
                drop(batch);
                rollback_res(res.as_deref_mut(), before);
                continue;
            }
            let raw_len = batch.raw_len();
            let selection = batch.selection().clone();
            let mut cols: Vec<Arc<Column>> =
                Vec::with_capacity(batch.columns().len() + self.right_types.len());
            cols.extend(batch.columns().iter().cloned());
            for dt in &self.right_types {
                match Column::try_new_const(ScalarValue::Null(dt.clone()), raw_len) {
                    Ok(col) => cols.push(Arc::new(col)),
                    Err(err) => {
                        rollback_res(res, before);
                        self.done = true;
                        return Err(err.into());
                    }
                }
            }
            let out = match Batch::try_new_shared(
                Arc::clone(&self.output_schema),
                cols,
                raw_len,
                selection,
            ) {
                Ok(b) => b,
                Err(err) => {
                    rollback_res(res, before);
                    self.done = true;
                    return Err(err.into());
                }
            };
            let out_bytes = out.memory_bytes();
            if let Err(err) = reconcile_res(res.as_deref_mut(), before, out_bytes) {
                self.done = true;
                return Err(err);
            }
            return Ok(Some(out));
        }
    }
}

struct ParallelInnerLeftStream {
    left_stream: Box<dyn PartitionStream>,
    left_key_evals: Vec<KeyEval>,
    shared: Arc<SharedInnerLeftTable>,
    ctx: ExecContext,
    batch_size: usize,
    pull_res: Reservation,
    scratch_res: Reservation,
    pending_res: Reservation,
    pending_out: VecDeque<Batch>,
    cur: Option<ProbeBatchState>,
    done: bool,
}

impl ParallelInnerLeftStream {
    fn check_cancel(&self, cancel: &CancelToken) -> Result<(), QueryError> {
        if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        Ok(())
    }

    fn eval_ctx(&self, cancel: &CancelToken) -> EvalContext {
        if self.ctx.eval.cancel.is_cancelled() {
            self.ctx.eval.clone()
        } else {
            self.ctx.eval.with_cancel(cancel.clone())
        }
    }

    fn cleanup(&mut self) {
        self.pull_res.free();
        self.scratch_res.free();
        self.pending_res.free();
        self.pending_out.clear();
        self.cur = None;
        self.done = true;
    }

    fn next_batch_inner(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let eval_ctx = self.eval_ctx(cancel);
        let shared = Arc::clone(&self.shared);
        let emit_unmatched_left = shared.join_type == JoinType::Left;
        let table = &shared.table;
        let bucket_mask = table.buckets.len() - 1;

        loop {
            self.check_cancel(cancel)?;
            if let Some(batch) = pop_pending(
                &mut self.pending_out,
                &mut self.pending_res,
                res.as_deref_mut(),
            )? {
                return Ok(Some(batch));
            }
            if self.done {
                return Ok(None);
            }

            if self.cur.is_none() {
                loop {
                    self.check_cancel(cancel)?;
                    let Some(raw_batch) = self
                        .left_stream
                        .next_batch(cancel, Some(&mut self.pull_res))?
                    else {
                        self.pull_res.free();
                        self.done = true;
                        return Ok(None);
                    };
                    if raw_batch.is_empty() {
                        drop(raw_batch);
                        self.pull_res.free();
                        continue;
                    }
                    let batch = compact_for_join(raw_batch, &mut self.pull_res)?;
                    let key_cols = evaluate_owned_keys(
                        &self.left_key_evals,
                        &batch,
                        &eval_ctx,
                        Some(&mut self.pull_res),
                    )?;
                    let n = batch.num_rows();
                    self.cur = Some(ProbeBatchState {
                        batch,
                        key_cols,
                        next_row: 0,
                        active_bucket_next: None,
                        active_hash: 0,
                        unmatched_scan_pos: 0,
                        row_matched: vec![false; n],
                        row_emitted: vec![false; n],
                        row_chain_done: vec![false; n],
                    });
                    break;
                }
            }

            let Some(mut cur) = self.cur.take() else {
                continue;
            };
            let l_len = cur.batch.num_rows();
            let l_krefs = resolve_key_refs(&self.left_key_evals, &cur.batch, &cur.key_cols)?;
            let mut rhs_krefs = Vec::with_capacity(table.batches.len());
            for b_idx in 0..table.batches.len() {
                rhs_krefs.push(table.key_cols_for_batch(b_idx, &shared.right_key_evals)?);
            }

            if let Some(pred) = &shared.residual_filter {
                let mut cand_pairs: Vec<(u32, Option<u32>)> = Vec::with_capacity(self.batch_size);
                while cur.next_row < l_len && cand_pairs.len() < self.batch_size {
                    let lr = cur.next_row;
                    if (lr & CANCEL_CHECK_MASK) == 0 {
                        self.check_cancel(cancel)?;
                    }
                    if cur.active_bucket_next.is_none() {
                        if !shared.null_equals_null && row_has_null_key(&l_krefs, lr) {
                            cur.row_chain_done[lr] = true;
                            cur.next_row += 1;
                            continue;
                        }
                        let h = hash_key_row(&l_krefs, lr, shared.seed);
                        let head = table.buckets[(h as usize) & bucket_mask];
                        if head == 0 {
                            cur.row_chain_done[lr] = true;
                            cur.next_row += 1;
                            continue;
                        }
                        cur.active_hash = h;
                        cur.active_bucket_next = Some(head);
                    }

                    let h = cur.active_hash;
                    while let Some(entry_plus_one) = cur.active_bucket_next {
                        if cand_pairs.len() >= self.batch_size {
                            break;
                        }
                        let bid = (entry_plus_one - 1) as usize;
                        let nxt = table.next[bid];
                        cur.active_bucket_next = if nxt == 0 { None } else { Some(nxt) };

                        if table.row_hashes[bid] != h {
                            continue;
                        }
                        let (b_idx, r_idx) = table.row_locs[bid];
                        if !keys_equal(
                            &l_krefs,
                            lr,
                            &rhs_krefs[b_idx as usize],
                            r_idx as usize,
                            shared.null_equals_null,
                        )? {
                            continue;
                        }
                        cand_pairs.push((lr as u32, Some(bid as u32)));
                    }

                    if cur.active_bucket_next.is_none() {
                        cur.row_chain_done[lr] = true;
                        cur.next_row += 1;
                    }
                }

                if !cand_pairs.is_empty() {
                    let cand_batch = build_paired_batch(
                        &cur.batch,
                        Some(table),
                        &cand_pairs,
                        &shared.combined_schema,
                        true,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    )?;
                    let mask =
                        eval_filter(pred, &cand_batch, &eval_ctx, Some(&mut self.scratch_res))?;
                    let mut keep_mask = Bitmap::new_zeroed(cand_pairs.len());
                    for (idx, &(lr, _)) in cand_pairs.iter().enumerate() {
                        if !mask.get(idx) {
                            continue;
                        }
                        cur.row_matched[lr as usize] = true;
                        let _ = keep_mask.set(idx, true);
                    }
                    drop(mask);
                    if !keep_mask.all_zeros() {
                        let kept = cand_batch.into_filter_mask(&keep_mask)?;
                        let compacted = kept.compact(Some(&mut self.scratch_res))?;
                        drop(kept);
                        queue_sliced_batch(
                            compacted,
                            self.batch_size,
                            &mut self.scratch_res,
                            &mut self.pending_res,
                            &mut self.pending_out,
                        )?;
                    } else {
                        drop(cand_batch);
                    }
                    self.scratch_res.free();
                }

                let mut unmatched_left = Vec::new();
                while cur.unmatched_scan_pos < cur.next_row {
                    let lr = cur.unmatched_scan_pos;
                    cur.unmatched_scan_pos += 1;
                    if cur.row_chain_done[lr] && !cur.row_matched[lr] && !cur.row_emitted[lr] {
                        cur.row_emitted[lr] = true;
                        if emit_unmatched_left {
                            unmatched_left.push(lr as u32);
                        }
                    }
                }
                if !unmatched_left.is_empty() {
                    let unmatched_batch = build_unmatched_left_batch(
                        &cur.batch,
                        &unmatched_left,
                        shared.join_type,
                        &shared.output_schema,
                        Some(&mut self.scratch_res),
                    )?;
                    queue_sliced_batch(
                        unmatched_batch,
                        self.batch_size,
                        &mut self.scratch_res,
                        &mut self.pending_res,
                        &mut self.pending_out,
                    )?;
                    self.scratch_res.free();
                }
            } else {
                let mut pairs: Vec<(u32, Option<u32>)> = Vec::with_capacity(self.batch_size);
                while cur.next_row < l_len && pairs.len() < self.batch_size {
                    let lr = cur.next_row;
                    if (lr & CANCEL_CHECK_MASK) == 0 {
                        self.check_cancel(cancel)?;
                    }
                    if cur.active_bucket_next.is_none() {
                        if !shared.null_equals_null && row_has_null_key(&l_krefs, lr) {
                            if emit_unmatched_left {
                                pairs.push((lr as u32, None));
                            }
                            cur.next_row += 1;
                            continue;
                        }
                        let h = hash_key_row(&l_krefs, lr, shared.seed);
                        let head = table.buckets[(h as usize) & bucket_mask];
                        if head == 0 {
                            if emit_unmatched_left {
                                pairs.push((lr as u32, None));
                            }
                            cur.next_row += 1;
                            continue;
                        }
                        cur.active_hash = h;
                        cur.active_bucket_next = Some(head);
                    }

                    let h = cur.active_hash;
                    while let Some(entry_plus_one) = cur.active_bucket_next {
                        if pairs.len() >= self.batch_size {
                            break;
                        }
                        let bid = (entry_plus_one - 1) as usize;
                        let nxt = table.next[bid];
                        cur.active_bucket_next = if nxt == 0 { None } else { Some(nxt) };

                        if table.row_hashes[bid] != h {
                            continue;
                        }
                        let (b_idx, r_idx) = table.row_locs[bid];
                        if !keys_equal(
                            &l_krefs,
                            lr,
                            &rhs_krefs[b_idx as usize],
                            r_idx as usize,
                            shared.null_equals_null,
                        )? {
                            continue;
                        }

                        cur.row_matched[lr] = true;
                        pairs.push((lr as u32, Some(bid as u32)));
                    }

                    if cur.active_bucket_next.is_none() {
                        if !cur.row_matched[lr] && emit_unmatched_left {
                            pairs.push((lr as u32, None));
                        }
                        cur.next_row += 1;
                    }
                }

                if !pairs.is_empty() {
                    let out = build_paired_batch(
                        &cur.batch,
                        Some(table),
                        &pairs,
                        &shared.output_schema,
                        true,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    )?;
                    queue_sliced_batch(
                        out,
                        self.batch_size,
                        &mut self.scratch_res,
                        &mut self.pending_res,
                        &mut self.pending_out,
                    )?;
                    self.scratch_res.free();
                }
            }

            let batch_done = cur.next_row >= l_len;
            drop(l_krefs);
            if batch_done {
                drop(cur);
                self.pull_res.free();
            } else {
                self.cur = Some(cur);
            }
        }
    }
}

impl PartitionStream for ParallelInnerLeftStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        match self.next_batch_inner(cancel, res.as_deref_mut()) {
            Ok(Some(batch)) => {
                if let Err(err) = reconcile_res(res.as_deref_mut(), before, batch.memory_bytes()) {
                    rollback_res(res, before);
                    self.cleanup();
                    return Err(err);
                }
                Ok(Some(batch))
            }
            Ok(None) => {
                rollback_res(res, before);
                Ok(None)
            }
            Err(err) => {
                rollback_res(res, before);
                self.cleanup();
                Err(err)
            }
        }
    }
}

/// Executes a join between `left` (probe) and `right` (build) partition streams, returning
/// parallel [`PartitionStream`]s for eligible in-memory [`JoinType::Inner`], [`JoinType::Left`],
/// [`JoinType::LeftSemi`], [`JoinType::LeftAnti`], and [`JoinType::LeftAntiNullAware`] joins
/// (when `left.len() > 1`), and falling back to [`execute_hash_join`] otherwise or on memory spill.
pub fn execute_hash_join_parallel(
    left: Vec<Box<dyn PartitionStream>>,
    left_schema: Arc<Schema>,
    right: Vec<Box<dyn PartitionStream>>,
    right_schema: Arc<Schema>,
    spec: HashJoinSpec,
    ctx: &ExecContext,
) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
    let is_parallel_semi_anti = matches!(
        spec.join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) && spec.residual_filter.is_none();
    let is_parallel_inner_left = matches!(spec.join_type, JoinType::Inner | JoinType::Left);
    if !(left.len() > 1 && (is_parallel_semi_anti || is_parallel_inner_left)) {
        return Ok(vec![execute_hash_join(
            left,
            left_schema,
            right,
            right_schema,
            spec,
            ctx,
        )?]);
    }

    validate_spec(&spec, &left_schema, &right_schema)?;
    let left_key_evals = compile_key_evals(&spec.left_keys, &left_schema)?;
    let right_key_evals = compile_key_evals(&spec.right_keys, &right_schema)?;

    let mut drain = drain_right_streams_parallel(
        right,
        &right_key_evals,
        spec.join_type,
        spec.null_equals_null,
        ctx,
    )?;

    if spec.join_type == JoinType::LeftAntiNullAware && drain.rhs_saw_null {
        drain.build_res.free();
        return Ok(Vec::new());
    }

    let mut buffered_batches = Vec::new();
    let mut buffered_keys = Vec::new();
    let mut replay_right_streams: VecDeque<Box<dyn PartitionStream>> = VecDeque::new();
    for chunk in drain.chunks {
        buffered_batches.extend(chunk.buffered_batches);
        buffered_keys.extend(chunk.buffered_keys);
        if chunk.overflow_batch.is_some() || chunk.remaining_stream.is_some() {
            replay_right_streams.push_back(Box::new(ReplayRightStream {
                first: chunk.overflow_batch,
                rest: chunk.remaining_stream,
            }));
        }
    }

    if !drain.hit_mem_limit {
        if !replay_right_streams.is_empty() {
            drain.build_res.free();
            return Err(QueryError::internal(
                "unexpected remaining RHS streams without spill",
            ));
        }
        if drain.total_rows == 0 {
            drain.build_res.free();
            return match spec.join_type {
                JoinType::LeftSemi | JoinType::Inner => Ok(Vec::new()),
                JoinType::LeftAnti | JoinType::LeftAntiNullAware => Ok(left),
                JoinType::Left => {
                    let output_schema =
                        join_output_schema(JoinType::Left, &left_schema, &right_schema);
                    let right_types: Vec<DataType> = right_schema
                        .fields()
                        .iter()
                        .map(|f| f.data_type.clone())
                        .collect();
                    Ok(left
                        .into_iter()
                        .map(|left_stream| {
                            Box::new(LeftEmptyRightStream {
                                left_stream,
                                output_schema: Arc::clone(&output_schema),
                                right_types: right_types.clone(),
                                done: false,
                            }) as Box<dyn PartitionStream>
                        })
                        .collect())
                }
                _ => Ok(Vec::new()),
            };
        }

        if is_parallel_inner_left {
            let workers = ctx.workers.num_workers().min(left.len()).max(1);
            let base = HashJoinStream::pull_headroom(
                drain.max_batch_bytes,
                live_join_frame_budget(&ctx.pool),
            );
            let live_share = ctx.pool.spill_share();
            let probe_headroom = if live_share >= base.saturating_mul(2) {
                base.saturating_mul(workers).min(live_share / 2)
            } else {
                base
            };
            let table_seed = table_hash_seed(0);
            let (_, num_buckets) = BuildTable::index_bytes(drain.total_rows, false);
            match BuildTable::try_reserve_index(
                drain.total_rows,
                false,
                probe_headroom,
                &mut drain.build_res,
            ) {
                Ok(_) => {
                    let cfg = BuildTableConfig {
                        total_rows: drain.total_rows,
                        num_buckets,
                        key_evals: &right_key_evals,
                        null_equals_null: spec.null_equals_null,
                        track_matched: false,
                        seed: table_seed,
                    };
                    let table = BuildTable::populate_from_buffers(
                        buffered_batches,
                        buffered_keys,
                        &cfg,
                        &ctx.eval.cancel,
                    )?;
                    let output_schema =
                        join_output_schema(spec.join_type, &left_schema, &right_schema);
                    let combined_schema = Arc::clone(&output_schema);
                    let shared = Arc::new(SharedInnerLeftTable {
                        table,
                        right_key_evals,
                        seed: table_seed,
                        join_type: spec.join_type,
                        null_equals_null: spec.null_equals_null,
                        residual_filter: spec.residual_filter,
                        output_schema,
                        combined_schema,
                        _build_res: drain.build_res,
                    });
                    let batch_size = ctx.batch_size.max(1);
                    return Ok(left
                        .into_iter()
                        .map(|left_stream| {
                            Box::new(ParallelInnerLeftStream {
                                left_stream,
                                left_key_evals: left_key_evals.clone(),
                                shared: Arc::clone(&shared),
                                ctx: ctx.clone(),
                                batch_size,
                                pull_res: ctx.pool.register("hash_join_probe_pull", false),
                                scratch_res: ctx.pool.register("hash_join_probe_scratch", false),
                                pending_res: ctx.pool.register("hash_join_probe_pending", false),
                                pending_out: VecDeque::new(),
                                cur: None,
                                done: false,
                            }) as Box<dyn PartitionStream>
                        })
                        .collect());
                }
                Err(ColumnError::MemoryLimit { .. }) if !ctx.eval.cancel.is_cancelled() => {}
                Err(_) if ctx.eval.cancel.is_cancelled() => {
                    drain.build_res.free();
                    return Err(QueryError::Cancelled);
                }
                Err(err) => {
                    drain.build_res.free();
                    return Err(err.into());
                }
            }
        } else {
            let right_key_types: Vec<DataType> =
                spec.right_keys.iter().map(Expr::data_type).collect();
            let use_fixed16 = spec.left_keys.len() == 1
                && !spec.null_equals_null
                && matches!(
                    left_key_evals[0],
                    KeyEval::Column {
                        data_type: DataType::FixedBytes16,
                        ..
                    }
                )
                && matches!(
                    right_key_evals[0],
                    KeyEval::Column {
                        data_type: DataType::FixedBytes16,
                        ..
                    }
                );

            if use_fixed16 {
                let (max_bytes, num_buckets) = Fixed16HashSet::max_index_bytes(drain.total_rows);
                let headroom = HashJoinStream::pull_headroom(
                    drain.max_batch_bytes,
                    live_join_frame_budget(&ctx.pool),
                );
                match drain.build_res.try_grow(max_bytes.saturating_add(headroom)) {
                    Ok(()) => {
                        if headroom > 0 {
                            drain.build_res.shrink(headroom);
                        }
                        let set = Fixed16HashSet::build_from_batches(
                            &buffered_batches,
                            &buffered_keys,
                            &right_key_evals,
                            drain.total_rows,
                            num_buckets,
                            table_hash_seed(0),
                            &ctx.eval.cancel,
                        )?;
                        drop(buffered_keys);
                        drop(buffered_batches);
                        reconcile_res(Some(&mut drain.build_res), 0, set.memory_bytes())?;
                        let table = Arc::new(SharedProbeTable {
                            join_type: spec.join_type,
                            null_equals_null: spec.null_equals_null,
                            right_key_types,
                            inner: ProbeTableInner::Fixed16(set),
                            _build_res: drain.build_res,
                        });
                        return Ok(left
                            .into_iter()
                            .map(|left_stream| {
                                Box::new(ParallelSemiAntiStream {
                                    left_stream,
                                    left_key_evals: left_key_evals.clone(),
                                    table: Arc::clone(&table),
                                    ctx: ctx.clone(),
                                    pull_res: ctx.pool.register("hash_join_probe_pull", false),
                                    scratch_res: ctx
                                        .pool
                                        .register("hash_join_probe_scratch", false),
                                    done: false,
                                }) as Box<dyn PartitionStream>
                            })
                            .collect());
                    }
                    Err(ColumnError::MemoryLimit { .. }) if !ctx.eval.cancel.is_cancelled() => {}
                    Err(_) if ctx.eval.cancel.is_cancelled() => {
                        drain.build_res.free();
                        return Err(QueryError::Cancelled);
                    }
                    Err(err) => {
                        drain.build_res.free();
                        return Err(err.into());
                    }
                }
            } else {
                let table_seed = table_hash_seed(0);
                let headroom = HashJoinStream::pull_headroom(
                    drain.max_batch_bytes,
                    live_join_frame_budget(&ctx.pool),
                );
                let (_, num_buckets) = BuildTable::index_bytes(drain.total_rows, false);
                match BuildTable::try_reserve_index(
                    drain.total_rows,
                    false,
                    headroom,
                    &mut drain.build_res,
                ) {
                    Ok(_) => {
                        let cfg = BuildTableConfig {
                            total_rows: drain.total_rows,
                            num_buckets,
                            key_evals: &right_key_evals,
                            null_equals_null: spec.null_equals_null,
                            track_matched: false,
                            seed: table_seed,
                        };
                        let table = BuildTable::populate_from_buffers(
                            buffered_batches,
                            buffered_keys,
                            &cfg,
                            &ctx.eval.cancel,
                        )?;
                        let shared = Arc::new(SharedProbeTable {
                            join_type: spec.join_type,
                            null_equals_null: spec.null_equals_null,
                            right_key_types,
                            inner: ProbeTableInner::General(GeneralProbeTable {
                                table,
                                right_key_evals,
                                seed: table_seed,
                            }),
                            _build_res: drain.build_res,
                        });
                        return Ok(left
                            .into_iter()
                            .map(|left_stream| {
                                Box::new(ParallelSemiAntiStream {
                                    left_stream,
                                    left_key_evals: left_key_evals.clone(),
                                    table: Arc::clone(&shared),
                                    ctx: ctx.clone(),
                                    pull_res: ctx.pool.register("hash_join_probe_pull", false),
                                    scratch_res: ctx
                                        .pool
                                        .register("hash_join_probe_scratch", false),
                                    done: false,
                                }) as Box<dyn PartitionStream>
                            })
                            .collect());
                    }
                    Err(ColumnError::MemoryLimit { .. }) if !ctx.eval.cancel.is_cancelled() => {}
                    Err(_) if ctx.eval.cancel.is_cancelled() => {
                        drain.build_res.free();
                        return Err(QueryError::Cancelled);
                    }
                    Err(err) => {
                        drain.build_res.free();
                        return Err(err.into());
                    }
                }
            }
        }
    }

    // Spill fallback: seed a single spillable `HashJoinStream` with already-buffered batches,
    // any overflow batch, and any remaining right streams without re-reading `right`.
    let output_schema = join_output_schema(spec.join_type, &left_schema, &right_schema);
    let combined_schema = if matches!(
        spec.join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) {
        join_output_schema(JoinType::Inner, &left_schema, &right_schema)
    } else {
        Arc::clone(&output_schema)
    };
    let batch_size = ctx.batch_size.max(1);
    let pull_res = ctx.pool.register("hash_join_pull", false);
    let scratch_res = ctx.pool.register("hash_join_scratch", false);
    let pending_res = ctx.pool.register("hash_join_pending", false);
    let spill_immediately = drain.total_rows > 0;

    Ok(vec![Box::new(HashJoinStream {
        spec,
        left_schema,
        right_schema,
        output_schema,
        combined_schema,
        left_key_evals,
        right_key_evals,
        ctx: ctx.clone(),
        batch_size,
        pull_res,
        scratch_res,
        pending_res,
        pending_out: VecDeque::new(),
        phase: Phase::BuildRight(Box::new(BuildRightState {
            right_streams: replay_right_streams,
            left_streams: Some(left.into()),
            buffered_batches,
            buffered_computed_keys: buffered_keys,
            buffered_rows: drain.total_rows,
            max_batch_bytes: drain.max_batch_bytes,
            spilled: false,
            spill_immediately,
            build_writers: new_writer_array(),
            build_res: drain.build_res,
        })),
    })])
}

fn validate_spec(
    spec: &HashJoinSpec,
    left_schema: &Schema,
    right_schema: &Schema,
) -> Result<(), QueryError> {
    if spec.join_type == JoinType::Cross {
        if !spec.left_keys.is_empty() || !spec.right_keys.is_empty() {
            return Err(QueryError::failed("cross join cannot have equi-join keys"));
        }
    } else if spec.left_keys.is_empty() || spec.left_keys.len() != spec.right_keys.len() {
        return Err(QueryError::failed(
            "hash join requires equal non-empty left and right key lists",
        ));
    }
    if spec.join_type == JoinType::LeftAntiNullAware {
        if spec.left_keys.len() != 1 {
            return Err(QueryError::failed(
                "LeftAntiNullAware join requires a single equi-join key",
            ));
        }
        if spec.null_equals_null {
            return Err(QueryError::failed(
                "LeftAntiNullAware join cannot have null_equals_null = true",
            ));
        }
        if spec.residual_filter.is_some() {
            return Err(QueryError::failed(
                "LeftAntiNullAware join does not support residual filter",
            ));
        }
    }

    for (lk, rk) in spec.left_keys.iter().zip(&spec.right_keys) {
        if !keys_type_compatible(&lk.data_type(), &rk.data_type()) {
            return Err(QueryError::failed(
                "incompatible join key types between left and right",
            ));
        }
    }

    if let Some(pred) = &spec.residual_filter {
        if !matches!(pred.data_type(), DataType::Bool | DataType::Null) {
            return Err(QueryError::failed(
                "join residual filter must evaluate to boolean",
            ));
        }
        let mut refs = BTreeSet::new();
        pred.referenced_columns(&mut refs);
        let total_cols = left_schema.len() + right_schema.len();
        if let Some(&oob) = refs.iter().find(|&&idx| idx >= total_cols) {
            return Err(QueryError::internal(format!(
                "join residual filter column index {oob} out of bounds"
            )));
        }
    }
    Ok(())
}

fn keys_type_compatible(a: &DataType, b: &DataType) -> bool {
    match (a, b) {
        (DataType::Null, _) | (_, DataType::Null) => true,
        (DataType::Decimal128 { .. }, DataType::Decimal128 { .. }) => true,
        (DataType::TimestampNs { .. }, DataType::TimestampNs { .. }) => true,
        (
            DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16,
            DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16,
        ) => true,
        (DataType::List(ia), DataType::List(ib)) => keys_type_compatible(ia, ib),
        _ => a == b,
    }
}

#[derive(Clone)]
enum KeyEval {
    Column { index: usize, data_type: DataType },
    Computed(Expr),
}

fn compile_key_evals(exprs: &[Expr], schema: &Schema) -> Result<Vec<KeyEval>, QueryError> {
    let mut out = Vec::with_capacity(exprs.len());
    for expr in exprs {
        if let Expr::Column {
            index, data_type, ..
        } = expr
        {
            let field = schema.fields().get(*index).ok_or_else(|| {
                QueryError::internal(format!("join key column index {index} out of bounds"))
            })?;
            if &field.data_type != data_type {
                return Err(QueryError::failed("join key column type mismatch"));
            }
            out.push(KeyEval::Column {
                index: *index,
                data_type: data_type.clone(),
            });
        } else {
            let mut refs = BTreeSet::new();
            expr.referenced_columns(&mut refs);
            if let Some(&oob) = refs.iter().find(|&&idx| idx >= schema.len()) {
                return Err(QueryError::internal(format!(
                    "join key column index {oob} out of bounds"
                )));
            }
            out.push(KeyEval::Computed(expr.clone()));
        }
    }
    Ok(out)
}

fn evaluate_owned_keys(
    evals: &[KeyEval],
    batch: &Batch,
    eval_ctx: &EvalContext,
    mut res: Option<&mut Reservation>,
) -> Result<Vec<Option<Arc<Column>>>, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let mut out = Vec::with_capacity(evals.len());
    for ev in evals {
        match ev {
            KeyEval::Column { index, data_type } => {
                let col = match batch.column(*index) {
                    Some(c) => c,
                    None => {
                        rollback_res(res, before);
                        return Err(ColumnError::InvalidBatch {
                            reason: "join key column index out of bounds",
                        }
                        .into());
                    }
                };
                if &col.data_type() != data_type {
                    rollback_res(res, before);
                    return Err(ColumnError::InvalidBatch {
                        reason: "join key column type mismatch",
                    }
                    .into());
                }
                out.push(None);
            }
            KeyEval::Computed(expr) => match eval_expr(expr, batch, eval_ctx, res.as_deref_mut()) {
                Ok(col) => out.push(Some(col)),
                Err(err) => {
                    rollback_res(res, before);
                    return Err(err);
                }
            },
        }
    }
    Ok(out)
}

fn resolve_key_refs<'a>(
    evals: &[KeyEval],
    batch: &'a Batch,
    computed: &'a [Option<Arc<Column>>],
) -> Result<Vec<&'a Column>, QueryError> {
    let mut refs = Vec::with_capacity(evals.len());
    for (k, ev) in evals.iter().enumerate() {
        match ev {
            KeyEval::Column { index, .. } => {
                let col = batch.column(*index).ok_or(ColumnError::InvalidBatch {
                    reason: "join key column index out of bounds",
                })?;
                refs.push(col);
            }
            KeyEval::Computed(_) => {
                let col = computed
                    .get(k)
                    .and_then(Option::as_deref)
                    .ok_or_else(|| QueryError::internal("missing computed join key column"))?;
                refs.push(col);
            }
        }
    }
    Ok(refs)
}

// ---------------------------------------------------------------------------
// Key hashing and equality
// ---------------------------------------------------------------------------

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
fn hash_seed(salt: usize) -> u64 {
    splitmix64(
        (salt as u64)
            .wrapping_add(1)
            .wrapping_mul(0x517C_C1B7_2722_0A95),
    )
}

#[inline]
fn partition_hash_seed(depth: usize) -> u64 {
    hash_seed(depth * 2)
}

#[inline]
fn table_hash_seed(depth: usize) -> u64 {
    hash_seed(depth * 2 + 1)
}

#[inline]
fn mix_u64(state: u64, v: u64) -> u64 {
    splitmix64(state ^ v)
}

fn mix_bytes(mut state: u64, bytes: &[u8]) -> u64 {
    state = mix_u64(state, bytes.len() as u64);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        state = mix_u64(state, u64::from_le_bytes(*chunk));
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        state = mix_u64(state, u64::from_le_bytes(tail));
    }
    state
}

#[inline]
fn canonical_decimal(mut value: i128, mut scale: i8) -> (i128, i8) {
    if value == 0 {
        return (0, 0);
    }
    while value % 10 == 0 && scale > i8::MIN {
        value /= 10;
        scale -= 1;
    }
    (value, scale)
}

fn hash_elem_ref(mut state: u64, elem: ElemRef<'_>) -> u64 {
    if elem.is_null() {
        return mix_u64(state, 0xA5A5_5A5A_0000_0000);
    }
    state = mix_u64(state, 1);
    match elem.data_type() {
        DataType::Null => mix_u64(state, 0),
        DataType::Bool => mix_u64(state, u64::from(elem.read_bool().unwrap_or(false))),
        DataType::I64 => mix_u64(state, elem.read_i64().unwrap_or(0) as u64),
        DataType::F64 => {
            let bits = f64_canonical_bits(elem.read_f64().unwrap_or(0.0));
            mix_u64(state, bits)
        }
        DataType::Decimal128 { .. } => {
            let (v, s) = elem.read_decimal().unwrap_or((0, 0));
            let (cv, cs) = canonical_decimal(v, s);
            state = mix_u64(state, cv as u64);
            state = mix_u64(state, (cv >> 64) as u64);
            mix_u64(state, cs as i64 as u64)
        }
        DataType::TimestampNs { .. } => mix_u64(state, elem.read_timestamp().unwrap_or(0) as u64),
        DataType::Date => mix_u64(state, elem.read_date().unwrap_or(0) as i64 as u64),
        DataType::Interval => {
            let key = elem.read_interval().unwrap_or_default().canonical_key();
            state = mix_u64(state, key as u64);
            mix_u64(state, (key >> 64) as u64)
        }
        DataType::Utf8 => mix_bytes(state, elem.read_str_bytes().unwrap_or(&[])),
        DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16 => {
            mix_bytes(state, elem.read_bytes().unwrap_or(&[]))
        }
        DataType::List(_) => {
            if let Some(lref) = elem.as_list_ref() {
                let len = list_ref_len(lref);
                state = mix_u64(state, len as u64);
                for i in 0..len {
                    state = hash_elem_ref(state, list_ref_elem(lref, i));
                }
            }
            state
        }
        DataType::MapUtf8 => {
            if let Some(mref) = elem.as_map_ref() {
                match mref {
                    MapRef::Const(entries) => {
                        state = mix_u64(state, entries.len() as u64);
                        for (k, v) in entries {
                            state = mix_bytes(state, k.as_bytes());
                            match v {
                                Some(vs) => {
                                    state = mix_u64(state, 1);
                                    state = mix_bytes(state, vs.as_bytes());
                                }
                                None => state = mix_u64(state, 0),
                            }
                        }
                    }
                    MapRef::Flat { data, start, end } => {
                        state = mix_u64(state, (end - start) as u64);
                        for idx in start..end {
                            state = mix_bytes(state, data.keys().get_bytes(idx).unwrap_or(&[]));
                            if data.value_nulls().is_some_and(|bm| !bm.get(idx)) {
                                state = mix_u64(state, 0);
                            } else {
                                state = mix_u64(state, 1);
                                state =
                                    mix_bytes(state, data.values().get_bytes(idx).unwrap_or(&[]));
                            }
                        }
                    }
                }
            }
            state
        }
        DataType::Events => {
            if let Some(eref) = elem.as_events_ref() {
                match eref {
                    EventsRef::Const(evs) => {
                        state = mix_u64(state, evs.len() as u64);
                        for ev in evs {
                            state = mix_u64(state, ev.time as u64);
                            state = mix_bytes(state, ev.name.as_bytes());
                            match &ev.attributes {
                                Some(a) => {
                                    state = mix_u64(state, 1);
                                    state = mix_bytes(state, a.as_bytes());
                                }
                                None => state = mix_u64(state, 0),
                            }
                        }
                    }
                    EventsRef::Flat { data, start, end } => {
                        state = mix_u64(state, (end - start) as u64);
                        for idx in start..end {
                            state = mix_u64(state, data.times()[idx] as u64);
                            state = mix_bytes(state, data.names().get_bytes(idx).unwrap_or(&[]));
                            if data.attribute_nulls().is_some_and(|bm| !bm.get(idx)) {
                                state = mix_u64(state, 0);
                            } else {
                                state = mix_u64(state, 1);
                                state = mix_bytes(
                                    state,
                                    data.attributes().get_bytes(idx).unwrap_or(&[]),
                                );
                            }
                        }
                    }
                }
            }
            state
        }
        DataType::Links => {
            if let Some(lref) = elem.as_links_ref() {
                match lref {
                    LinksRef::Const(lks) => {
                        state = mix_u64(state, lks.len() as u64);
                        for lk in lks {
                            state = mix_bytes(state, &lk.trace_id);
                            state = mix_bytes(state, &lk.span_id);
                            match &lk.attributes {
                                Some(a) => {
                                    state = mix_u64(state, 1);
                                    state = mix_bytes(state, a.as_bytes());
                                }
                                None => state = mix_u64(state, 0),
                            }
                        }
                    }
                    LinksRef::Flat { data, start, end } => {
                        state = mix_u64(state, (end - start) as u64);
                        for idx in start..end {
                            state = mix_bytes(state, &data.trace_ids()[idx]);
                            state = mix_bytes(state, &data.span_ids()[idx]);
                            if data.attribute_nulls().is_some_and(|bm| !bm.get(idx)) {
                                state = mix_u64(state, 0);
                            } else {
                                state = mix_u64(state, 1);
                                state = mix_bytes(
                                    state,
                                    data.attributes().get_bytes(idx).unwrap_or(&[]),
                                );
                            }
                        }
                    }
                }
            }
            state
        }
    }
}

/// Computes a canonical 64-bit hash for `row` across `cols` (handling `NULL`,
/// canonical `F64` `-0.0`/`NaN`, `Decimal128` scale normalization, `Interval`,
/// and nested `List`/`MapUtf8`/`Events`/`Links`).
pub(crate) fn hash_key_row(cols: &[&Column], row: usize, seed: u64) -> u64 {
    let mut state = seed;
    for col in cols {
        let elem = if col.is_null(row) {
            ElemRef::Null
        } else {
            ElemRef::Col(col, row)
        };
        state = hash_elem_ref(state, elem);
    }
    splitmix64(state)
}

fn row_has_null_key(cols: &[&Column], row: usize) -> bool {
    cols.iter().any(|c| c.is_null(row))
}

fn elem_eq(ea: ElemRef<'_>, eb: ElemRef<'_>) -> Result<bool, QueryError> {
    match (ea.is_null(), eb.is_null()) {
        (true, true) => return Ok(true),
        (true, false) | (false, true) => return Ok(false),
        (false, false) => {}
    }
    match (ea.data_type(), eb.data_type()) {
        (DataType::Null, DataType::Null) => Ok(true),
        (DataType::Bool, DataType::Bool) => Ok(ea.read_bool() == eb.read_bool()),
        (DataType::I64, DataType::I64) => Ok(ea.read_i64() == eb.read_i64()),
        (DataType::F64, DataType::F64) => match (ea.read_f64(), eb.read_f64()) {
            (Some(x), Some(y)) => Ok(f64_cmp(x, y) == Ordering::Equal),
            _ => Ok(false),
        },
        (DataType::Decimal128 { .. }, DataType::Decimal128 { .. }) => {
            match (ea.read_decimal(), eb.read_decimal()) {
                (Some((x, s1)), Some((y, s2))) => {
                    Ok(compare_decimals(x, s1, y, s2)? == Ordering::Equal)
                }
                _ => Ok(false),
            }
        }
        (DataType::TimestampNs { .. }, DataType::TimestampNs { .. }) => {
            Ok(ea.read_timestamp() == eb.read_timestamp())
        }
        (DataType::Date, DataType::Date) => Ok(ea.read_date() == eb.read_date()),
        (DataType::Interval, DataType::Interval) => {
            Ok(ea.read_interval().map(|x| x.canonical_key())
                == eb.read_interval().map(|x| x.canonical_key()))
        }
        (DataType::Utf8, DataType::Utf8) => Ok(ea.read_str_bytes() == eb.read_str_bytes()),
        (
            DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16,
            DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16,
        ) => Ok(ea.read_bytes() == eb.read_bytes()),
        (DataType::List(_), DataType::List(_)) => {
            let (Some(la), Some(lb)) = (
                match ea {
                    ElemRef::Col(c, r) => list_ref_at(c, r),
                    _ => ea.as_list_ref(),
                },
                match eb {
                    ElemRef::Col(c, r) => list_ref_at(c, r),
                    _ => eb.as_list_ref(),
                },
            ) else {
                return Ok(false);
            };
            let len_a = list_ref_len(la);
            let len_b = list_ref_len(lb);
            if len_a != len_b {
                return Ok(false);
            }
            for i in 0..len_a {
                if !elem_eq(list_ref_elem(la, i), list_ref_elem(lb, i))? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(ea.to_scalar().semantic_eq(&eb.to_scalar())),
    }
}

fn keys_equal(
    left_cols: &[&Column],
    left_row: usize,
    right_cols: &[&Column],
    right_row: usize,
    null_equals_null: bool,
) -> Result<bool, QueryError> {
    for (lc, rc) in left_cols.iter().zip(right_cols) {
        let ln = lc.is_null(left_row);
        let rn = rc.is_null(right_row);
        if ln || rn {
            if !(ln && rn && null_equals_null) {
                return Ok(false);
            }
            continue;
        }
        if !elem_eq(ElemRef::Col(lc, left_row), ElemRef::Col(rc, right_row))? {
            return Ok(false);
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// BuildTable & Grace partitioning helpers
// ---------------------------------------------------------------------------

struct BuildTable {
    batches: Vec<Batch>,
    computed_keys: Vec<Vec<Option<Arc<Column>>>>,
    row_locs: Vec<(u32, u32)>,
    row_hashes: Vec<u64>,
    buckets: Vec<u32>,
    next: Vec<u32>,
    matched: Option<Bitmap>,
}

struct BuildTableConfig<'a> {
    total_rows: usize,
    num_buckets: usize,
    key_evals: &'a [KeyEval],
    null_equals_null: bool,
    track_matched: bool,
    seed: u64,
}

impl BuildTable {
    fn key_cols_for_batch<'a>(
        &'a self,
        batch_idx: usize,
        key_evals: &[KeyEval],
    ) -> Result<Vec<&'a Column>, QueryError> {
        resolve_key_refs(
            key_evals,
            &self.batches[batch_idx],
            &self.computed_keys[batch_idx],
        )
    }

    fn index_bytes(total_rows: usize, track_matched: bool) -> (usize, usize) {
        let num_buckets = (total_rows.saturating_mul(2)).next_power_of_two().max(16);
        let matched_bytes = if track_matched {
            bitmap_mem_bytes(total_rows)
        } else {
            0
        };
        let bytes = total_rows
            .saturating_mul(size_of::<(u32, u32)>() + size_of::<u64>() + 4)
            .saturating_add(num_buckets.saturating_mul(4))
            .saturating_add(matched_bytes);
        (bytes, num_buckets)
    }

    fn try_reserve_index(
        total_rows: usize,
        track_matched: bool,
        headroom: usize,
        build_res: &mut Reservation,
    ) -> Result<(usize, usize), ColumnError> {
        let (index_bytes, num_buckets) = Self::index_bytes(total_rows, track_matched);
        build_res.try_grow(index_bytes.saturating_add(headroom))?;
        if headroom > 0 {
            build_res.shrink(headroom);
        }
        Ok((index_bytes, num_buckets))
    }

    fn populate_from_buffers(
        batches: Vec<Batch>,
        computed_keys: Vec<Vec<Option<Arc<Column>>>>,
        cfg: &BuildTableConfig<'_>,
        cancel: &CancelToken,
    ) -> Result<Self, QueryError> {
        if cfg.total_rows >= u32::MAX as usize {
            return Err(QueryError::TooLarge);
        }
        let mut row_locs = Vec::with_capacity(cfg.total_rows);
        let mut row_hashes = Vec::with_capacity(cfg.total_rows);
        let mut buckets = vec![0u32; cfg.num_buckets];
        let mut next = Vec::with_capacity(cfg.total_rows);
        let mask = cfg.num_buckets - 1;

        for (b_idx, batch) in batches.iter().enumerate() {
            let kcols = resolve_key_refs(cfg.key_evals, batch, &computed_keys[b_idx])?;
            for r in 0..batch.num_rows() {
                if (r & CANCEL_CHECK_MASK) == 0 && cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                if !cfg.null_equals_null && row_has_null_key(&kcols, r) {
                    row_locs.push((b_idx as u32, r as u32));
                    row_hashes.push(0);
                    next.push(0);
                    continue;
                }
                let h = hash_key_row(&kcols, r, cfg.seed);
                let flat_id = row_locs.len();
                row_locs.push((b_idx as u32, r as u32));
                row_hashes.push(h);
                let slot = (h as usize) & mask;
                let prev_head = buckets[slot];
                next.push(prev_head);
                buckets[slot] = (flat_id as u32) + 1;
            }
        }

        let matched = cfg
            .track_matched
            .then(|| Bitmap::new_zeroed(cfg.total_rows));
        Ok(Self {
            batches,
            computed_keys,
            row_locs,
            row_hashes,
            buckets,
            next,
            matched,
        })
    }
}

fn new_writer_array() -> [Option<SpillAppender>; NUM_JOIN_PARTITIONS] {
    std::array::from_fn(|_| None)
}

fn new_file_array() -> [Option<SpillFile>; NUM_JOIN_PARTITIONS] {
    std::array::from_fn(|_| None)
}

fn finish_writers(
    writers: &mut [Option<SpillAppender>; NUM_JOIN_PARTITIONS],
) -> [Option<SpillFile>; NUM_JOIN_PARTITIONS] {
    let mut files = new_file_array();
    for (p, slot) in writers.iter_mut().enumerate() {
        if let Some(w) = slot.take() {
            files[p] = w.finish();
        }
    }
    files
}

fn write_chunked_sub_batch(
    writer: &mut SpillAppender,
    batch: &Batch,
    indices: &[u32],
    frame_budget: usize,
    mut res: Option<&mut Reservation>,
) -> Result<(), QueryError> {
    if indices.is_empty() {
        return Ok(());
    }
    let before = res.as_ref().map_or(0, |r| r.size());
    let rows_per_row_est = (batch.memory_bytes() / batch.raw_len().max(1)).max(1);
    let max_rows = (frame_budget / rows_per_row_est).max(1).min(indices.len());
    let mut start = 0usize;
    while start < indices.len() {
        let end = (start + max_rows).min(indices.len());
        let sub_idx = &indices[start..end];
        let sub = match take_batch_rows(batch, sub_idx, res.as_deref_mut()) {
            Ok(s) => s,
            Err(QueryError::TooLarge) if sub_idx.len() > 1 => {
                rollback_res(res.as_deref_mut(), before);
                let half = sub_idx.len() / 2;
                write_chunked_sub_batch(
                    writer,
                    batch,
                    &sub_idx[..half],
                    frame_budget,
                    res.as_deref_mut(),
                )?;
                write_chunked_sub_batch(
                    writer,
                    batch,
                    &sub_idx[half..],
                    frame_budget,
                    res.as_deref_mut(),
                )?;
                start = end;
                continue;
            }
            Err(err) => {
                rollback_res(res, before);
                return Err(err);
            }
        };
        if sub.memory_bytes() > frame_budget && sub_idx.len() > 1 {
            drop(sub);
            rollback_res(res.as_deref_mut(), before);
            let half = sub_idx.len() / 2;
            write_chunked_sub_batch(
                writer,
                batch,
                &sub_idx[..half],
                frame_budget,
                res.as_deref_mut(),
            )?;
            write_chunked_sub_batch(
                writer,
                batch,
                &sub_idx[half..],
                frame_budget,
                res.as_deref_mut(),
            )?;
        } else {
            writer.append_batch(&sub, None)?;
            drop(sub);
            rollback_res(res.as_deref_mut(), before);
        }
        start = end;
    }
    Ok(())
}

fn take_batch_rows(
    batch: &Batch,
    indices: &[u32],
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let mut cols = Vec::with_capacity(batch.columns().len());
    for col in batch.columns() {
        match col.take(indices, res.as_deref_mut()) {
            Ok(flat) => cols.push(Column::Flat(flat)),
            Err(err) => {
                rollback_res(res, before);
                return Err(err.into());
            }
        }
    }
    let out = match Batch::try_new_all(Arc::clone(batch.schema()), cols, indices.len()) {
        Ok(b) => b,
        Err(err) => {
            rollback_res(res, before);
            return Err(err.into());
        }
    };
    reconcile_res(res, before, out.memory_bytes())?;
    Ok(out)
}

struct PartitionSink<'a> {
    null_equals_null: bool,
    drop_null_keys: bool,
    seed: u64,
    writers: &'a mut [Option<SpillAppender>; NUM_JOIN_PARTITIONS],
    spill: &'a SpillManager,
    frame_budget: usize,
    allowed_partitions: Option<&'a [bool; NUM_JOIN_PARTITIONS]>,
    scratch_res: &'a mut Reservation,
}

fn partition_batch_into_writers(
    batch: &Batch,
    key_cols: &[&Column],
    sink: &mut PartitionSink<'_>,
) -> Result<Vec<u32>, QueryError> {
    let mut part_indices: [Vec<u32>; NUM_JOIN_PARTITIONS] = std::array::from_fn(|_| Vec::new());
    let mut bypassed = Vec::new();

    for r in 0..batch.num_rows() {
        if !sink.null_equals_null && row_has_null_key(key_cols, r) {
            if !sink.drop_null_keys {
                bypassed.push(r as u32);
            }
            continue;
        }
        let h = hash_key_row(key_cols, r, sink.seed);
        let p = join_partition(h);
        if let Some(allowed) = sink.allowed_partitions
            && !allowed[p]
        {
            bypassed.push(r as u32);
            continue;
        }
        part_indices[p].push(r as u32);
    }

    for (p, indices) in part_indices.iter().enumerate() {
        if indices.is_empty() {
            continue;
        }
        if sink.writers[p].is_none() {
            sink.writers[p] = Some(sink.spill.create_appender());
        }
        if let Some(w) = sink.writers[p].as_mut() {
            write_chunked_sub_batch(w, batch, indices, sink.frame_budget, Some(sink.scratch_res))?;
        }
    }

    Ok(bypassed)
}

fn spill_buffered_batches(
    batches: &mut Vec<Batch>,
    computed_keys: &mut Vec<Vec<Option<Arc<Column>>>>,
    key_evals: &[KeyEval],
    sink: &mut PartitionSink<'_>,
    build_res: &mut Reservation,
) -> Result<(), QueryError> {
    let drained_batches = std::mem::take(batches);
    let drained_keys = std::mem::take(computed_keys);
    for (batch, comp) in drained_batches.into_iter().zip(drained_keys) {
        let batch_bytes = batch.memory_bytes();
        let key_bytes: usize = comp
            .iter()
            .filter_map(Option::as_ref)
            .map(|c| c.memory_bytes())
            .sum();
        let krefs = resolve_key_refs(key_evals, &batch, &comp)?;
        let _ = partition_batch_into_writers(&batch, &krefs, sink)?;
        drop(comp);
        drop(batch);
        build_res.shrink(batch_bytes.saturating_add(key_bytes));
    }
    build_res.free();
    Ok(())
}

// ---------------------------------------------------------------------------
// Output batch construction helpers
// ---------------------------------------------------------------------------

fn build_unmatched_left_batch(
    left_batch: &Batch,
    left_indices: &[u32],
    join_type: JoinType,
    output_schema: &Arc<Schema>,
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let n = left_indices.len();
    let mut cols = Vec::with_capacity(output_schema.len());
    for c in left_batch.columns() {
        cols.push(Column::Flat(c.take(left_indices, res.as_deref_mut())?));
    }
    if !matches!(
        join_type,
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
    ) {
        for f in &output_schema.fields()[left_batch.columns().len()..] {
            cols.push(Column::try_new_const(
                ScalarValue::Null(f.data_type.clone()),
                n,
            )?);
        }
    }
    let out = Batch::try_new_all(Arc::clone(output_schema), cols, n)?;
    reconcile_res(res, before, out.memory_bytes())?;
    Ok(out)
}

fn build_unmatched_right_batch(
    right_batch: &Batch,
    right_indices: &[u32],
    left_len: usize,
    output_schema: &Arc<Schema>,
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let n = right_indices.len();
    let mut cols = Vec::with_capacity(output_schema.len());
    for f in &output_schema.fields()[..left_len] {
        cols.push(Column::try_new_const(
            ScalarValue::Null(f.data_type.clone()),
            n,
        )?);
    }
    for c in right_batch.columns() {
        cols.push(Column::Flat(c.take(right_indices, res.as_deref_mut())?));
    }
    let out = Batch::try_new_all(Arc::clone(output_schema), cols, n)?;
    reconcile_res(res, before, out.memory_bytes())?;
    Ok(out)
}

fn build_unmatched_build_table_batch(
    table: &BuildTable,
    build_ids: &[u32],
    left_len: usize,
    output_schema: &Arc<Schema>,
    eval_ctx: &EvalContext,
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let n = build_ids.len();
    let mut cols = Vec::with_capacity(output_schema.len());
    for f in &output_schema.fields()[..left_len] {
        cols.push(Column::try_new_const(
            ScalarValue::Null(f.data_type.clone()),
            n,
        )?);
    }
    let right_fields = &output_schema.fields()[left_len..];
    for (col_idx, field) in right_fields.iter().enumerate() {
        let mut sources = Vec::with_capacity(n);
        for &bid in build_ids {
            let (b_idx, r_idx) = table.row_locs[bid as usize];
            sources.push(Some((
                table.batches[b_idx as usize].columns()[col_idx].as_ref(),
                r_idx as usize,
            )));
        }
        cols.push(build_flat_from_sources(
            &field.data_type,
            &sources,
            &mut res,
            eval_ctx,
            before,
        )?);
    }
    let out = Batch::try_new_all(Arc::clone(output_schema), cols, n)?;
    reconcile_res(res, before, out.memory_bytes())?;
    Ok(out)
}

fn build_paired_batch(
    left_batch: &Batch,
    table: Option<&BuildTable>,
    pairs: &[(u32, Option<u32>)],
    schema: &Arc<Schema>,
    include_right: bool,
    eval_ctx: &EvalContext,
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let n = pairs.len();
    let left_len = left_batch.columns().len();
    let mut cols = Vec::with_capacity(schema.len());

    let l_idx: Vec<u32> = pairs.iter().map(|(l, _)| *l).collect();
    for c in left_batch.columns() {
        cols.push(Column::Flat(c.take(&l_idx, res.as_deref_mut())?));
    }

    if include_right {
        let right_fields = &schema.fields()[left_len..];
        let all_right_none = pairs.iter().all(|(_, r)| r.is_none());
        if all_right_none {
            for f in right_fields {
                cols.push(Column::try_new_const(
                    ScalarValue::Null(f.data_type.clone()),
                    n,
                )?);
            }
        } else if let Some(tbl) = table {
            for (col_idx, field) in right_fields.iter().enumerate() {
                let mut sources = Vec::with_capacity(n);
                for (_, r) in pairs {
                    match r {
                        Some(bid) => {
                            let (b_idx, r_idx) = tbl.row_locs[*bid as usize];
                            sources.push(Some((
                                tbl.batches[b_idx as usize].columns()[col_idx].as_ref(),
                                r_idx as usize,
                            )));
                        }
                        None => sources.push(None),
                    }
                }
                cols.push(build_flat_from_sources(
                    &field.data_type,
                    &sources,
                    &mut res,
                    eval_ctx,
                    before,
                )?);
            }
        }
    }

    let out = Batch::try_new_all(Arc::clone(schema), cols, n)?;
    reconcile_res(res, before, out.memory_bytes())?;
    Ok(out)
}

fn rollback_res(res: Option<&mut Reservation>, before: usize) {
    if let Some(r) = res {
        let cur = r.size();
        if cur > before {
            r.shrink(cur - before);
        }
    }
}

fn reconcile_res(
    res: Option<&mut Reservation>,
    before: usize,
    target_bytes: usize,
) -> Result<(), QueryError> {
    let Some(r) = res else {
        return Ok(());
    };
    let Some(target) = before.checked_add(target_bytes) else {
        rollback_res(Some(r), before);
        return Err(QueryError::TooLarge);
    };
    let cur = r.size();
    if target > cur {
        if let Err(err) = r.try_grow(target - cur) {
            rollback_res(Some(r), before);
            return Err(err.into());
        }
    } else if target < cur {
        r.shrink(cur - target);
    }
    Ok(())
}

fn compact_for_join(batch: Batch, pull_res: &mut Reservation) -> Result<Batch, QueryError> {
    if batch.selection().is_all(batch.raw_len()) {
        return Ok(batch);
    }
    let compacted = batch.compact(Some(pull_res))?;
    drop(batch);
    let target = compacted.memory_bytes();
    if pull_res.size() > target {
        pull_res.shrink(pull_res.size() - target);
    } else if pull_res.size() < target {
        pull_res.try_grow(target - pull_res.size())?;
    }
    Ok(compacted)
}

fn pull_next_non_empty(
    streams: &mut VecDeque<Box<dyn PartitionStream>>,
    cancel: &CancelToken,
    pull_res: &mut Reservation,
) -> Result<Option<Batch>, QueryError> {
    while let Some(front) = streams.front_mut() {
        if cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        match front.next_batch(cancel, Some(pull_res))? {
            Some(batch) => {
                if batch.is_empty() {
                    drop(batch);
                    pull_res.free();
                    continue;
                }
                return compact_for_join(batch, pull_res).map(Some);
            }
            None => {
                pull_res.free();
                streams.pop_front();
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Stream state machine
// ---------------------------------------------------------------------------

struct HashJoinStream {
    spec: HashJoinSpec,
    left_schema: Arc<Schema>,
    right_schema: Arc<Schema>,
    output_schema: Arc<Schema>,
    combined_schema: Arc<Schema>,
    left_key_evals: Vec<KeyEval>,
    right_key_evals: Vec<KeyEval>,
    ctx: ExecContext,
    batch_size: usize,
    pull_res: Reservation,
    scratch_res: Reservation,
    pending_res: Reservation,
    pending_out: VecDeque<Batch>,
    phase: Phase,
}

enum Phase {
    Cross(Box<CrossState>),
    BuildRight(Box<BuildRightState>),
    PassThroughLeft(VecDeque<Box<dyn PartitionStream>>),
    SpillPartitionLeft(Box<SpillPartitionLeftState>),
    ProcessSpillTasks(SpillTasksState),
    ProbeInMemory(Box<ProbeState>),
    EmitUnmatchedBuild(EmitUnmatchedBuildState),
    EmitUnmatchedBuildFile(EmitUnmatchedBuildFileState),
    EmitUnmatchedProbeFile(EmitUnmatchedProbeFileState),
    Done,
}

struct CrossState {
    right_streams: VecDeque<Box<dyn PartitionStream>>,
    left_streams: VecDeque<Box<dyn PartitionStream>>,
    right_batches: Vec<Batch>,
    total_right_rows: usize,
    build_res: Reservation,
    built: bool,
    cur_left: Option<Batch>,
    left_row: usize,
    right_batch_idx: usize,
    right_row: usize,
}

struct BuildRightState {
    right_streams: VecDeque<Box<dyn PartitionStream>>,
    left_streams: Option<VecDeque<Box<dyn PartitionStream>>>,
    buffered_batches: Vec<Batch>,
    buffered_computed_keys: Vec<Vec<Option<Arc<Column>>>>,
    buffered_rows: usize,
    max_batch_bytes: usize,
    spilled: bool,
    spill_immediately: bool,
    build_writers: [Option<SpillAppender>; NUM_JOIN_PARTITIONS],
    build_res: Reservation,
}

struct SpillPartitionLeftState {
    left_streams: VecDeque<Box<dyn PartitionStream>>,
    build_files: [Option<SpillFile>; NUM_JOIN_PARTITIONS],
    probe_writers: [Option<SpillAppender>; NUM_JOIN_PARTITIONS],
    allowed_partitions: [bool; NUM_JOIN_PARTITIONS],
    build_res: Reservation,
}

enum PartitionTask {
    Join {
        build_file: SpillFile,
        probe_file: SpillFile,
        depth: usize,
    },
    EmitUnmatchedBuild(SpillFile),
    EmitUnmatchedProbe(SpillFile),
}

struct SpillTasksState {
    tasks: Vec<PartitionTask>,
    build_res: Reservation,
}

struct ProbeBatchState {
    batch: Batch,
    key_cols: Vec<Option<Arc<Column>>>,
    next_row: usize,
    active_bucket_next: Option<u32>,
    active_hash: u64,
    unmatched_scan_pos: usize,
    row_matched: Vec<bool>,
    row_emitted: Vec<bool>,
    row_chain_done: Vec<bool>,
}

enum ProbeSource {
    Streams(VecDeque<Box<dyn PartitionStream>>),
    Spill {
        reader: SpillReader,
        _file: SpillFile,
    },
}

struct ProbeState {
    table: BuildTable,
    source: ProbeSource,
    cur: Option<ProbeBatchState>,
    seed: u64,
    build_res: Reservation,
    remaining_tasks: Option<Vec<PartitionTask>>,
}

struct EmitUnmatchedBuildState {
    table: BuildTable,
    next_id: usize,
    build_res: Reservation,
    remaining_tasks: Option<Vec<PartitionTask>>,
}

type ComputedKeyCols = Vec<Option<Arc<Column>>>;

struct RepartitionInput {
    next_depth: usize,
    frame_budget: usize,
    buffered_batches: Vec<Batch>,
    buffered_keys: Vec<ComputedKeyCols>,
    cur_batch: Option<(Batch, Option<ComputedKeyCols>)>,
    build_reader: Option<SpillReader>,
    build_file: SpillFile,
    probe_file: SpillFile,
}

struct EmitUnmatchedBuildFileState {
    reader: SpillReader,
    _file: SpillFile,
    build_res: Reservation,
    remaining_tasks: Vec<PartitionTask>,
}

struct EmitUnmatchedProbeFileState {
    reader: SpillReader,
    _file: SpillFile,
    build_res: Reservation,
    remaining_tasks: Vec<PartitionTask>,
}

fn queue_sliced_batch(
    batch: Batch,
    batch_size: usize,
    scratch_res: &mut Reservation,
    pending_res: &mut Reservation,
    pending_out: &mut VecDeque<Batch>,
) -> Result<(), QueryError> {
    if batch.is_empty() {
        return Ok(());
    }
    let orig_bytes = batch.memory_bytes();
    if batch.num_rows() <= batch_size {
        transfer_or_grow(scratch_res, pending_res, orig_bytes)?;
        pending_out.push_back(batch);
        return Ok(());
    }
    let pending_before = pending_res.size();
    let mut slices = Vec::new();
    let mut offset = 0usize;
    while offset < batch.num_rows() {
        let len = (batch.num_rows() - offset).min(batch_size);
        match batch.slice(offset, len, Some(pending_res)) {
            Ok(slice) => slices.push(slice),
            Err(err) => {
                rollback_res(Some(pending_res), pending_before);
                return Err(err.into());
            }
        }
        offset += len;
    }
    drop(batch);
    scratch_res.shrink(orig_bytes.min(scratch_res.size()));
    pending_out.extend(slices);
    Ok(())
}

fn pop_pending(
    pending_out: &mut VecDeque<Batch>,
    pending_res: &mut Reservation,
    res: Option<&mut Reservation>,
) -> Result<Option<Batch>, QueryError> {
    let Some(b) = pending_out.pop_front() else {
        return Ok(None);
    };
    let bytes = b.memory_bytes();
    if let Some(cr) = res {
        transfer_or_grow(pending_res, cr, bytes)?;
    } else {
        pending_res.shrink(bytes.min(pending_res.size()));
    }
    Ok(Some(b))
}

impl HashJoinStream {
    fn check_cancel(&self, cancel: &CancelToken) -> Result<(), QueryError> {
        if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        Ok(())
    }

    fn eval_ctx(&self, cancel: &CancelToken) -> EvalContext {
        if self.ctx.eval.cancel.is_cancelled() {
            self.ctx.eval.clone()
        } else {
            self.ctx.eval.with_cancel(cancel.clone())
        }
    }

    fn frame_budget(&self) -> usize {
        live_join_frame_budget(&self.ctx.pool)
    }

    fn pull_headroom(max_batch_bytes: usize, frame_budget: usize) -> usize {
        max_batch_bytes
            .max(frame_budget)
            .saturating_mul(2)
            .saturating_add(1024)
    }

    fn queue_sliced_batch(&mut self, batch: Batch) -> Result<(), QueryError> {
        queue_sliced_batch(
            batch,
            self.batch_size,
            &mut self.scratch_res,
            &mut self.pending_res,
            &mut self.pending_out,
        )
    }

    fn pop_pending(&mut self, res: Option<&mut Reservation>) -> Result<Option<Batch>, QueryError> {
        pop_pending(&mut self.pending_out, &mut self.pending_res, res)
    }

    fn cleanup_reservations(&mut self) {
        self.pull_res.free();
        self.scratch_res.free();
        self.pending_res.free();
        self.pending_out.clear();
        self.phase = Phase::Done;
    }

    fn step_cross(
        &mut self,
        cancel: &CancelToken,
        res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let Phase::Cross(mut st) = std::mem::replace(&mut self.phase, Phase::Done) else {
            return Ok(None);
        };
        let eval_ctx = self.eval_ctx(cancel);

        if !st.built {
            while let Some(batch) =
                pull_next_non_empty(&mut st.right_streams, cancel, &mut self.pull_res)?
            {
                self.check_cancel(cancel)?;
                let bytes = batch.memory_bytes();
                transfer_or_grow(&mut self.pull_res, &mut st.build_res, bytes)?;
                self.pull_res.free();
                st.total_right_rows = st.total_right_rows.saturating_add(batch.num_rows());
                st.right_batches.push(batch);
            }
            st.built = true;
            if st.total_right_rows == 0 {
                st.build_res.free();
                self.phase = Phase::Done;
                return Ok(None);
            }
        }

        loop {
            self.check_cancel(cancel)?;
            if st.cur_left.is_none() {
                match pull_next_non_empty(&mut st.left_streams, cancel, &mut self.pull_res)? {
                    Some(lb) => {
                        st.cur_left = Some(lb);
                        st.left_row = 0;
                        st.right_batch_idx = 0;
                        st.right_row = 0;
                    }
                    None => {
                        st.build_res.free();
                        self.phase = Phase::Done;
                        return Ok(None);
                    }
                }
            }

            let Some(lb) = st.cur_left.as_ref() else {
                continue;
            };
            let mut left_idx = Vec::with_capacity(self.batch_size);
            let mut right_refs: Vec<(usize, usize)> = Vec::with_capacity(self.batch_size);

            while left_idx.len() < self.batch_size && st.left_row < lb.num_rows() {
                let rb = &st.right_batches[st.right_batch_idx];
                while left_idx.len() < self.batch_size && st.right_row < rb.num_rows() {
                    left_idx.push(st.left_row as u32);
                    right_refs.push((st.right_batch_idx, st.right_row));
                    st.right_row += 1;
                }
                if st.right_row >= rb.num_rows() {
                    st.right_row = 0;
                    st.right_batch_idx += 1;
                    if st.right_batch_idx >= st.right_batches.len() {
                        st.right_batch_idx = 0;
                        st.left_row += 1;
                    }
                }
            }

            let left_done = st.left_row >= lb.num_rows();
            let out =
                self.build_cross_batch(lb, &left_idx, &st.right_batches, &right_refs, &eval_ctx)?;
            if left_done {
                st.cur_left = None;
                self.pull_res.free();
            }

            let final_out = if let Some(pred) = &self.spec.residual_filter {
                let mask = eval_filter(pred, &out, &eval_ctx, Some(&mut self.scratch_res))?;
                let filtered = out.into_filter_mask(&mask)?;
                drop(mask);
                let filtered_bytes = filtered.memory_bytes();
                if self.scratch_res.size() > filtered_bytes {
                    self.scratch_res
                        .shrink(self.scratch_res.size() - filtered_bytes);
                }
                if filtered.is_empty() {
                    self.scratch_res.free();
                    continue;
                }
                let compacted = filtered.compact(Some(&mut self.scratch_res))?;
                drop(filtered);
                let compacted_bytes = compacted.memory_bytes();
                if self.scratch_res.size() > compacted_bytes {
                    self.scratch_res
                        .shrink(self.scratch_res.size() - compacted_bytes);
                }
                compacted
            } else {
                out
            };
            let out_bytes = final_out.memory_bytes();
            if let Some(cr) = res {
                transfer_or_grow(&mut self.scratch_res, cr, out_bytes)?;
            }
            self.scratch_res.free();

            self.phase = Phase::Cross(st);
            return Ok(Some(final_out));
        }
    }

    fn build_cross_batch(
        &mut self,
        left_batch: &Batch,
        left_idx: &[u32],
        right_batches: &[Batch],
        right_refs: &[(usize, usize)],
        eval_ctx: &EvalContext,
    ) -> Result<Batch, QueryError> {
        let before = self.scratch_res.size();
        let n = left_idx.len();
        let mut cols = Vec::with_capacity(self.output_schema.len());
        for c in left_batch.columns() {
            cols.push(Column::Flat(c.take(left_idx, Some(&mut self.scratch_res))?));
        }
        let right_fields = &self.output_schema.fields()[left_batch.columns().len()..];
        for (col_idx, field) in right_fields.iter().enumerate() {
            let mut sources = Vec::with_capacity(n);
            for &(rb_idx, r_row) in right_refs {
                sources.push(Some((
                    right_batches[rb_idx].columns()[col_idx].as_ref(),
                    r_row,
                )));
            }
            let mut sref = Some(&mut self.scratch_res);
            cols.push(build_flat_from_sources(
                &field.data_type,
                &sources,
                &mut sref,
                eval_ctx,
                before,
            )?);
        }
        Ok(Batch::try_new_all(
            Arc::clone(&self.output_schema),
            cols,
            n,
        )?)
    }

    fn spill_build_right_state(
        st: &mut BuildRightState,
        key_evals: &[KeyEval],
        null_equals_null: bool,
        seed: u64,
        spill: &SpillManager,
        frame_budget: usize,
        scratch_res: &mut Reservation,
    ) -> Result<(), QueryError> {
        st.spilled = true;
        st.buffered_rows = 0;
        let mut sink = PartitionSink {
            null_equals_null,
            drop_null_keys: false,
            seed,
            writers: &mut st.build_writers,
            spill,
            frame_budget,
            allowed_partitions: None,
            scratch_res,
        };
        spill_buffered_batches(
            &mut st.buffered_batches,
            &mut st.buffered_computed_keys,
            key_evals,
            &mut sink,
            &mut st.build_res,
        )
    }

    fn step_build_right(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::BuildRight(mut st) = std::mem::replace(&mut self.phase, Phase::Done) else {
            return Ok(());
        };
        let eval_ctx = self.eval_ctx(cancel);
        let part_seed = partition_hash_seed(0);
        let table_seed = table_hash_seed(0);
        let frame_budget = self.frame_budget();
        let emit_null_build = matches!(self.spec.join_type, JoinType::Right | JoinType::Full);

        if st.spill_immediately && !st.spilled {
            st.spill_immediately = false;
            if st.buffered_rows > 0 {
                Self::spill_build_right_state(
                    &mut st,
                    &self.right_key_evals,
                    self.spec.null_equals_null,
                    part_seed,
                    &self.ctx.spill,
                    frame_budget,
                    &mut self.scratch_res,
                )?;
            }
        }

        while let Some(batch) =
            pull_next_non_empty(&mut st.right_streams, cancel, &mut self.pull_res)?
        {
            self.check_cancel(cancel)?;
            let batch_bytes = batch.memory_bytes();
            st.max_batch_bytes = st.max_batch_bytes.max(batch_bytes);

            let key_cols_eval = match evaluate_owned_keys(
                &self.right_key_evals,
                &batch,
                &eval_ctx,
                Some(&mut self.scratch_res),
            ) {
                Ok(k) => k,
                Err(QueryError::TooLarge) if !st.spilled && st.buffered_rows > 0 => {
                    Self::spill_build_right_state(
                        &mut st,
                        &self.right_key_evals,
                        self.spec.null_equals_null,
                        part_seed,
                        &self.ctx.spill,
                        frame_budget,
                        &mut self.scratch_res,
                    )?;
                    evaluate_owned_keys(
                        &self.right_key_evals,
                        &batch,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    )?
                }
                Err(err) => return Err(err),
            };

            let (non_null_batch, non_null_keys) = if !self.spec.null_equals_null {
                let mut null_idx = Vec::new();
                let mut non_null_idx = Vec::new();
                {
                    let krefs = resolve_key_refs(&self.right_key_evals, &batch, &key_cols_eval)?;
                    for r in 0..batch.num_rows() {
                        if row_has_null_key(&krefs, r) {
                            null_idx.push(r as u32);
                        } else {
                            non_null_idx.push(r as u32);
                        }
                    }
                }

                if self.spec.join_type == JoinType::LeftAntiNullAware && !null_idx.is_empty() {
                    // SQL `NOT IN (SELECT ...)` with any NULL on the RHS emits 0 probe rows.
                    drop(key_cols_eval);
                    drop(batch);
                    st.buffered_batches.clear();
                    st.buffered_computed_keys.clear();
                    st.build_writers = new_writer_array();
                    st.build_res.free();
                    self.scratch_res.free();
                    self.pull_res.free();
                    self.phase = Phase::Done;
                    return Ok(());
                }

                if emit_null_build && !null_idx.is_empty() {
                    let unmatched = match build_unmatched_right_batch(
                        &batch,
                        &null_idx,
                        self.left_schema.len(),
                        &self.output_schema,
                        Some(&mut self.scratch_res),
                    ) {
                        Ok(b) => b,
                        Err(QueryError::TooLarge) if !st.spilled && st.buffered_rows > 0 => {
                            Self::spill_build_right_state(
                                &mut st,
                                &self.right_key_evals,
                                self.spec.null_equals_null,
                                part_seed,
                                &self.ctx.spill,
                                frame_budget,
                                &mut self.scratch_res,
                            )?;
                            build_unmatched_right_batch(
                                &batch,
                                &null_idx,
                                self.left_schema.len(),
                                &self.output_schema,
                                Some(&mut self.scratch_res),
                            )?
                        }
                        Err(err) => return Err(err),
                    };
                    self.queue_sliced_batch(unmatched)?;
                }

                if non_null_idx.is_empty() {
                    drop(key_cols_eval);
                    drop(batch);
                    self.scratch_res.free();
                    self.pull_res.free();
                    if !self.pending_out.is_empty() {
                        self.phase = Phase::BuildRight(st);
                        return Ok(());
                    }
                    continue;
                } else if null_idx.is_empty() {
                    (batch, key_cols_eval)
                } else {
                    drop(key_cols_eval);
                    self.scratch_res.free();
                    let sub_b =
                        match take_batch_rows(&batch, &non_null_idx, Some(&mut self.scratch_res)) {
                            Ok(b) => b,
                            Err(QueryError::TooLarge) if !st.spilled && st.buffered_rows > 0 => {
                                Self::spill_build_right_state(
                                    &mut st,
                                    &self.right_key_evals,
                                    self.spec.null_equals_null,
                                    part_seed,
                                    &self.ctx.spill,
                                    frame_budget,
                                    &mut self.scratch_res,
                                )?;
                                take_batch_rows(&batch, &non_null_idx, Some(&mut self.scratch_res))?
                            }
                            Err(err) => return Err(err),
                        };
                    drop(batch);
                    self.pull_res.free();
                    let sub_keys = match evaluate_owned_keys(
                        &self.right_key_evals,
                        &sub_b,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    ) {
                        Ok(k) => k,
                        Err(QueryError::TooLarge) if !st.spilled && st.buffered_rows > 0 => {
                            Self::spill_build_right_state(
                                &mut st,
                                &self.right_key_evals,
                                self.spec.null_equals_null,
                                part_seed,
                                &self.ctx.spill,
                                frame_budget,
                                &mut self.scratch_res,
                            )?;
                            evaluate_owned_keys(
                                &self.right_key_evals,
                                &sub_b,
                                &eval_ctx,
                                Some(&mut self.scratch_res),
                            )?
                        }
                        Err(err) => return Err(err),
                    };
                    (sub_b, sub_keys)
                }
            } else {
                (batch, key_cols_eval)
            };

            let nn_bytes = non_null_batch.memory_bytes();
            let nn_key_bytes: usize = non_null_keys
                .iter()
                .filter_map(Option::as_ref)
                .map(|c| c.memory_bytes())
                .sum();
            let needed = nn_bytes.saturating_add(nn_key_bytes);

            self.scratch_res.free();
            self.pull_res.free();

            if !st.spilled {
                let headroom = if st.buffered_rows > 0 {
                    Self::pull_headroom(st.max_batch_bytes, frame_budget)
                } else {
                    0
                };
                match st.build_res.try_grow(needed.saturating_add(headroom)) {
                    Ok(()) => {
                        if headroom > 0 {
                            st.build_res.shrink(headroom);
                        }
                        st.buffered_rows =
                            st.buffered_rows.saturating_add(non_null_batch.num_rows());
                        st.buffered_batches.push(non_null_batch);
                        st.buffered_computed_keys.push(non_null_keys);
                    }
                    Err(ColumnError::MemoryLimit { .. })
                        if st.buffered_rows > 0 || non_null_batch.num_rows() > 1 =>
                    {
                        Self::spill_build_right_state(
                            &mut st,
                            &self.right_key_evals,
                            self.spec.null_equals_null,
                            part_seed,
                            &self.ctx.spill,
                            frame_budget,
                            &mut self.scratch_res,
                        )?;

                        let krefs = resolve_key_refs(
                            &self.right_key_evals,
                            &non_null_batch,
                            &non_null_keys,
                        )?;
                        let mut sink = PartitionSink {
                            null_equals_null: self.spec.null_equals_null,
                            drop_null_keys: false,
                            seed: part_seed,
                            writers: &mut st.build_writers,
                            spill: &self.ctx.spill,
                            frame_budget,
                            allowed_partitions: None,
                            scratch_res: &mut self.scratch_res,
                        };
                        let _ = partition_batch_into_writers(&non_null_batch, &krefs, &mut sink)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            } else {
                let krefs =
                    resolve_key_refs(&self.right_key_evals, &non_null_batch, &non_null_keys)?;
                let mut sink = PartitionSink {
                    null_equals_null: self.spec.null_equals_null,
                    drop_null_keys: false,
                    seed: part_seed,
                    writers: &mut st.build_writers,
                    spill: &self.ctx.spill,
                    frame_budget,
                    allowed_partitions: None,
                    scratch_res: &mut self.scratch_res,
                };
                let _ = partition_batch_into_writers(&non_null_batch, &krefs, &mut sink)?;
            }

            if !self.pending_out.is_empty() {
                self.phase = Phase::BuildRight(st);
                return Ok(());
            }
        }

        // Right streams exhausted.
        let left_streams = st.left_streams.take().unwrap_or_default();
        if !st.spilled {
            if st.buffered_rows == 0 {
                st.build_res.free();
                if matches!(
                    self.spec.join_type,
                    JoinType::Left
                        | JoinType::Full
                        | JoinType::LeftAnti
                        | JoinType::LeftAntiNullAware
                ) {
                    self.phase = Phase::PassThroughLeft(left_streams);
                } else {
                    self.phase = Phase::Done;
                }
                return Ok(());
            }

            let track_matched = matches!(self.spec.join_type, JoinType::Right | JoinType::Full);
            match BuildTable::try_reserve_index(
                st.buffered_rows,
                track_matched,
                Self::pull_headroom(st.max_batch_bytes, frame_budget),
                &mut st.build_res,
            ) {
                Ok((_, num_buckets)) => {
                    let cfg = BuildTableConfig {
                        total_rows: st.buffered_rows,
                        num_buckets,
                        key_evals: &self.right_key_evals,
                        null_equals_null: self.spec.null_equals_null,
                        track_matched,
                        seed: table_seed,
                    };
                    let table = BuildTable::populate_from_buffers(
                        std::mem::take(&mut st.buffered_batches),
                        std::mem::take(&mut st.buffered_computed_keys),
                        &cfg,
                        cancel,
                    )?;
                    self.phase = Phase::ProbeInMemory(Box::new(ProbeState {
                        table,
                        source: ProbeSource::Streams(left_streams),
                        cur: None,
                        seed: table_seed,
                        build_res: st.build_res,
                        remaining_tasks: None,
                    }));
                }
                Err(ColumnError::MemoryLimit { .. }) if st.buffered_rows > 0 => {
                    let mut sink = PartitionSink {
                        null_equals_null: self.spec.null_equals_null,
                        drop_null_keys: false,
                        seed: part_seed,
                        writers: &mut st.build_writers,
                        spill: &self.ctx.spill,
                        frame_budget,
                        allowed_partitions: None,
                        scratch_res: &mut self.scratch_res,
                    };
                    spill_buffered_batches(
                        &mut st.buffered_batches,
                        &mut st.buffered_computed_keys,
                        &self.right_key_evals,
                        &mut sink,
                        &mut st.build_res,
                    )?;
                    let build_files = finish_writers(&mut st.build_writers);
                    let mut allowed = [false; NUM_JOIN_PARTITIONS];
                    for (p, f) in build_files.iter().enumerate() {
                        allowed[p] = f.is_some();
                    }
                    self.phase = Phase::SpillPartitionLeft(Box::new(SpillPartitionLeftState {
                        left_streams,
                        build_files,
                        probe_writers: new_writer_array(),
                        allowed_partitions: allowed,
                        build_res: st.build_res,
                    }));
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            let build_files = finish_writers(&mut st.build_writers);
            let mut allowed = [false; NUM_JOIN_PARTITIONS];
            for (p, f) in build_files.iter().enumerate() {
                allowed[p] = f.is_some();
            }
            self.phase = Phase::SpillPartitionLeft(Box::new(SpillPartitionLeftState {
                left_streams,
                build_files,
                probe_writers: new_writer_array(),
                allowed_partitions: allowed,
                build_res: st.build_res,
            }));
        }
        Ok(())
    }

    fn step_pass_through_left(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::PassThroughLeft(mut streams) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        if let Some(batch) = pull_next_non_empty(&mut streams, cancel, &mut self.pull_res)? {
            let indices: Vec<u32> = (0..batch.num_rows() as u32).collect();
            let out = build_unmatched_left_batch(
                &batch,
                &indices,
                self.spec.join_type,
                &self.output_schema,
                Some(&mut self.scratch_res),
            )?;
            drop(batch);
            self.pull_res.free();
            self.queue_sliced_batch(out)?;
            self.scratch_res.free();
            self.phase = Phase::PassThroughLeft(streams);
        } else {
            self.phase = Phase::Done;
        }
        Ok(())
    }

    fn step_spill_partition_left(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::SpillPartitionLeft(mut st) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        let eval_ctx = self.eval_ctx(cancel);
        let seed = partition_hash_seed(0);
        let frame_budget = self.frame_budget();
        let emit_unmatched_left = matches!(
            self.spec.join_type,
            JoinType::Left | JoinType::Full | JoinType::LeftAnti | JoinType::LeftAntiNullAware
        );

        while let Some(batch) =
            pull_next_non_empty(&mut st.left_streams, cancel, &mut self.pull_res)?
        {
            self.check_cancel(cancel)?;
            let key_cols_eval = evaluate_owned_keys(
                &self.left_key_evals,
                &batch,
                &eval_ctx,
                Some(&mut self.scratch_res),
            )?;
            let bypassed = {
                let krefs = resolve_key_refs(&self.left_key_evals, &batch, &key_cols_eval)?;
                let mut sink = PartitionSink {
                    null_equals_null: self.spec.null_equals_null,
                    drop_null_keys: self.spec.join_type == JoinType::LeftAntiNullAware,
                    seed,
                    writers: &mut st.probe_writers,
                    spill: &self.ctx.spill,
                    frame_budget,
                    allowed_partitions: Some(&st.allowed_partitions),
                    scratch_res: &mut self.scratch_res,
                };
                partition_batch_into_writers(&batch, &krefs, &mut sink)?
            };
            drop(key_cols_eval);
            self.scratch_res.free();
            if emit_unmatched_left && !bypassed.is_empty() {
                let out = build_unmatched_left_batch(
                    &batch,
                    &bypassed,
                    self.spec.join_type,
                    &self.output_schema,
                    Some(&mut self.scratch_res),
                )?;
                self.queue_sliced_batch(out)?;
                self.scratch_res.free();
            }
            drop(batch);
            self.pull_res.free();
            if !self.pending_out.is_empty() {
                self.phase = Phase::SpillPartitionLeft(st);
                return Ok(());
            }
        }

        let mut probe_files = finish_writers(&mut st.probe_writers);
        let mut tasks = Vec::new();
        let emit_unmatched_build = matches!(self.spec.join_type, JoinType::Right | JoinType::Full);
        for p in (0..NUM_JOIN_PARTITIONS).rev() {
            let Some(bf) = st.build_files[p].take() else {
                continue;
            };
            if let Some(pf) = probe_files[p].take() {
                tasks.push(PartitionTask::Join {
                    build_file: bf,
                    probe_file: pf,
                    depth: 1,
                });
            } else if emit_unmatched_build {
                tasks.push(PartitionTask::EmitUnmatchedBuild(bf));
            }
        }

        self.phase = Phase::ProcessSpillTasks(SpillTasksState {
            tasks,
            build_res: st.build_res,
        });
        Ok(())
    }

    fn repartition_spill_task(
        &mut self,
        cancel: &CancelToken,
        eval_ctx: &EvalContext,
        mut input: RepartitionInput,
        build_res: &mut Reservation,
        tasks: &mut Vec<PartitionTask>,
    ) -> Result<(), QueryError> {
        let next_depth = input.next_depth;
        let frame_budget = input.frame_budget;
        let next_seed = partition_hash_seed(next_depth);
        let mut sub_build_writers = new_writer_array();
        {
            let mut build_sink = PartitionSink {
                null_equals_null: self.spec.null_equals_null,
                drop_null_keys: false,
                seed: next_seed,
                writers: &mut sub_build_writers,
                spill: &self.ctx.spill,
                frame_budget,
                allowed_partitions: None,
                scratch_res: &mut self.scratch_res,
            };
            spill_buffered_batches(
                &mut input.buffered_batches,
                &mut input.buffered_keys,
                &self.right_key_evals,
                &mut build_sink,
                build_res,
            )?;
        }

        if let Some((batch, key_cols_opt)) = input.cur_batch {
            let key_cols_eval = match key_cols_opt {
                Some(k) => k,
                None => evaluate_owned_keys(
                    &self.right_key_evals,
                    &batch,
                    eval_ctx,
                    Some(&mut self.scratch_res),
                )?,
            };
            {
                let krefs = resolve_key_refs(&self.right_key_evals, &batch, &key_cols_eval)?;
                let mut build_sink = PartitionSink {
                    null_equals_null: self.spec.null_equals_null,
                    drop_null_keys: false,
                    seed: next_seed,
                    writers: &mut sub_build_writers,
                    spill: &self.ctx.spill,
                    frame_budget,
                    allowed_partitions: None,
                    scratch_res: &mut self.scratch_res,
                };
                let _ = partition_batch_into_writers(&batch, &krefs, &mut build_sink)?;
            }
            drop(key_cols_eval);
            drop(batch);
            self.scratch_res.free();
            self.pull_res.free();
        }

        if let Some(reader) = input.build_reader.as_mut() {
            while let Some(rem) = reader.next_batch(Some(&mut self.pull_res))? {
                self.check_cancel(cancel)?;
                if rem.is_empty() {
                    drop(rem);
                    self.pull_res.free();
                    continue;
                }
                let rem = compact_for_join(rem, &mut self.pull_res)?;
                let rem_keys = evaluate_owned_keys(
                    &self.right_key_evals,
                    &rem,
                    eval_ctx,
                    Some(&mut self.scratch_res),
                )?;
                {
                    let krefs = resolve_key_refs(&self.right_key_evals, &rem, &rem_keys)?;
                    let mut build_sink = PartitionSink {
                        null_equals_null: self.spec.null_equals_null,
                        drop_null_keys: false,
                        seed: next_seed,
                        writers: &mut sub_build_writers,
                        spill: &self.ctx.spill,
                        frame_budget,
                        allowed_partitions: None,
                        scratch_res: &mut self.scratch_res,
                    };
                    let _ = partition_batch_into_writers(&rem, &krefs, &mut build_sink)?;
                }
                drop(rem_keys);
                drop(rem);
                self.scratch_res.free();
                self.pull_res.free();
            }
        }

        drop(input.build_reader);
        drop(input.build_file);
        let mut sub_build_files = finish_writers(&mut sub_build_writers);
        let mut allowed = [false; NUM_JOIN_PARTITIONS];
        for (p, f) in sub_build_files.iter().enumerate() {
            allowed[p] = f.is_some();
        }

        let emit_unmatched_left = matches!(
            self.spec.join_type,
            JoinType::Left | JoinType::Full | JoinType::LeftAnti | JoinType::LeftAntiNullAware
        );
        let emit_unmatched_build = matches!(self.spec.join_type, JoinType::Right | JoinType::Full);

        let mut probe_reader = input
            .probe_file
            .open_reader(Arc::clone(&self.left_schema))?;
        let mut sub_probe_writers = new_writer_array();
        let mut unmatched_probe_writer: Option<SpillAppender> = None;
        while let Some(pbatch) = probe_reader.next_batch(Some(&mut self.pull_res))? {
            self.check_cancel(cancel)?;
            if pbatch.is_empty() {
                drop(pbatch);
                self.pull_res.free();
                continue;
            }
            let pbatch = compact_for_join(pbatch, &mut self.pull_res)?;
            let pkeys = evaluate_owned_keys(
                &self.left_key_evals,
                &pbatch,
                eval_ctx,
                Some(&mut self.scratch_res),
            )?;
            let bypassed = {
                let krefs = resolve_key_refs(&self.left_key_evals, &pbatch, &pkeys)?;
                let mut probe_sink = PartitionSink {
                    null_equals_null: self.spec.null_equals_null,
                    drop_null_keys: self.spec.join_type == JoinType::LeftAntiNullAware,
                    seed: next_seed,
                    writers: &mut sub_probe_writers,
                    spill: &self.ctx.spill,
                    frame_budget,
                    allowed_partitions: Some(&allowed),
                    scratch_res: &mut self.scratch_res,
                };
                partition_batch_into_writers(&pbatch, &krefs, &mut probe_sink)?
            };
            drop(pkeys);
            self.scratch_res.free();
            if emit_unmatched_left && !bypassed.is_empty() {
                let w = match &mut unmatched_probe_writer {
                    Some(w) => w,
                    slot @ None => slot.insert(self.ctx.spill.create_appender()),
                };
                write_chunked_sub_batch(
                    w,
                    &pbatch,
                    &bypassed,
                    frame_budget,
                    Some(&mut self.scratch_res),
                )?;
            }
            drop(pbatch);
            self.scratch_res.free();
            self.pull_res.free();
        }
        drop(probe_reader);
        drop(input.probe_file);
        let mut sub_probe_files = finish_writers(&mut sub_probe_writers);
        if let Some(w) = unmatched_probe_writer.take()
            && let Some(upf) = w.finish()
        {
            tasks.push(PartitionTask::EmitUnmatchedProbe(upf));
        }

        for p in (0..NUM_JOIN_PARTITIONS).rev() {
            let Some(sbf) = sub_build_files[p].take() else {
                continue;
            };
            if let Some(spf) = sub_probe_files[p].take() {
                tasks.push(PartitionTask::Join {
                    build_file: sbf,
                    probe_file: spf,
                    depth: next_depth,
                });
            } else if emit_unmatched_build {
                tasks.push(PartitionTask::EmitUnmatchedBuild(sbf));
            }
        }
        Ok(())
    }

    fn step_process_spill_tasks(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::ProcessSpillTasks(mut st) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        let eval_ctx = self.eval_ctx(cancel);
        let frame_budget = self.frame_budget();
        let emit_unmatched_build = matches!(self.spec.join_type, JoinType::Right | JoinType::Full);
        let track_matched = emit_unmatched_build;

        while let Some(task) = st.tasks.pop() {
            self.check_cancel(cancel)?;
            match task {
                PartitionTask::EmitUnmatchedBuild(bf) => {
                    let reader = bf.open_reader(Arc::clone(&self.right_schema))?;
                    self.phase = Phase::EmitUnmatchedBuildFile(EmitUnmatchedBuildFileState {
                        reader,
                        _file: bf,
                        build_res: st.build_res,
                        remaining_tasks: st.tasks,
                    });
                    return Ok(());
                }
                PartitionTask::EmitUnmatchedProbe(pf) => {
                    let reader = pf.open_reader(Arc::clone(&self.left_schema))?;
                    self.phase = Phase::EmitUnmatchedProbeFile(EmitUnmatchedProbeFileState {
                        reader,
                        _file: pf,
                        build_res: st.build_res,
                        remaining_tasks: st.tasks,
                    });
                    return Ok(());
                }
                PartitionTask::Join {
                    build_file,
                    probe_file,
                    depth,
                } => {
                    let mut reader = build_file.open_reader(Arc::clone(&self.right_schema))?;
                    let mut buffered_batches = Vec::new();
                    let mut buffered_keys = Vec::new();
                    let mut buffered_rows = 0usize;
                    let mut max_batch_bytes = 0usize;
                    let mut overflow_cur: Option<(Batch, Option<ComputedKeyCols>)> = None;

                    while let Some(batch) = reader.next_batch(Some(&mut self.pull_res))? {
                        self.check_cancel(cancel)?;
                        if batch.is_empty() {
                            drop(batch);
                            self.pull_res.free();
                            continue;
                        }
                        let batch = compact_for_join(batch, &mut self.pull_res)?;
                        max_batch_bytes = max_batch_bytes.max(batch.memory_bytes());
                        let key_cols_eval = match evaluate_owned_keys(
                            &self.right_key_evals,
                            &batch,
                            &eval_ctx,
                            Some(&mut self.scratch_res),
                        ) {
                            Ok(k) => k,
                            Err(QueryError::TooLarge) if buffered_rows > 0 => {
                                overflow_cur = Some((batch, None));
                                break;
                            }
                            Err(err) => return Err(err),
                        };
                        let needed = batch.memory_bytes().saturating_add(
                            key_cols_eval
                                .iter()
                                .filter_map(Option::as_ref)
                                .map(|c| c.memory_bytes())
                                .sum(),
                        );
                        self.scratch_res.free();
                        self.pull_res.free();

                        let headroom = if buffered_rows > 0 {
                            Self::pull_headroom(max_batch_bytes, frame_budget)
                        } else {
                            0
                        };
                        match st.build_res.try_grow(needed.saturating_add(headroom)) {
                            Ok(()) => {
                                if headroom > 0 {
                                    st.build_res.shrink(headroom);
                                }
                                buffered_rows = buffered_rows.saturating_add(batch.num_rows());
                                buffered_batches.push(batch);
                                buffered_keys.push(key_cols_eval);
                            }
                            Err(ColumnError::MemoryLimit { .. })
                                if buffered_rows > 0 || batch.num_rows() > 1 =>
                            {
                                overflow_cur = Some((batch, Some(key_cols_eval)));
                                break;
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }

                    if let Some(cur_pair) = overflow_cur {
                        if depth >= MAX_JOIN_SPILL_DEPTH {
                            return Err(QueryError::TooLarge);
                        }
                        self.repartition_spill_task(
                            cancel,
                            &eval_ctx,
                            RepartitionInput {
                                next_depth: depth + 1,
                                frame_budget,
                                buffered_batches,
                                buffered_keys,
                                cur_batch: Some(cur_pair),
                                build_reader: Some(reader),
                                build_file,
                                probe_file,
                            },
                            &mut st.build_res,
                            &mut st.tasks,
                        )?;
                        continue;
                    }

                    drop(reader);
                    if buffered_rows == 0 {
                        drop(build_file);
                        drop(probe_file);
                        continue;
                    }

                    match BuildTable::try_reserve_index(
                        buffered_rows,
                        track_matched,
                        Self::pull_headroom(max_batch_bytes, frame_budget),
                        &mut st.build_res,
                    ) {
                        Ok((_, num_buckets)) => {
                            drop(build_file);
                            let seed = table_hash_seed(depth);
                            let cfg = BuildTableConfig {
                                total_rows: buffered_rows,
                                num_buckets,
                                key_evals: &self.right_key_evals,
                                null_equals_null: self.spec.null_equals_null,
                                track_matched,
                                seed,
                            };
                            let table = BuildTable::populate_from_buffers(
                                buffered_batches,
                                buffered_keys,
                                &cfg,
                                cancel,
                            )?;
                            let probe_reader =
                                probe_file.open_reader(Arc::clone(&self.left_schema))?;
                            self.phase = Phase::ProbeInMemory(Box::new(ProbeState {
                                table,
                                source: ProbeSource::Spill {
                                    reader: probe_reader,
                                    _file: probe_file,
                                },
                                cur: None,
                                seed,
                                build_res: st.build_res,
                                remaining_tasks: Some(st.tasks),
                            }));
                            return Ok(());
                        }
                        Err(ColumnError::MemoryLimit { .. }) if buffered_rows > 0 => {
                            if depth >= MAX_JOIN_SPILL_DEPTH {
                                return Err(QueryError::TooLarge);
                            }
                            self.repartition_spill_task(
                                cancel,
                                &eval_ctx,
                                RepartitionInput {
                                    next_depth: depth + 1,
                                    frame_budget,
                                    buffered_batches,
                                    buffered_keys,
                                    cur_batch: None,
                                    build_reader: None,
                                    build_file,
                                    probe_file,
                                },
                                &mut st.build_res,
                                &mut st.tasks,
                            )?;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        }

        st.build_res.free();
        self.phase = Phase::Done;
        Ok(())
    }

    fn step_probe_in_memory(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::ProbeInMemory(mut st) = std::mem::replace(&mut self.phase, Phase::Done) else {
            return Ok(());
        };
        let eval_ctx = self.eval_ctx(cancel);
        let include_right = !matches!(
            self.spec.join_type,
            JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
        );
        let emit_unmatched_left = matches!(
            self.spec.join_type,
            JoinType::Left | JoinType::Full | JoinType::LeftAnti | JoinType::LeftAntiNullAware
        );

        loop {
            self.check_cancel(cancel)?;
            if st.cur.is_none() {
                let next_batch = match &mut st.source {
                    ProbeSource::Streams(streams) => {
                        pull_next_non_empty(streams, cancel, &mut self.pull_res)?
                    }
                    ProbeSource::Spill { reader, .. } => {
                        let mut got = None;
                        while let Some(b) = reader.next_batch(Some(&mut self.pull_res))? {
                            if b.is_empty() {
                                drop(b);
                                self.pull_res.free();
                                continue;
                            }
                            got = Some(compact_for_join(b, &mut self.pull_res)?);
                            break;
                        }
                        got
                    }
                };

                let Some(batch) = next_batch else {
                    if matches!(self.spec.join_type, JoinType::Right | JoinType::Full) {
                        self.phase = Phase::EmitUnmatchedBuild(EmitUnmatchedBuildState {
                            table: st.table,
                            next_id: 0,
                            build_res: st.build_res,
                            remaining_tasks: st.remaining_tasks,
                        });
                    } else {
                        drop(st.table);
                        st.build_res.free();
                        if let Some(tasks) = st.remaining_tasks {
                            self.phase = Phase::ProcessSpillTasks(SpillTasksState {
                                tasks,
                                build_res: st.build_res,
                            });
                        } else {
                            self.phase = Phase::Done;
                        }
                    }
                    return Ok(());
                };

                let key_cols = evaluate_owned_keys(
                    &self.left_key_evals,
                    &batch,
                    &eval_ctx,
                    Some(&mut self.pull_res),
                )?;
                let n = batch.num_rows();
                st.cur = Some(ProbeBatchState {
                    batch,
                    key_cols,
                    next_row: 0,
                    active_bucket_next: None,
                    active_hash: 0,
                    unmatched_scan_pos: 0,
                    row_matched: vec![false; n],
                    row_emitted: vec![false; n],
                    row_chain_done: vec![false; n],
                });
            }

            let Some(cur) = st.cur.as_mut() else {
                continue;
            };
            let l_len = cur.batch.num_rows();
            let l_krefs = resolve_key_refs(&self.left_key_evals, &cur.batch, &cur.key_cols)?;
            let bucket_mask = st.table.buckets.len() - 1;

            if self.spec.residual_filter.is_none() {
                let mut pairs: Vec<(u32, Option<u32>)> = Vec::with_capacity(self.batch_size);
                while cur.next_row < l_len && pairs.len() < self.batch_size {
                    let lr = cur.next_row;
                    if (lr & CANCEL_CHECK_MASK) == 0 {
                        self.check_cancel(cancel)?;
                    }
                    if cur.active_bucket_next.is_none() {
                        if !self.spec.null_equals_null && row_has_null_key(&l_krefs, lr) {
                            if emit_unmatched_left
                                && self.spec.join_type != JoinType::LeftAntiNullAware
                            {
                                pairs.push((lr as u32, None));
                            }
                            cur.next_row += 1;
                            continue;
                        }
                        let h = hash_key_row(&l_krefs, lr, st.seed);
                        let head = st.table.buckets[(h as usize) & bucket_mask];
                        if head == 0 {
                            if emit_unmatched_left {
                                pairs.push((lr as u32, None));
                            }
                            cur.next_row += 1;
                            continue;
                        }
                        cur.active_hash = h;
                        cur.active_bucket_next = Some(head);
                    }

                    let h = cur.active_hash;
                    while let Some(entry_plus_one) = cur.active_bucket_next {
                        if pairs.len() >= self.batch_size {
                            break;
                        }
                        let bid = (entry_plus_one - 1) as usize;
                        let nxt = st.table.next[bid];
                        cur.active_bucket_next = if nxt == 0 { None } else { Some(nxt) };

                        if st.table.row_hashes[bid] != h {
                            continue;
                        }
                        let (b_idx, r_idx) = st.table.row_locs[bid];
                        let r_krefs = st
                            .table
                            .key_cols_for_batch(b_idx as usize, &self.right_key_evals)?;
                        if !keys_equal(
                            &l_krefs,
                            lr,
                            &r_krefs,
                            r_idx as usize,
                            self.spec.null_equals_null,
                        )? {
                            continue;
                        }

                        cur.row_matched[lr] = true;
                        if let Some(bm) = st.table.matched.as_mut() {
                            let _ = bm.set(bid, true);
                        }
                        match self.spec.join_type {
                            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => {
                                pairs.push((lr as u32, Some(bid as u32)));
                            }
                            JoinType::LeftSemi => {
                                pairs.push((lr as u32, None));
                                cur.active_bucket_next = None;
                                break;
                            }
                            JoinType::LeftAnti | JoinType::LeftAntiNullAware => {
                                cur.active_bucket_next = None;
                                break;
                            }
                            JoinType::Cross => {}
                        }
                    }

                    if cur.active_bucket_next.is_none() {
                        if !cur.row_matched[lr] && emit_unmatched_left {
                            pairs.push((lr as u32, None));
                        }
                        cur.next_row += 1;
                    }
                }

                let batch_done = cur.next_row >= l_len;
                if !pairs.is_empty() {
                    let out = build_paired_batch(
                        &cur.batch,
                        Some(&st.table),
                        &pairs,
                        &self.output_schema,
                        include_right,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    )?;
                    self.queue_sliced_batch(out)?;
                    self.scratch_res.free();
                }
                if batch_done {
                    st.cur = None;
                    self.pull_res.free();
                }
            } else {
                // With residual filter: collect up to `batch_size` candidate key-matching pairs.
                let mut cand_pairs: Vec<(u32, Option<u32>)> = Vec::with_capacity(self.batch_size);
                while cur.next_row < l_len && cand_pairs.len() < self.batch_size {
                    let lr = cur.next_row;
                    if (lr & CANCEL_CHECK_MASK) == 0 {
                        self.check_cancel(cancel)?;
                    }
                    if matches!(
                        self.spec.join_type,
                        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftAntiNullAware
                    ) && cur.row_matched[lr]
                    {
                        cur.active_bucket_next = None;
                        cur.row_chain_done[lr] = true;
                        cur.next_row += 1;
                        continue;
                    }
                    if cur.active_bucket_next.is_none() {
                        if !self.spec.null_equals_null && row_has_null_key(&l_krefs, lr) {
                            cur.row_chain_done[lr] = true;
                            cur.next_row += 1;
                            continue;
                        }
                        let h = hash_key_row(&l_krefs, lr, st.seed);
                        let head = st.table.buckets[(h as usize) & bucket_mask];
                        if head == 0 {
                            cur.row_chain_done[lr] = true;
                            cur.next_row += 1;
                            continue;
                        }
                        cur.active_hash = h;
                        cur.active_bucket_next = Some(head);
                    }

                    let h = cur.active_hash;
                    while let Some(entry_plus_one) = cur.active_bucket_next {
                        if cand_pairs.len() >= self.batch_size {
                            break;
                        }
                        let bid = (entry_plus_one - 1) as usize;
                        let nxt = st.table.next[bid];
                        cur.active_bucket_next = if nxt == 0 { None } else { Some(nxt) };

                        if st.table.row_hashes[bid] != h {
                            continue;
                        }
                        let (b_idx, r_idx) = st.table.row_locs[bid];
                        let r_krefs = st
                            .table
                            .key_cols_for_batch(b_idx as usize, &self.right_key_evals)?;
                        if !keys_equal(
                            &l_krefs,
                            lr,
                            &r_krefs,
                            r_idx as usize,
                            self.spec.null_equals_null,
                        )? {
                            continue;
                        }
                        cand_pairs.push((lr as u32, Some(bid as u32)));
                    }

                    if cur.active_bucket_next.is_none() {
                        cur.row_chain_done[lr] = true;
                        cur.next_row += 1;
                    }
                }

                if !cand_pairs.is_empty()
                    && let Some(pred) = &self.spec.residual_filter
                {
                    let cand_batch = build_paired_batch(
                        &cur.batch,
                        Some(&st.table),
                        &cand_pairs,
                        &self.combined_schema,
                        true,
                        &eval_ctx,
                        Some(&mut self.scratch_res),
                    )?;
                    let mask =
                        eval_filter(pred, &cand_batch, &eval_ctx, Some(&mut self.scratch_res))?;
                    let mut keep_mask = Bitmap::new_zeroed(cand_pairs.len());
                    let mut semi_left = Vec::new();
                    for (idx, &(lr, br_opt)) in cand_pairs.iter().enumerate() {
                        if !mask.get(idx) {
                            continue;
                        }
                        let l_usize = lr as usize;
                        cur.row_matched[l_usize] = true;
                        if let Some(br) = br_opt
                            && let Some(bm) = st.table.matched.as_mut()
                        {
                            let _ = bm.set(br as usize, true);
                        }
                        match self.spec.join_type {
                            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => {
                                let _ = keep_mask.set(idx, true);
                            }
                            JoinType::LeftSemi => {
                                if !cur.row_emitted[l_usize] {
                                    cur.row_emitted[l_usize] = true;
                                    semi_left.push(lr);
                                }
                            }
                            JoinType::LeftAnti | JoinType::LeftAntiNullAware | JoinType::Cross => {}
                        }
                    }

                    drop(mask);
                    if include_right {
                        if !keep_mask.all_zeros() {
                            let kept = cand_batch.into_filter_mask(&keep_mask)?;
                            let compacted = kept.compact(Some(&mut self.scratch_res))?;
                            drop(kept);
                            self.queue_sliced_batch(compacted)?;
                        } else {
                            drop(cand_batch);
                        }
                        self.scratch_res.free();
                    } else if !semi_left.is_empty() {
                        drop(cand_batch);
                        self.scratch_res.free();
                        let semi_batch = build_unmatched_left_batch(
                            &cur.batch,
                            &semi_left,
                            self.spec.join_type,
                            &self.output_schema,
                            Some(&mut self.scratch_res),
                        )?;
                        self.queue_sliced_batch(semi_batch)?;
                        self.scratch_res.free();
                    } else {
                        drop(cand_batch);
                        self.scratch_res.free();
                    }
                }

                // Emit any left rows whose chains are completely done and had zero passing matches.
                let mut unmatched_left = Vec::new();
                while cur.unmatched_scan_pos < cur.next_row {
                    let lr = cur.unmatched_scan_pos;
                    cur.unmatched_scan_pos += 1;
                    if cur.row_chain_done[lr] && !cur.row_matched[lr] && !cur.row_emitted[lr] {
                        cur.row_emitted[lr] = true;
                        if emit_unmatched_left {
                            unmatched_left.push(lr as u32);
                        }
                    }
                }
                if !unmatched_left.is_empty() {
                    let unmatched_batch = build_unmatched_left_batch(
                        &cur.batch,
                        &unmatched_left,
                        self.spec.join_type,
                        &self.output_schema,
                        Some(&mut self.scratch_res),
                    )?;
                    self.queue_sliced_batch(unmatched_batch)?;
                    self.scratch_res.free();
                }

                if cur.next_row >= l_len {
                    st.cur = None;
                    self.pull_res.free();
                }
            }

            if !self.pending_out.is_empty() {
                self.phase = Phase::ProbeInMemory(st);
                return Ok(());
            }
        }
    }

    fn step_emit_unmatched_build(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::EmitUnmatchedBuild(mut st) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        let eval_ctx = self.eval_ctx(cancel);
        let total = st.table.row_locs.len();
        let mut ids = Vec::new();
        while st.next_id < total && ids.len() < self.batch_size {
            let id = st.next_id;
            st.next_id += 1;
            let was_matched = st.table.matched.as_ref().is_some_and(|bm| bm.get(id));
            if !was_matched {
                ids.push(id as u32);
            }
        }

        if !ids.is_empty() {
            let out = build_unmatched_build_table_batch(
                &st.table,
                &ids,
                self.left_schema.len(),
                &self.output_schema,
                &eval_ctx,
                Some(&mut self.scratch_res),
            )?;
            self.queue_sliced_batch(out)?;
            self.scratch_res.free();
        }

        if st.next_id < total {
            self.phase = Phase::EmitUnmatchedBuild(st);
        } else {
            drop(st.table);
            st.build_res.free();
            if let Some(tasks) = st.remaining_tasks {
                self.phase = Phase::ProcessSpillTasks(SpillTasksState {
                    tasks,
                    build_res: st.build_res,
                });
            } else {
                self.phase = Phase::Done;
            }
        }
        Ok(())
    }

    fn step_emit_unmatched_build_file(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::EmitUnmatchedBuildFile(mut st) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        while let Some(batch) = st.reader.next_batch(Some(&mut self.pull_res))? {
            self.check_cancel(cancel)?;
            if batch.is_empty() {
                drop(batch);
                self.pull_res.free();
                continue;
            }
            let batch = compact_for_join(batch, &mut self.pull_res)?;
            let indices: Vec<u32> = (0..batch.num_rows() as u32).collect();
            let out = build_unmatched_right_batch(
                &batch,
                &indices,
                self.left_schema.len(),
                &self.output_schema,
                Some(&mut self.scratch_res),
            )?;
            drop(batch);
            self.pull_res.free();
            self.queue_sliced_batch(out)?;
            self.scratch_res.free();
            self.phase = Phase::EmitUnmatchedBuildFile(st);
            return Ok(());
        }

        self.phase = Phase::ProcessSpillTasks(SpillTasksState {
            tasks: st.remaining_tasks,
            build_res: st.build_res,
        });
        Ok(())
    }

    fn step_emit_unmatched_probe_file(&mut self, cancel: &CancelToken) -> Result<(), QueryError> {
        let Phase::EmitUnmatchedProbeFile(mut st) = std::mem::replace(&mut self.phase, Phase::Done)
        else {
            return Ok(());
        };
        while let Some(batch) = st.reader.next_batch(Some(&mut self.pull_res))? {
            self.check_cancel(cancel)?;
            if batch.is_empty() {
                drop(batch);
                self.pull_res.free();
                continue;
            }
            let batch = compact_for_join(batch, &mut self.pull_res)?;
            let indices: Vec<u32> = (0..batch.num_rows() as u32).collect();
            let out = build_unmatched_left_batch(
                &batch,
                &indices,
                self.spec.join_type,
                &self.output_schema,
                Some(&mut self.scratch_res),
            )?;
            drop(batch);
            self.pull_res.free();
            self.queue_sliced_batch(out)?;
            self.scratch_res.free();
            self.phase = Phase::EmitUnmatchedProbeFile(st);
            return Ok(());
        }

        self.phase = Phase::ProcessSpillTasks(SpillTasksState {
            tasks: st.remaining_tasks,
            build_res: st.build_res,
        });
        Ok(())
    }
}

impl PartitionStream for HashJoinStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        let step_res = self.next_batch_inner(cancel, res.as_deref_mut());
        match step_res {
            Ok(Some(batch)) => {
                if let Err(err) = reconcile_res(res.as_deref_mut(), before, batch.memory_bytes()) {
                    rollback_res(res, before);
                    self.cleanup_reservations();
                    return Err(err);
                }
                Ok(Some(batch))
            }
            Ok(None) => {
                rollback_res(res, before);
                Ok(None)
            }
            Err(err) => {
                rollback_res(res, before);
                self.cleanup_reservations();
                Err(err)
            }
        }
    }
}

impl HashJoinStream {
    fn next_batch_inner(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        loop {
            self.check_cancel(cancel)?;
            if let Some(batch) = self.pop_pending(res.as_deref_mut())? {
                return Ok(Some(batch));
            }
            match &self.phase {
                Phase::Cross(_) => return self.step_cross(cancel, res),
                Phase::BuildRight(_) => self.step_build_right(cancel)?,
                Phase::PassThroughLeft(_) => self.step_pass_through_left(cancel)?,
                Phase::SpillPartitionLeft(_) => self.step_spill_partition_left(cancel)?,
                Phase::ProcessSpillTasks(_) => self.step_process_spill_tasks(cancel)?,
                Phase::ProbeInMemory(_) => self.step_probe_in_memory(cancel)?,
                Phase::EmitUnmatchedBuild(_) => self.step_emit_unmatched_build(cancel)?,
                Phase::EmitUnmatchedBuildFile(_) => self.step_emit_unmatched_build_file(cancel)?,
                Phase::EmitUnmatchedProbeFile(_) => self.step_emit_unmatched_probe_file(cancel)?,
                Phase::Done => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{read_i64, read_str};
    use crate::exec::{BatchSource, ExecMetrics, ScanSource, ScanSpec, SpillManager, WorkerPool};
    use crate::ir::BinaryOp;
    use cetra_column::{FlatColumn, FlatData, GlobalPool, Utf8Data};

    fn make_ctx(cap: usize, spill_cap: u64) -> (ExecContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(cap),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                dir.path().to_path_buf(),
                spill_cap,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 8192,
            target_partitions: 2,
            metrics: ExecMetrics::new(),
        };
        (ctx, dir)
    }

    fn col_expr(index: usize, name: &str, data_type: DataType) -> Expr {
        Expr::Column {
            index,
            name: name.to_owned(),
            data_type,
        }
    }

    fn drain_stream(
        mut stream: Box<dyn PartitionStream>,
        cancel: &CancelToken,
    ) -> Result<Vec<Batch>, QueryError> {
        let mut out = Vec::new();
        while let Some(b) = stream.next_batch(cancel, None)? {
            out.push(b);
        }
        Ok(out)
    }

    type FourI64Rows = Vec<(Option<i64>, Option<i64>, Option<i64>, Option<i64>)>;

    fn extract_four_col_rows(batches: &[Batch]) -> FourI64Rows {
        let mut rows = Vec::new();
        for b in batches {
            for r in 0..b.num_rows() {
                let a = (!b.column(0).unwrap().is_null(r))
                    .then(|| read_i64(b.column(0).unwrap(), r).unwrap());
                let b_val = (!b.column(1).unwrap().is_null(r))
                    .then(|| read_i64(b.column(1).unwrap(), r).unwrap());
                let c = (!b.column(2).unwrap().is_null(r))
                    .then(|| read_i64(b.column(2).unwrap(), r).unwrap());
                let d = (!b.column(3).unwrap().is_null(r))
                    .then(|| read_i64(b.column(3).unwrap(), r).unwrap());
                rows.push((a, b_val, c, d));
            }
        }
        rows.sort();
        rows
    }

    fn extract_two_col_rows(batches: &[Batch]) -> Vec<(Option<i64>, Option<i64>)> {
        let mut rows = Vec::new();
        for b in batches {
            for r in 0..b.num_rows() {
                let a = (!b.column(0).unwrap().is_null(r))
                    .then(|| read_i64(b.column(0).unwrap(), r).unwrap());
                let b_val = (!b.column(1).unwrap().is_null(r))
                    .then(|| read_i64(b.column(1).unwrap(), r).unwrap());
                rows.push((a, b_val));
            }
        }
        rows.sort();
        rows
    }

    fn make_two_i64_batch(
        schema: &Arc<Schema>,
        c0: Vec<Option<i64>>,
        c1: Vec<Option<i64>>,
    ) -> Batch {
        let n = c0.len();
        let make_col = |vals: Vec<Option<i64>>| {
            let mut raw = Vec::with_capacity(vals.len());
            let mut valid = Bitmap::new_ones(vals.len());
            for (i, v) in vals.into_iter().enumerate() {
                match v {
                    Some(x) => raw.push(x),
                    None => {
                        raw.push(0);
                        valid.set(i, false).unwrap();
                    }
                }
            }
            let nulls = if valid.all_ones() { None } else { Some(valid) };
            Column::Flat(FlatColumn::try_new(FlatData::I64(raw), nulls).unwrap())
        };
        Batch::try_new_all(Arc::clone(schema), vec![make_col(c0), make_col(c1)], n).unwrap()
    }

    #[test]
    fn all_join_types_null_keys_and_residual_filter() {
        let (ctx, _dir) = make_ctx(4 * 1024 * 1024, 4 * 1024 * 1024);

        let left_schema = Schema::try_new_arc(vec![
            Field::new("lk", DataType::I64, true),
            Field::new("lv", DataType::I64, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("rk", DataType::I64, true),
            Field::new("rv", DataType::I64, false),
        ])
        .unwrap();

        // Output schema nullability widening checks.
        let s_left = join_output_schema(JoinType::Left, &left_schema, &right_schema);
        assert!(s_left.fields()[0].nullable);
        assert!(!s_left.fields()[1].nullable);
        assert!(s_left.fields()[2].nullable);
        assert!(s_left.fields()[3].nullable);

        let s_right = join_output_schema(JoinType::Right, &left_schema, &right_schema);
        assert!(s_right.fields()[0].nullable);
        assert!(s_right.fields()[1].nullable);
        assert!(!s_right.fields()[3].nullable);

        let s_full = join_output_schema(JoinType::Full, &left_schema, &right_schema);
        assert!(s_full.fields().iter().all(|f| f.nullable));

        let s_semi = join_output_schema(JoinType::LeftSemi, &left_schema, &right_schema);
        assert_eq!(s_semi.as_ref(), left_schema.as_ref());

        // Left: (1, 10), (2, 20), (NULL, 30)
        let left_batch = make_two_i64_batch(
            &left_schema,
            vec![Some(1), Some(2), None],
            vec![Some(10), Some(20), Some(30)],
        );
        // Right: (1, 5), (1, 15), (3, 300), (NULL, 40)
        let right_batch = make_two_i64_batch(
            &right_schema,
            vec![Some(1), Some(1), Some(3), None],
            vec![Some(5), Some(15), Some(300), Some(40)],
        );

        let left_src =
            BatchSource::new(Arc::clone(&left_schema), vec![left_batch.clone()]).unwrap();
        let right_src = BatchSource::new(Arc::clone(&right_schema), vec![right_batch]).unwrap();

        let run = |join_type: JoinType,
                   null_equals_null: bool,
                   residual_filter: Option<Expr>|
         -> Vec<Batch> {
            let l_parts = left_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap();
            let r_parts = right_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap();
            let (left_keys, right_keys) = if join_type == JoinType::Cross {
                (vec![], vec![])
            } else {
                (
                    vec![col_expr(0, "lk", DataType::I64)],
                    vec![col_expr(0, "rk", DataType::I64)],
                )
            };
            let stream = execute_hash_join(
                l_parts,
                Arc::clone(&left_schema),
                r_parts,
                Arc::clone(&right_schema),
                HashJoinSpec {
                    join_type,
                    left_keys,
                    right_keys,
                    null_equals_null,
                    residual_filter,
                },
                &ctx,
            )
            .unwrap();
            drain_stream(stream, &ctx.eval.cancel).unwrap()
        };

        // 1. Equi-joins without residual filter, null_equals_null = false
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Inner, false, None)),
            vec![
                (Some(1), Some(10), Some(1), Some(5)),
                (Some(1), Some(10), Some(1), Some(15)),
            ]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Left, false, None)),
            vec![
                (None, Some(30), None, None),
                (Some(1), Some(10), Some(1), Some(5)),
                (Some(1), Some(10), Some(1), Some(15)),
                (Some(2), Some(20), None, None),
            ]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Right, false, None)),
            vec![
                (None, None, None, Some(40)),
                (None, None, Some(3), Some(300)),
                (Some(1), Some(10), Some(1), Some(5)),
                (Some(1), Some(10), Some(1), Some(15)),
            ]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Full, false, None)),
            vec![
                (None, None, None, Some(40)),
                (None, None, Some(3), Some(300)),
                (None, Some(30), None, None),
                (Some(1), Some(10), Some(1), Some(5)),
                (Some(1), Some(10), Some(1), Some(15)),
                (Some(2), Some(20), None, None),
            ]
        );
        // LeftSemi emits (1, 10) ONCE despite two right matches.
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftSemi, false, None)),
            vec![(Some(1), Some(10))]
        );
        // LeftAnti emits (2, 20) and (NULL, 30).
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftAnti, false, None)),
            vec![(None, Some(30)), (Some(2), Some(20))]
        );

        // 2. null_equals_null = true (NULL matches NULL)
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Inner, true, None)),
            vec![
                (None, Some(30), None, Some(40)),
                (Some(1), Some(10), Some(1), Some(5)),
                (Some(1), Some(10), Some(1), Some(15)),
            ]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftSemi, true, None)),
            vec![(None, Some(30)), (Some(1), Some(10))]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftAnti, true, None)),
            vec![(Some(2), Some(20))]
        );

        // 3. Residual filter edge cases:
        //    Case A: `rv > lv` (combined cols: lk=0, lv=1, rk=2, rv=3).
        //    Only (1, 10, 1, 15) passes; (1, 10, 1, 5) fails -> (1, 5) is unmatched on Right/Full!
        let rv_gt_lv = Expr::Binary {
            left: Box::new(col_expr(3, "rv", DataType::I64)),
            op: BinaryOp::Gt,
            right: Box::new(col_expr(1, "lv", DataType::I64)),
            data_type: DataType::Bool,
        };
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Inner, false, Some(rv_gt_lv.clone()))),
            vec![(Some(1), Some(10), Some(1), Some(15))]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Right, false, Some(rv_gt_lv.clone()))),
            vec![
                (None, None, None, Some(40)),
                (None, None, Some(1), Some(5)),
                (None, None, Some(3), Some(300)),
                (Some(1), Some(10), Some(1), Some(15)),
            ]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Full, false, Some(rv_gt_lv.clone()))),
            vec![
                (None, None, None, Some(40)),
                (None, None, Some(1), Some(5)),
                (None, None, Some(3), Some(300)),
                (None, Some(30), None, None),
                (Some(1), Some(10), Some(1), Some(15)),
                (Some(2), Some(20), None, None),
            ]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftSemi, false, Some(rv_gt_lv.clone()))),
            vec![(Some(1), Some(10))]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftAnti, false, Some(rv_gt_lv))),
            vec![(None, Some(30)), (Some(2), Some(20))]
        );

        //    Case B: `rv > 100` (all key-matching build rows for lk=1 FAIL residual_filter!).
        //    Left/Full MUST emit (1, 10, NULL, NULL); LeftSemi emits empty; LeftAnti emits (1, 10).
        let rv_gt_100 = Expr::Binary {
            left: Box::new(col_expr(3, "rv", DataType::I64)),
            op: BinaryOp::Gt,
            right: Box::new(Expr::Literal(ScalarValue::I64(100))),
            data_type: DataType::Bool,
        };
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Left, false, Some(rv_gt_100.clone()))),
            vec![
                (None, Some(30), None, None),
                (Some(1), Some(10), None, None),
                (Some(2), Some(20), None, None),
            ]
        );
        assert_eq!(
            extract_four_col_rows(&run(JoinType::Full, false, Some(rv_gt_100.clone()))),
            vec![
                (None, None, None, Some(40)),
                (None, None, Some(1), Some(5)),
                (None, None, Some(1), Some(15)),
                (None, None, Some(3), Some(300)),
                (None, Some(30), None, None),
                (Some(1), Some(10), None, None),
                (Some(2), Some(20), None, None),
            ]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftSemi, false, Some(rv_gt_100.clone()))),
            vec![]
        );
        assert_eq!(
            extract_two_col_rows(&run(JoinType::LeftAnti, false, Some(rv_gt_100))),
            vec![(None, Some(30)), (Some(1), Some(10)), (Some(2), Some(20))]
        );

        // 4. CrossJoin
        let cross_batches = run(JoinType::Cross, false, None);
        let total_cross_rows: usize = cross_batches.iter().map(Batch::num_rows).sum();
        assert_eq!(total_cross_rows, 3 * 4);
        assert_eq!(ctx.pool.reserved(), 0);
        assert_eq!(ctx.spill.spilled_bytes(), 0);

        // 5. CrossJoin under tight unspillable reservation -> QueryError::TooLarge
        let (tiny_ctx, _tiny_dir) = make_ctx(16, 1024 * 1024);
        let l_parts = left_src
            .open_partitions(&ScanSpec::default(), &tiny_ctx)
            .unwrap();
        let r_parts = right_src
            .open_partitions(&ScanSpec::default(), &tiny_ctx)
            .unwrap();
        let mut cross_stream = execute_hash_join(
            l_parts,
            Arc::clone(&left_schema),
            r_parts,
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Cross,
                left_keys: vec![],
                right_keys: vec![],
                null_equals_null: false,
                residual_filter: None,
            },
            &tiny_ctx,
        )
        .unwrap();
        let err = cross_stream
            .next_batch(&tiny_ctx.eval.cancel, None)
            .unwrap_err();
        assert!(matches!(err, QueryError::TooLarge));
        drop(cross_stream);
        assert_eq!(tiny_ctx.pool.reserved(), 0);

        // 6. F64 (-0.0 == +0.0, NaN == NaN) and Decimal128 across different scales (1.50 == 1.500)
        let fl_schema = Schema::try_new_arc(vec![
            Field::new("f", DataType::F64, true),
            Field::new(
                "d",
                DataType::Decimal128 {
                    precision: 10,
                    scale: 2,
                },
                true,
            ),
        ])
        .unwrap();
        let fr_schema = Schema::try_new_arc(vec![
            Field::new("f", DataType::F64, true),
            Field::new(
                "d",
                DataType::Decimal128 {
                    precision: 10,
                    scale: 3,
                },
                true,
            ),
        ])
        .unwrap();
        let fl_b = Batch::try_new_all(
            Arc::clone(&fl_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vec![-0.0, f64::NAN]), None).unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Decimal128 {
                            values: vec![150, 200],
                            precision: 10,
                            scale: 2,
                        },
                        None,
                    )
                    .unwrap(),
                ),
            ],
            2,
        )
        .unwrap();
        let fr_b = Batch::try_new_all(
            Arc::clone(&fr_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vec![0.0, f64::NAN]), None).unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Decimal128 {
                            values: vec![1500, 2000],
                            precision: 10,
                            scale: 3,
                        },
                        None,
                    )
                    .unwrap(),
                ),
            ],
            2,
        )
        .unwrap();
        let fl_src = BatchSource::new(Arc::clone(&fl_schema), vec![fl_b]).unwrap();
        let fr_src = BatchSource::new(Arc::clone(&fr_schema), vec![fr_b]).unwrap();
        let f_stream = execute_hash_join(
            fl_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&fl_schema),
            fr_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&fr_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![
                    col_expr(0, "f", DataType::F64),
                    col_expr(
                        1,
                        "d",
                        DataType::Decimal128 {
                            precision: 10,
                            scale: 2,
                        },
                    ),
                ],
                right_keys: vec![
                    col_expr(0, "f", DataType::F64),
                    col_expr(
                        1,
                        "d",
                        DataType::Decimal128 {
                            precision: 10,
                            scale: 3,
                        },
                    ),
                ],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        let f_out = drain_stream(f_stream, &ctx.eval.cancel).unwrap();
        let f_rows: usize = f_out.iter().map(Batch::num_rows).sum();
        assert_eq!(f_rows, 2);

        // 7. CrossJoin cancellation mid-stream frees all reservations
        let (cancel_ctx, _cancel_dir) = make_ctx(4 * 1024 * 1024, 4 * 1024 * 1024);
        let cancel_tok = CancelToken::new();
        let mut cross_cancel = execute_hash_join(
            left_src
                .open_partitions(&ScanSpec::default(), &cancel_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            right_src
                .open_partitions(&ScanSpec::default(), &cancel_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Cross,
                left_keys: vec![],
                right_keys: vec![],
                null_equals_null: false,
                residual_filter: None,
            },
            &ExecContext {
                batch_size: 2,
                ..cancel_ctx.clone()
            },
        )
        .unwrap();
        let first = cross_cancel.next_batch(&cancel_tok, None).unwrap().unwrap();
        assert_eq!(first.num_rows(), 2);
        cancel_tok.cancel();
        let err = cross_cancel.next_batch(&cancel_tok, None).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        drop(cross_cancel);
        assert_eq!(cancel_ctx.pool.reserved(), 0);

        // 8. Computed join keys (`lk + 1 = rk`) and Selection::Mask input batches + empty right
        let masked_left = left_batch
            .filter_mask(&Bitmap::from_bools(&[true, false, false]))
            .unwrap();
        let masked_l_src = BatchSource::new(Arc::clone(&left_schema), vec![masked_left]).unwrap();
        let lk_plus_1 = Expr::Binary {
            left: Box::new(col_expr(0, "lk", DataType::I64)),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(ScalarValue::I64(1))),
            data_type: DataType::I64,
        };
        let comp_stream = execute_hash_join(
            masked_l_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            right_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![lk_plus_1],
                right_keys: vec![col_expr(0, "rk", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        // lk=1 -> lk+1=2 (no match in right [1,1,3,NULL]); verify 0 rows.
        assert_eq!(
            drain_stream(comp_stream, &ctx.eval.cancel)
                .unwrap()
                .iter()
                .map(Batch::num_rows)
                .sum::<usize>(),
            0
        );

        // Empty right with LeftAnti returns all active left rows.
        let empty_r_src = BatchSource::empty(Arc::clone(&right_schema));
        let anti_empty_r = execute_hash_join(
            left_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            empty_r_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::LeftAnti,
                left_keys: vec![col_expr(0, "lk", DataType::I64)],
                right_keys: vec![col_expr(0, "rk", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        assert_eq!(
            extract_two_col_rows(&drain_stream(anti_empty_r, &ctx.eval.cancel).unwrap()),
            vec![(None, Some(30)), (Some(1), Some(10)), (Some(2), Some(20))]
        );
    }

    #[test]
    fn grace_hash_join_spills_under_tight_memory() {
        let left_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("lpayload", DataType::Utf8, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("rpayload", DataType::Utf8, false),
        ])
        .unwrap();

        let make_batches = |schema: &Arc<Schema>,
                            num_batches: usize,
                            rows_per_batch: usize,
                            key_offset: i64,
                            include_nulls: bool,
                            tag: &str|
         -> Vec<Batch> {
            let mut out = Vec::with_capacity(num_batches);
            for b in 0..num_batches {
                let mut keys = Vec::with_capacity(rows_per_batch);
                let mut valid = Bitmap::new_ones(rows_per_batch);
                let mut texts = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let g = (b * rows_per_batch + r) as i64;
                    if include_nulls && g % 17 == 0 {
                        keys.push(0);
                        valid.set(r, false).unwrap();
                    } else {
                        keys.push(key_offset + (g % 250));
                    }
                    texts.push(format!("{tag}-{g:05}-padding-payload-for-spill"));
                }
                let nulls = if valid.all_ones() { None } else { Some(valid) };
                let c0 = Column::Flat(FlatColumn::try_new(FlatData::I64(keys), nulls).unwrap());
                let c1 = Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(texts.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                );
                out.push(
                    Batch::try_new_all(Arc::clone(schema), vec![c0, c1], rows_per_batch).unwrap(),
                );
            }
            out
        };

        // ~2000 rows * ~40 bytes = ~80 KiB per side, split across 20 small batches (~4 KiB each).
        // Tight 32 KiB ScopedPool guarantees Grace spill!
        let left_batches = make_batches(&left_schema, 20, 100, 0, true, "L");
        let right_batches = make_batches(&right_schema, 20, 100, 100, true, "R");

        let left_src = BatchSource::new(Arc::clone(&left_schema), left_batches).unwrap();
        let right_src = BatchSource::new(Arc::clone(&right_schema), right_batches).unwrap();

        let (big_ctx, _big_dir) = make_ctx(16 * 1024 * 1024, 32 * 1024 * 1024);
        let (tight_ctx, _tight_dir) = make_ctx(32 * 1024, 32 * 1024 * 1024);

        let collect_sorted = |ctx: &ExecContext,
                              join_type: JoinType|
         -> Vec<(Option<i64>, String, Option<i64>, String)> {
            let l_parts = left_src.open_partitions(&ScanSpec::default(), ctx).unwrap();
            let r_parts = right_src
                .open_partitions(&ScanSpec::default(), ctx)
                .unwrap();
            let mut stream = execute_hash_join(
                l_parts,
                Arc::clone(&left_schema),
                r_parts,
                Arc::clone(&right_schema),
                HashJoinSpec {
                    join_type,
                    left_keys: vec![col_expr(0, "k", DataType::I64)],
                    right_keys: vec![col_expr(0, "k", DataType::I64)],
                    null_equals_null: false,
                    residual_filter: None,
                },
                ctx,
            )
            .unwrap();

            // Verify PartitionStream::next_batch Reservation postcondition when res is passed.
            let mut res = ctx.pool.register("caller_scan", false);
            let mut rows = Vec::new();
            while let Some(b) = stream.next_batch(&ctx.eval.cancel, Some(&mut res)).unwrap() {
                assert_eq!(res.size(), b.memory_bytes());
                let is_semi_anti = matches!(join_type, JoinType::LeftSemi | JoinType::LeftAnti);
                for r in 0..b.num_rows() {
                    let lk = (!b.column(0).unwrap().is_null(r))
                        .then(|| read_i64(b.column(0).unwrap(), r).unwrap());
                    let lp = read_str(b.column(1).unwrap(), r)
                        .unwrap_or("<NULL>")
                        .to_owned();
                    let (rk, rp) = if is_semi_anti {
                        (None, String::new())
                    } else {
                        let rk = (!b.column(2).unwrap().is_null(r))
                            .then(|| read_i64(b.column(2).unwrap(), r).unwrap());
                        let rp = read_str(b.column(3).unwrap(), r)
                            .unwrap_or("<NULL>")
                            .to_owned();
                        (rk, rp)
                    };
                    rows.push((lk, lp, rk, rp));
                }
                res.free();
            }
            assert_eq!(res.size(), 0);
            drop(res);
            drop(stream);
            assert_eq!(ctx.spill.spilled_bytes(), 0);
            assert_eq!(ctx.pool.reserved(), 0);
            rows.sort();
            rows
        };

        for join_type in [
            JoinType::Inner,
            JoinType::Left,
            JoinType::Right,
            JoinType::Full,
            JoinType::LeftSemi,
            JoinType::LeftAnti,
        ] {
            let expected = collect_sorted(&big_ctx, join_type);
            let actual = collect_sorted(&tight_ctx, join_type);
            assert_eq!(
                actual, expected,
                "Grace spill parity mismatch for {join_type:?}"
            );
        }

        // Severe skew (all rows share identical key `k = 42` > pool cap) hits depth 4 -> TooLarge
        // and cleans up all spill files and reservations.
        let skew_left = make_batches(&left_schema, 1, 10, 42, false, "SL");
        let skew_right = make_batches(&right_schema, 30, 100, 42, false, "SR");
        // Rewrite right keys to all 42.
        let skew_right: Vec<Batch> = skew_right
            .into_iter()
            .map(|b| {
                let n = b.num_rows();
                let k =
                    Column::Flat(FlatColumn::try_new(FlatData::I64(vec![42; n]), None).unwrap());
                Batch::try_new_shared(
                    Arc::clone(&right_schema),
                    vec![Arc::new(k), Arc::clone(&b.columns()[1])],
                    n,
                    Selection::All,
                )
                .unwrap()
            })
            .collect();
        let skew_l_src = BatchSource::new(Arc::clone(&left_schema), skew_left).unwrap();
        let skew_r_src = BatchSource::new(Arc::clone(&right_schema), skew_right).unwrap();
        let skew_stream = execute_hash_join(
            skew_l_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            skew_r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &tight_ctx,
        )
        .unwrap();
        let err = drain_stream(skew_stream, &tight_ctx.eval.cancel).unwrap_err();
        assert!(matches!(err, QueryError::TooLarge), "got {err:?}");
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        assert_eq!(tight_ctx.pool.reserved(), 0);

        // Depth-2 salted re-partitioning success: pick 80 distinct keys that all collide into
        // partition 0 at depth 0, with enough rows per key to overflow depth 1, then succeed at depth 2.
        let seed0 = partition_hash_seed(0);
        let mut colliding_keys = Vec::with_capacity(80);
        let mut cand: i64 = 0;
        while colliding_keys.len() < 80 {
            let kcol = Column::Flat(FlatColumn::try_new(FlatData::I64(vec![cand]), None).unwrap());
            let h = hash_key_row(&[&kcol], 0, seed0);
            if join_partition(h) == 0 {
                colliding_keys.push(cand);
            }
            cand += 1;
        }
        let mut depth2_right = Vec::new();
        for chunk in colliding_keys.chunks(4) {
            let mut ks = Vec::new();
            let mut ps = Vec::new();
            for &k in chunk {
                for rep in 0..25 {
                    ks.push(k);
                    ps.push(format!("DR-{k}-{rep}-padding-payload-for-depth2"));
                }
            }
            let n = ks.len();
            let c0 = Column::Flat(FlatColumn::try_new(FlatData::I64(ks), None).unwrap());
            let c1 = Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(ps.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            depth2_right
                .push(Batch::try_new_all(Arc::clone(&right_schema), vec![c0, c1], n).unwrap());
        }
        let d2_l_batch = {
            let n = colliding_keys.len();
            let ps: Vec<String> = colliding_keys.iter().map(|k| format!("DL-{k}")).collect();
            let c0 =
                Column::Flat(FlatColumn::try_new(FlatData::I64(colliding_keys), None).unwrap());
            let c1 = Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(ps.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            Batch::try_new_all(Arc::clone(&left_schema), vec![c0, c1], n).unwrap()
        };
        let d2_l_src = BatchSource::new(Arc::clone(&left_schema), vec![d2_l_batch]).unwrap();
        let d2_r_src = BatchSource::new(Arc::clone(&right_schema), depth2_right).unwrap();
        let d2_stream = execute_hash_join(
            d2_l_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            d2_r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &tight_ctx,
        )
        .unwrap();
        let d2_rows: usize = drain_stream(d2_stream, &tight_ctx.eval.cancel)
            .unwrap()
            .iter()
            .map(Batch::num_rows)
            .sum();
        assert_eq!(d2_rows, 80 * 25);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        assert_eq!(tight_ctx.pool.reserved(), 0);
    }

    #[test]
    fn one_to_many_probe_tight_memory_with_and_without_residual() {
        // 1-to-many join where one probe batch produces many `batch_size` output chunks,
        // with a computed left key (`k + 0`) so `cur.key_cols` stays alive in `pull_res`
        // while `scratch_res` is freed after every chunk.
        let left_schema = Schema::try_new_arc(vec![
            Field::new("lk", DataType::I64, false),
            Field::new("lv", DataType::I64, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("rk", DataType::I64, false),
            Field::new("rv", DataType::I64, false),
        ])
        .unwrap();

        let l_batch = Batch::try_new_all(
            Arc::clone(&left_schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![1, 2]), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let r_keys = vec![1i64; 100];
        let r_vals: Vec<i64> = (0..100).collect();
        let r_batch = Batch::try_new_all(
            Arc::clone(&right_schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(r_keys), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::I64(r_vals), None).unwrap()),
            ],
            100,
        )
        .unwrap();

        let l_src = BatchSource::new(Arc::clone(&left_schema), vec![l_batch]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&right_schema), vec![r_batch]).unwrap();

        let (mut tight_ctx, _dir) = make_ctx(16 * 1024, 1024 * 1024);
        tight_ctx.batch_size = 8;

        let computed_left_key = Expr::Binary {
            left: Box::new(col_expr(0, "lk", DataType::I64)),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(ScalarValue::I64(0))),
            data_type: DataType::I64,
        };

        // Without residual filter (Left join: 100 matches for lk=1 + 1 unmatched for lk=2 = 101 rows across 7+ chunks)
        let s1 = execute_hash_join(
            l_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Left,
                left_keys: vec![computed_left_key.clone()],
                right_keys: vec![col_expr(0, "rk", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &tight_ctx,
        )
        .unwrap();
        let out1 = drain_stream(s1, &tight_ctx.eval.cancel).unwrap();
        assert!(out1.len() >= 6);
        let rows1 = extract_four_col_rows(&out1);
        assert_eq!(rows1.len(), 101);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);

        // With residual filter: `rv >= 50` (50 matches for lk=1 + 1 unmatched for lk=2 = 51 rows)
        let residual = Expr::Binary {
            left: Box::new(col_expr(3, "rv", DataType::I64)),
            op: BinaryOp::GtEq,
            right: Box::new(Expr::Literal(ScalarValue::I64(50))),
            data_type: DataType::Bool,
        };
        let s2 = execute_hash_join(
            l_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Left,
                left_keys: vec![computed_left_key],
                right_keys: vec![col_expr(0, "rk", DataType::I64)],
                null_equals_null: false,
                residual_filter: Some(residual),
            },
            &tight_ctx,
        )
        .unwrap();
        let out2 = drain_stream(s2, &tight_ctx.eval.cancel).unwrap();
        let rows2 = extract_four_col_rows(&out2);
        assert_eq!(rows2.len(), 51);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
    }

    #[test]
    fn repartition_emit_unmatched_probe_cleanup_validation_and_encodings() {
        use cetra_column::{DictColumn, RleColumn};

        let left_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("p", DataType::Utf8, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("p", DataType::Utf8, false),
        ])
        .unwrap();

        // 1. Out-of-bounds referenced_columns in computed key expression is rejected.
        let (ctx, _dir) = make_ctx(1024 * 1024, 1024 * 1024);
        let oob_expr = Expr::Binary {
            left: Box::new(col_expr(99, "bad", DataType::I64)),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(ScalarValue::I64(1))),
            data_type: DataType::I64,
        };
        let err = execute_hash_join(
            vec![],
            Arc::clone(&left_schema),
            vec![],
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![oob_expr],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .err()
        .unwrap();
        assert!(matches!(err, QueryError::Internal(_)));

        // 2. Depth-2 repartition with Left/Full/LeftAnti emitting bypassed probe rows via EmitUnmatchedProbe.
        // Depth-0 spill partitions with `partition_hash_seed(0)`, and depth-1 overflow repartitions
        // with `next_depth = 2` (`partition_hash_seed(2)`).
        let seed0 = partition_hash_seed(0);
        let seed2 = partition_hash_seed(2);
        let mut build_keys = Vec::new();
        let mut unmatched_p0_keys = Vec::new();
        let mut cand: i64 = 0;
        while build_keys.len() < 40 || unmatched_p0_keys.len() < 10 {
            let kcol = Column::Flat(FlatColumn::try_new(FlatData::I64(vec![cand]), None).unwrap());
            let h0 = hash_key_row(&[&kcol], 0, seed0);
            if join_partition(h0) == 0 {
                let h2 = hash_key_row(&[&kcol], 0, seed2);
                if join_partition(h2) == 0 && build_keys.len() < 40 {
                    build_keys.push(cand);
                } else if join_partition(h2) != 0 && unmatched_p0_keys.len() < 10 {
                    unmatched_p0_keys.push(cand);
                }
            }
            cand += 1;
        }

        let mut r_batches = Vec::new();
        for chunk in build_keys.chunks(4) {
            let mut ks = Vec::new();
            let mut ps = Vec::new();
            for &k in chunk {
                for rep in 0..20 {
                    ks.push(k);
                    ps.push(format!("R-{k}-{rep}-payload-to-force-depth2-spill"));
                }
            }
            let n = ks.len();
            r_batches.push(
                Batch::try_new_all(
                    Arc::clone(&right_schema),
                    vec![
                        Column::Flat(FlatColumn::try_new(FlatData::I64(ks), None).unwrap()),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(ps.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                    ],
                    n,
                )
                .unwrap(),
            );
        }
        let mut l_ks = build_keys.clone();
        l_ks.extend(unmatched_p0_keys.iter().copied());
        let l_ps: Vec<String> = l_ks.iter().map(|k| format!("L-{k}")).collect();
        let l_n = l_ks.len();
        let l_batch = Batch::try_new_all(
            Arc::clone(&left_schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(l_ks), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(l_ps.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            l_n,
        )
        .unwrap();

        let l_src = BatchSource::new(Arc::clone(&left_schema), vec![l_batch]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&right_schema), r_batches).unwrap();
        let (tight_ctx, _tight_dir) = make_ctx(32 * 1024, 32 * 1024 * 1024);

        for jt in [JoinType::Left, JoinType::Full, JoinType::LeftAnti] {
            let expected = drain_stream(
                execute_hash_join(
                    l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                    Arc::clone(&left_schema),
                    r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                    Arc::clone(&right_schema),
                    HashJoinSpec {
                        join_type: jt,
                        left_keys: vec![col_expr(0, "k", DataType::I64)],
                        right_keys: vec![col_expr(0, "k", DataType::I64)],
                        null_equals_null: false,
                        residual_filter: None,
                    },
                    &ctx,
                )
                .unwrap(),
                &ctx.eval.cancel,
            )
            .unwrap();
            let actual = drain_stream(
                execute_hash_join(
                    l_src
                        .open_partitions(&ScanSpec::default(), &tight_ctx)
                        .unwrap(),
                    Arc::clone(&left_schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &tight_ctx)
                        .unwrap(),
                    Arc::clone(&right_schema),
                    HashJoinSpec {
                        join_type: jt,
                        left_keys: vec![col_expr(0, "k", DataType::I64)],
                        right_keys: vec![col_expr(0, "k", DataType::I64)],
                        null_equals_null: false,
                        residual_filter: None,
                    },
                    &tight_ctx,
                )
                .unwrap(),
                &tight_ctx.eval.cancel,
            )
            .unwrap();
            let exp_cnt: usize = expected.iter().map(Batch::num_rows).sum();
            let act_cnt: usize = actual.iter().map(Batch::num_rows).sum();
            assert_eq!(act_cnt, exp_cnt, "row count mismatch for {jt:?}");
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        }

        // 3. cleanup_reservations resets phase = Done immediately on Err before stream is dropped.
        let (cancel_ctx, _cancel_dir) = make_ctx(32 * 1024, 32 * 1024 * 1024);
        let cancel_tok = CancelToken::new();
        let mut stream = execute_hash_join(
            l_src
                .open_partitions(&ScanSpec::default(), &cancel_ctx)
                .unwrap(),
            Arc::clone(&left_schema),
            r_src
                .open_partitions(&ScanSpec::default(), &cancel_ctx)
                .unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Full,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &cancel_ctx,
        )
        .unwrap();
        let first = stream.next_batch(&cancel_tok, None).unwrap();
        assert!(first.is_some());
        cancel_tok.cancel();
        let err = stream.next_batch(&cancel_tok, None).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        // Even while `stream` is still alive, reservations and spill files are freed immediately!
        assert_eq!(cancel_ctx.pool.reserved(), 0);
        assert_eq!(cancel_ctx.spill.spilled_bytes(), 0);
        drop(stream);

        // 4. Explicit Dict / Rle / Const key encoding join test.
        let enc_l_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("lv", DataType::Utf8, false),
        ])
        .unwrap();
        let enc_r_schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("rc", DataType::I64, false),
        ])
        .unwrap();
        let l_dict = Column::Dict(
            DictColumn::try_new(
                FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap(),
                vec![0, 1, 0],
                Some(Bitmap::from_bools(&[true, true, false])),
            )
            .unwrap(),
        );
        let l_utf8 = Column::Flat(
            FlatColumn::try_new(
                FlatData::Utf8(Utf8Data::try_from_slices(["a", "b", "c"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let r_rle = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(FlatData::I64(vec![20, 30]), None).unwrap(),
                vec![2, 3],
            )
            .unwrap(),
        );
        let r_const = Column::try_new_const(ScalarValue::I64(99), 3).unwrap();

        let enc_l_b =
            Batch::try_new_all(Arc::clone(&enc_l_schema), vec![l_dict, l_utf8], 3).unwrap();
        let enc_r_b =
            Batch::try_new_all(Arc::clone(&enc_r_schema), vec![r_rle, r_const], 3).unwrap();
        let enc_l_src = BatchSource::new(Arc::clone(&enc_l_schema), vec![enc_l_b]).unwrap();
        let enc_r_src = BatchSource::new(Arc::clone(&enc_r_schema), vec![enc_r_b]).unwrap();

        let enc_stream = execute_hash_join(
            enc_l_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            enc_l_schema,
            enc_r_src
                .open_partitions(&ScanSpec::default(), &ctx)
                .unwrap(),
            enc_r_schema,
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        let enc_out = drain_stream(enc_stream, &ctx.eval.cancel).unwrap();
        let enc_rows: usize = enc_out.iter().map(Batch::num_rows).sum();
        // Left row 1 (k=20) matches Right rows 0, 1 (k=20) -> 2 rows, each with rc=99.
        assert_eq!(enc_rows, 2);
        for b in &enc_out {
            for r in 0..b.num_rows() {
                assert_eq!(read_i64(b.column(0).unwrap(), r), Some(20));
                assert_eq!(read_str(b.column(1).unwrap(), r), Some("b"));
                assert_eq!(read_i64(b.column(2).unwrap(), r), Some(20));
                assert_eq!(read_i64(b.column(3).unwrap(), r), Some(99));
            }
        }
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn left_anti_null_aware_semantics_and_spill() {
        let (ctx, _dir) = make_ctx(8 * 1024 * 1024, 16 * 1024 * 1024);
        let schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();

        let make_batch = |rows: &[(Option<i64>, i64)]| -> Batch {
            let ks: Vec<i64> = rows.iter().map(|(k, _)| k.unwrap_or(0)).collect();
            let k_nulls: Vec<bool> = rows.iter().map(|(k, _)| k.is_some()).collect();
            let vs: Vec<i64> = rows.iter().map(|(_, v)| *v).collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(FlatData::I64(ks), Some(Bitmap::from_bools(&k_nulls)))
                            .unwrap(),
                    ),
                    Column::Flat(FlatColumn::try_new(FlatData::I64(vs), None).unwrap()),
                ],
                rows.len(),
            )
            .unwrap()
        };

        let run_anti =
            |left_batches: Vec<Batch>, right_batches: Vec<Batch>, run_ctx: &ExecContext| {
                let l_src = BatchSource::new(Arc::clone(&schema), left_batches).unwrap();
                let r_src = BatchSource::new(Arc::clone(&schema), right_batches).unwrap();
                let stream = execute_hash_join(
                    l_src
                        .open_partitions(&ScanSpec::default(), run_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), run_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    HashJoinSpec {
                        join_type: JoinType::LeftAntiNullAware,
                        left_keys: vec![col_expr(0, "k", DataType::I64)],
                        right_keys: vec![col_expr(0, "k", DataType::I64)],
                        null_equals_null: false,
                        residual_filter: None,
                    },
                    run_ctx,
                )
                .unwrap();
                extract_two_col_rows(&drain_stream(stream, &run_ctx.eval.cancel).unwrap())
            };

        let left = make_batch(&[(Some(1), 10), (Some(2), 20), (None, 30)]);

        // 1. Empty RHS -> emits ALL LHS rows including NULL key!
        assert_eq!(
            run_anti(vec![left.clone()], vec![], &ctx),
            vec![(None, Some(30)), (Some(1), Some(10)), (Some(2), Some(20))]
        );

        // 2. RHS contains ANY NULL key -> emits 0 rows (even when non-null LHS keys don't match)!
        let right_with_null = make_batch(&[(Some(99), 1), (None, 2)]);
        assert_eq!(
            run_anti(vec![left.clone()], vec![right_with_null], &ctx),
            vec![]
        );

        // 3. Non-empty non-null RHS -> drops NULL LHS key, emits unmatched non-null LHS rows!
        let right_no_null = make_batch(&[(Some(1), 100), (Some(3), 300)]);
        assert_eq!(
            run_anti(vec![left], vec![right_no_null], &ctx),
            vec![(Some(2), Some(20))]
        );

        // 4. Spilled Grace-hash path under tight pool:
        //    (a) non-null RHS: drops LHS NULLs and unmatched non-nulls emit cleanly
        //    (b) RHS with late NULL after spilling: short-circuits to 0 rows & frees spill!
        let (tight_ctx, _tight_dir) = make_ctx(80 * 1024, 8 * 1024 * 1024);
        let big_left_rows: Vec<(Option<i64>, i64)> = (0..1200)
            .map(|i| {
                if i % 100 == 0 {
                    (None, i)
                } else {
                    (Some(i), i * 10)
                }
            })
            .collect();
        let big_right_rows: Vec<(Option<i64>, i64)> = (0..1000)
            .filter(|i| i % 2 == 0)
            .map(|i| (Some(i), i))
            .collect();
        let l_chunks: Vec<Batch> = big_left_rows.chunks(200).map(make_batch).collect();
        let r_chunks: Vec<Batch> = big_right_rows.chunks(200).map(make_batch).collect();

        let mut spilled_rows = run_anti(l_chunks.clone(), r_chunks.clone(), &tight_ctx);
        spilled_rows.sort();
        let mut expected: Vec<(Option<i64>, Option<i64>)> = (0..1200)
            .filter(|i| i % 100 != 0 && (*i >= 1000 || i % 2 != 0))
            .map(|i| (Some(i), Some(i * 10)))
            .collect();
        expected.sort();
        assert_eq!(spilled_rows, expected);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);

        // (b) Late NULL in RHS after spilling earlier non-null batches -> 0 rows!
        let mut r_with_late_null = r_chunks;
        r_with_late_null.push(make_batch(&[(None, -1)]));
        assert_eq!(run_anti(l_chunks, r_with_late_null, &tight_ctx), vec![]);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);

        // Invalid specs rejected cleanly (null_equals_null = true, multi-column keys).
        let l_src = BatchSource::empty(Arc::clone(&schema));
        let r_src = BatchSource::empty(Arc::clone(&schema));
        assert!(
            execute_hash_join(
                l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                Arc::clone(&schema),
                r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                Arc::clone(&schema),
                HashJoinSpec {
                    join_type: JoinType::LeftAntiNullAware,
                    left_keys: vec![col_expr(0, "k", DataType::I64)],
                    right_keys: vec![col_expr(0, "k", DataType::I64)],
                    null_equals_null: true,
                    residual_filter: None,
                },
                &ctx,
            )
            .is_err()
        );
        let l_src2 = BatchSource::empty(Arc::clone(&schema));
        let r_src2 = BatchSource::empty(Arc::clone(&schema));
        let multi_key_err = match execute_hash_join(
            l_src2.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            r_src2.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::LeftAntiNullAware,
                left_keys: vec![
                    col_expr(0, "k", DataType::I64),
                    col_expr(1, "v", DataType::I64),
                ],
                right_keys: vec![
                    col_expr(0, "k", DataType::I64),
                    col_expr(1, "v", DataType::I64),
                ],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        ) {
            Err(err) => err,
            Ok(_) => panic!("expected LeftAntiNullAware multi-key error"),
        };
        assert!(matches!(multi_key_err, QueryError::Failed(_)));
    }

    #[test]
    fn hash_join_canonical_interval_matches_1_day_and_24_hours() {
        use cetra_column::Interval;

        let (ctx, _dir) = make_ctx(1024 * 1024, 1024 * 1024);
        let l_schema = Schema::try_new_arc(vec![
            Field::new("iv", DataType::Interval, false),
            Field::new("lid", DataType::I64, false),
        ])
        .unwrap();
        let r_schema = Schema::try_new_arc(vec![
            Field::new("iv", DataType::Interval, false),
            Field::new("rid", DataType::I64, false),
        ])
        .unwrap();

        let l_batch = Batch::try_new_all(
            Arc::clone(&l_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Interval(vec![Interval {
                            months: 0,
                            days: 1,
                            nanos: 0,
                        }]),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10]), None).unwrap()),
            ],
            1,
        )
        .unwrap();
        let r_batch = Batch::try_new_all(
            Arc::clone(&r_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Interval(vec![Interval {
                            months: 0,
                            days: 0,
                            nanos: 24 * 3_600_000_000_000,
                        }]),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![20]), None).unwrap()),
            ],
            1,
        )
        .unwrap();

        let l_src = BatchSource::new(Arc::clone(&l_schema), vec![l_batch]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&r_schema), vec![r_batch]).unwrap();
        let mut stream = execute_hash_join(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&l_schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&r_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "iv", DataType::Interval)],
                right_keys: vec![col_expr(0, "iv", DataType::Interval)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();

        let mut pairs = Vec::new();
        while let Some(b) = stream.next_batch(&ctx.eval.cancel, None).unwrap() {
            for r in 0..b.num_rows() {
                let lid = read_i64(b.column(1).unwrap(), r).unwrap();
                let rid = read_i64(b.column(3).unwrap(), r).unwrap();
                pairs.push((lid, rid));
            }
        }
        assert_eq!(pairs, vec![(10, 20)]);
    }

    #[test]
    fn hash_join_single_oversized_right_batch_spills_instead_of_failing() {
        // Single right batch with >1 rows whose `build_res` exceeds `spill_share()` triggers
        // Grace spill when `buffered_rows == 0 && num_rows > 1`, splits across 32 partitions,
        // and joins cleanly.
        let schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, false),
            Field::new("pad", DataType::Utf8, false),
        ])
        .unwrap();

        let n = 256usize;
        let ks: Vec<i64> = (0..n as i64).collect();
        let pads: Vec<String> = (0..n).map(|i| format!("payload-{i:0>120}")).collect();
        let pad_refs: Vec<&str> = pads.iter().map(String::as_str).collect();
        let big_right = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(ks), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(pad_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let probe_ks: Vec<i64> = vec![0, 42, 127, 255, 999];
        let probe_pads = vec!["p0", "p1", "p2", "p3", "p4"];
        let left_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(probe_ks), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(probe_pads).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            5,
        )
        .unwrap();

        let right_bytes = big_right.memory_bytes();
        // Pool holds `pull_res` + `right_bytes` while reading, plus a sibling spillable
        // consumer so `build_res`'s fair spill share (~cap/2 = 0.75 * right_bytes) is strictly
        // below `right_bytes`, forcing spill on the very first right batch (`buffered_rows == 0 && num_rows > 1`).
        let cap = right_bytes + (right_bytes / 2).max(16 * 1024);
        assert!(cap / 2 < right_bytes);
        let (ctx, _dir) = make_ctx(cap, 16 * 1024 * 1024);
        let mut sibling_spillable = ctx.pool.register("sibling_spill", true);
        sibling_spillable.try_grow(8 * 1024).unwrap();

        let l_src = BatchSource::new(Arc::clone(&schema), vec![left_batch]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), vec![big_right]).unwrap();
        let stream = execute_hash_join(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        let out = drain_stream(stream, &ctx.eval.cancel).unwrap();
        drop(sibling_spillable);
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);

        let mut matched: Vec<i64> = out
            .iter()
            .flat_map(|b| {
                let c = b.column(0).unwrap();
                (0..b.num_rows()).map(move |r| read_i64(c, r).unwrap())
            })
            .collect();
        matched.sort_unstable();
        assert_eq!(matched, vec![0, 42, 127, 255]);
    }

    #[test]
    fn hash_join_eval_ctx_propagates_caller_cancel_and_cross_transfers_atomically() {
        let schema = Schema::try_new_arc(vec![Field::new("k", DataType::I64, false)]).unwrap();
        let l_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![Column::Flat(
                FlatColumn::try_new(FlatData::I64(vec![1, 2, 3, 4]), None).unwrap(),
            )],
            4,
        )
        .unwrap();
        let r_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![Column::Flat(
                FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap(),
            )],
            2,
        )
        .unwrap();

        let (mut ctx, _dir) = make_ctx(64 * 1024, 1024 * 1024);
        ctx.batch_size = 3; // Exercise slicing in queue_sliced_batch / cross chunking

        // Cross join with residual filter (`left.k + right.k > 20`)
        let pred = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(col_expr(0, "k", DataType::I64)),
                op: BinaryOp::Add,
                right: Box::new(col_expr(1, "k", DataType::I64)),
                data_type: DataType::I64,
            }),
            op: BinaryOp::Gt,
            right: Box::new(Expr::Literal(ScalarValue::I64(20))),
            data_type: DataType::Bool,
        };
        let l_src = BatchSource::new(Arc::clone(&schema), vec![l_batch.clone()]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), vec![r_batch.clone()]).unwrap();
        let mut cross_stream = execute_hash_join(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::Cross,
                left_keys: vec![],
                right_keys: vec![],
                null_equals_null: false,
                residual_filter: Some(pred),
            },
            &ctx,
        )
        .unwrap();
        let mut cr = ctx.pool.register("caller", false);
        let mut pairs = Vec::new();
        while let Some(b) = cross_stream
            .next_batch(&ctx.eval.cancel, Some(&mut cr))
            .unwrap()
        {
            assert_eq!(cr.size(), b.memory_bytes());
            for r in 0..b.num_rows() {
                pairs.push((
                    read_i64(b.column(0).unwrap(), r).unwrap(),
                    read_i64(b.column(1).unwrap(), r).unwrap(),
                ));
            }
            cr.free();
        }
        drop(cross_stream);
        assert_eq!(pairs, vec![(1, 20), (2, 20), (3, 20), (4, 20)]);
        assert_eq!(ctx.pool.reserved(), 0);

        // Verify caller-supplied cancel token propagates into `eval_ctx` even when
        // `ctx.eval.cancel` is NOT cancelled, AND partition vs table seeds are distinct.
        assert_ne!(partition_hash_seed(0), table_hash_seed(0));
        let stop_cancel = CancelToken::new();
        let l_src2 = BatchSource::new(Arc::clone(&schema), vec![l_batch]).unwrap();
        let r_src2 = BatchSource::new(Arc::clone(&schema), vec![r_batch]).unwrap();
        let mut stream2 = execute_hash_join(
            l_src2.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            r_src2.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        stop_cancel.cancel();
        let err = stream2.next_batch(&stop_cancel, None).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        assert!(!ctx.eval.cancel.is_cancelled());
        drop(stream2);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    fn drain_parallel(
        streams: Vec<Box<dyn PartitionStream>>,
        cancel: &CancelToken,
    ) -> Result<Vec<Batch>, QueryError> {
        let mut out = Vec::new();
        for s in streams {
            out.extend(drain_stream(s, cancel)?);
        }
        Ok(out)
    }

    fn extract_i64_payload_rows(batches: &[Batch]) -> Vec<(Option<i64>, String)> {
        let mut rows = Vec::new();
        for b in batches {
            let indices = b.selection().to_indices(b.raw_len()).unwrap();
            for r_u32 in indices {
                let r = r_u32 as usize;
                let k = (!b.column(0).unwrap().is_null(r))
                    .then(|| read_i64(b.column(0).unwrap(), r).unwrap());
                let p = read_str(b.column(1).unwrap(), r).unwrap().to_owned();
                rows.push((k, p));
            }
        }
        rows.sort();
        rows
    }

    fn extract_fixed16_rows(batches: &[Batch]) -> Vec<(Option<[u8; 16]>, i64)> {
        use crate::eval::read_bytes;
        let mut rows = Vec::new();
        for b in batches {
            let indices = b.selection().to_indices(b.raw_len()).unwrap();
            for r_u32 in indices {
                let r = r_u32 as usize;
                let k = (!b.column(0).unwrap().is_null(r)).then(|| {
                    let slice = read_bytes(b.column(0).unwrap(), r).unwrap();
                    <[u8; 16]>::try_from(slice).unwrap()
                });
                let v = read_i64(b.column(1).unwrap(), r).unwrap();
                rows.push((k, v));
            }
        }
        rows.sort();
        rows
    }

    fn f16(v: u8) -> [u8; 16] {
        [v; 16]
    }

    #[test]
    fn parallel_semi_anti_parity_general_and_null_aware() {
        let (ctx, _dir) = make_ctx(8 * 1024 * 1024, 8 * 1024 * 1024);
        let schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("v", DataType::Utf8, false),
        ])
        .unwrap();

        let make_i64_batch = |rows: &[(Option<i64>, &str)]| -> Batch {
            let mut ks = Vec::with_capacity(rows.len());
            let mut valid = Bitmap::new_ones(rows.len());
            let mut vs = Vec::with_capacity(rows.len());
            for (i, (k, v)) in rows.iter().enumerate() {
                match k {
                    Some(x) => ks.push(*x),
                    None => {
                        ks.push(0);
                        valid.set(i, false).unwrap();
                    }
                }
                vs.push(*v);
            }
            let nulls = if valid.all_ones() { None } else { Some(valid) };
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(FlatColumn::try_new(FlatData::I64(ks), nulls).unwrap()),
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(vs).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                rows.len(),
            )
            .unwrap()
        };

        // 3 left batches (3 partitions), including Selection::Mask and Selection::Indices.
        let lb0 = make_i64_batch(&[(Some(1), "l0"), (Some(2), "l1"), (None, "l2")]);
        let lb1 = make_i64_batch(&[(Some(3), "l3"), (Some(4), "l4"), (Some(1), "l5")])
            .filter_mask(&Bitmap::from_bools(&[true, false, true]))
            .unwrap();
        let lb2 = make_i64_batch(&[(Some(5), "l6"), (None, "l7"), (Some(2), "l8")])
            .into_with_selection(Selection::Indices(vec![0, 2, 0]))
            .unwrap();

        let l_batches = vec![lb0, lb1, lb2];
        let l_src = BatchSource::new(Arc::clone(&schema), l_batches).unwrap();

        let rb_mixed = vec![
            make_i64_batch(&[(Some(1), "r0"), (Some(5), "r1")]),
            make_i64_batch(&[(None, "r2"), (Some(99), "r3")]),
        ];
        let rb_no_null = vec![
            make_i64_batch(&[(Some(1), "r0")]),
            make_i64_batch(&[(Some(5), "r1"), (Some(99), "r2")]),
        ];
        let rb_only_null = vec![
            make_i64_batch(&[(None, "r0")]),
            make_i64_batch(&[(None, "r1")]),
        ];
        let rb_empty: Vec<Batch> = Vec::new();

        let right_cases = [rb_mixed, rb_no_null, rb_only_null, rb_empty];

        let multi_ctx = ExecContext {
            target_partitions: 3,
            ..ctx
        };

        for r_batches in &right_cases {
            let r_src = BatchSource::new(Arc::clone(&schema), r_batches.clone()).unwrap();
            for (jt, null_eq) in [
                (JoinType::LeftSemi, false),
                (JoinType::LeftSemi, true),
                (JoinType::LeftAnti, false),
                (JoinType::LeftAnti, true),
                (JoinType::LeftAntiNullAware, false),
            ] {
                let spec = HashJoinSpec {
                    join_type: jt,
                    left_keys: vec![col_expr(0, "k", DataType::I64)],
                    right_keys: vec![col_expr(0, "k", DataType::I64)],
                    null_equals_null: null_eq,
                    residual_filter: None,
                };
                let expected = extract_i64_payload_rows(
                    &drain_stream(
                        execute_hash_join(
                            l_src
                                .open_partitions(&ScanSpec::default(), &multi_ctx)
                                .unwrap(),
                            Arc::clone(&schema),
                            r_src
                                .open_partitions(&ScanSpec::default(), &multi_ctx)
                                .unwrap(),
                            Arc::clone(&schema),
                            spec.clone(),
                            &multi_ctx,
                        )
                        .unwrap(),
                        &multi_ctx.eval.cancel,
                    )
                    .unwrap(),
                );
                let par_streams = execute_hash_join_parallel(
                    l_src
                        .open_partitions(&ScanSpec::default(), &multi_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &multi_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    spec,
                    &multi_ctx,
                )
                .unwrap();
                let actual = extract_i64_payload_rows(
                    &drain_parallel(par_streams, &multi_ctx.eval.cancel).unwrap(),
                );
                assert_eq!(
                    actual, expected,
                    "parity mismatch for {jt:?} null_eq={null_eq}"
                );
                assert_eq!(multi_ctx.pool.reserved(), 0);
            }
        }
    }

    #[test]
    fn parallel_semi_anti_fixed16_fast_path_encodings_and_reservations() {
        use cetra_column::DictColumn;

        let (ctx, _dir) = make_ctx(8 * 1024 * 1024, 8 * 1024 * 1024);
        let multi_ctx = ExecContext {
            target_partitions: 4,
            ..ctx
        };
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("id", DataType::I64, false),
        ])
        .unwrap();

        // LHS batches covering:
        // 1. Flat + nulls + Selection::Mask (selective enough to trigger compaction < 25%)
        let l_flat_vals = vec![
            f16(1),
            f16(2),
            f16(3),
            f16(4),
            f16(5),
            f16(6),
            f16(7),
            f16(8),
        ];
        let l_flat_nulls = Bitmap::from_bools(&[true, false, true, true, true, true, true, true]);
        let lb_flat = Batch::try_new(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(cetra_column::FixedBytes::from(l_flat_vals)),
                        Some(l_flat_nulls),
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(FlatData::I64(vec![0, 1, 2, 3, 4, 5, 6, 7]), None).unwrap(),
                ),
            ],
            8,
            Selection::Mask(Bitmap::from_bools(&[
                true, true, true, false, true, true, true, true,
            ])),
        )
        .unwrap();

        // 2. Const non-null hit + Const Null + Selection::Indices with duplicate
        let lb_const_hit = Batch::try_new(
            Arc::clone(&schema),
            vec![
                Column::try_new_const(ScalarValue::FixedBytes16(f16(1)), 3).unwrap(),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10, 11, 12]), None).unwrap()),
            ],
            3,
            Selection::Indices(vec![0, 2, 0]),
        )
        .unwrap();
        let lb_const_null = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::try_new_const(ScalarValue::Null(DataType::FixedBytes16), 2).unwrap(),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![20, 21]), None).unwrap()),
            ],
            2,
        )
        .unwrap();

        // 3. Dict checking BOTH dict.nulls() (row 1) AND dict.values().nulls() (dict entry 1 -> row 2)
        let dict_vals = FlatColumn::try_new(
            FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                f16(1),
                f16(99),
                f16(42),
            ])),
            Some(Bitmap::from_bools(&[true, false, true])),
        )
        .unwrap();
        let l_dict = Column::Dict(
            DictColumn::try_new(
                dict_vals,
                vec![0, 2, 1, 2],
                Some(Bitmap::from_bools(&[true, false, true, true])),
            )
            .unwrap(),
        );
        let lb_dict = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                l_dict,
                Column::Flat(
                    FlatColumn::try_new(FlatData::I64(vec![30, 31, 32, 33]), None).unwrap(),
                ),
            ],
            4,
        )
        .unwrap();

        let l_src = BatchSource::new(
            Arc::clone(&schema),
            vec![lb_flat, lb_const_hit, lb_const_null, lb_dict],
        )
        .unwrap();

        // RHS covering Flat+nulls, Const, and Dict (with both code null and value null!)
        let rb_flat = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                            f16(1),
                            f16(99),
                        ])),
                        Some(Bitmap::from_bools(&[true, false])),
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![100, 101]), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let rb_const = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::try_new_const(ScalarValue::FixedBytes16(f16(42)), 2).unwrap(),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![200, 201]), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let rb_dict = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Dict(
                    DictColumn::try_new(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                                f16(7),
                                f16(88),
                            ])),
                            Some(Bitmap::from_bools(&[true, false])),
                        )
                        .unwrap(),
                        vec![0, 1, 0],
                        Some(Bitmap::from_bools(&[false, true, true])),
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(FlatData::I64(vec![300, 301, 302]), None).unwrap(),
                ),
            ],
            3,
        )
        .unwrap();

        let r_no_null_const =
            BatchSource::new(Arc::clone(&schema), vec![rb_const.clone()]).unwrap();
        let r_with_nulls =
            BatchSource::new(Arc::clone(&schema), vec![rb_flat, rb_const, rb_dict]).unwrap();

        for (r_src, label) in [
            (&r_no_null_const, "const_no_null"),
            (&r_with_nulls, "mixed_with_nulls"),
        ] {
            for jt in [
                JoinType::LeftSemi,
                JoinType::LeftAnti,
                JoinType::LeftAntiNullAware,
            ] {
                let spec = HashJoinSpec {
                    join_type: jt,
                    left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                    right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                    null_equals_null: false,
                    residual_filter: None,
                };
                let expected = extract_fixed16_rows(
                    &drain_stream(
                        execute_hash_join(
                            l_src
                                .open_partitions(&ScanSpec::default(), &multi_ctx)
                                .unwrap(),
                            Arc::clone(&schema),
                            r_src
                                .open_partitions(&ScanSpec::default(), &multi_ctx)
                                .unwrap(),
                            Arc::clone(&schema),
                            spec.clone(),
                            &multi_ctx,
                        )
                        .unwrap(),
                        &multi_ctx.eval.cancel,
                    )
                    .unwrap(),
                );
                let par_streams = execute_hash_join_parallel(
                    l_src
                        .open_partitions(&ScanSpec::default(), &multi_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &multi_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    spec,
                    &multi_ctx,
                )
                .unwrap();

                // Verify Reservation accounting with pre-existing caller bytes.
                let mut caller_res = multi_ctx.pool.register("caller_existing", false);
                caller_res.try_grow(1234).unwrap();
                let mut actual_batches = Vec::new();
                for mut s in par_streams {
                    while let Some(b) = s
                        .next_batch(&multi_ctx.eval.cancel, Some(&mut caller_res))
                        .unwrap()
                    {
                        assert_eq!(caller_res.size(), 1234 + b.memory_bytes());
                        caller_res.shrink(b.memory_bytes());
                        assert_eq!(caller_res.size(), 1234);
                        actual_batches.push(b);
                    }
                    assert_eq!(caller_res.size(), 1234);
                }
                drop(caller_res);
                assert_eq!(
                    extract_fixed16_rows(&actual_batches),
                    expected,
                    "Fixed16 parity mismatch for {jt:?} ({label})"
                );
                assert_eq!(multi_ctx.pool.reserved(), 0);
            }
        }
    }

    #[test]
    fn parallel_semi_anti_spill_fallback_preserves_cancel_and_all_rhs_rows() {
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("pad", DataType::Utf8, false),
        ])
        .unwrap();

        let make_batches = |num_batches: usize,
                            rows_per_batch: usize,
                            offset: usize|
         -> Vec<Batch> {
            let mut out = Vec::with_capacity(num_batches);
            for b in 0..num_batches {
                let mut tids = Vec::with_capacity(rows_per_batch);
                let mut pads = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let g = offset + b * rows_per_batch + r;
                    let mut bytes = [0u8; 16];
                    bytes[..8].copy_from_slice(&(g as u64).to_le_bytes());
                    tids.push(bytes);
                    pads.push(format!("pad-{g:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
                }
                out.push(
                    Batch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                                    None,
                                )
                                .unwrap(),
                            ),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Utf8(
                                        Utf8Data::try_from_slices(pads.iter().map(String::as_str))
                                            .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        rows_per_batch,
                    )
                    .unwrap(),
                );
            }
            out
        };

        // 1800 right rows across 18 batches (~90 KiB), 2000 left rows across 20 batches.
        let l_src = BatchSource::new(Arc::clone(&schema), make_batches(20, 100, 0)).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), make_batches(18, 100, 500)).unwrap();

        let (big_ctx, _big_dir) = make_ctx(16 * 1024 * 1024, 32 * 1024 * 1024);
        let big_ctx = ExecContext {
            target_partitions: 3,
            ..big_ctx
        };
        // Tight pool: 48 KiB forces spill during parallel RHS drain across 3 right partitions.
        let (tight_ctx, _tight_dir) = make_ctx(48 * 1024, 32 * 1024 * 1024);
        let tight_ctx = ExecContext {
            target_partitions: 3,
            ..tight_ctx
        };

        for jt in [
            JoinType::LeftSemi,
            JoinType::LeftAnti,
            JoinType::LeftAntiNullAware,
        ] {
            let spec = HashJoinSpec {
                join_type: jt,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            };
            let expected = {
                let s = execute_hash_join(
                    l_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    spec.clone(),
                    &big_ctx,
                )
                .unwrap();
                let mut rows = Vec::new();
                for b in drain_stream(s, &big_ctx.eval.cancel).unwrap() {
                    for r in 0..b.num_rows() {
                        rows.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                    }
                }
                rows.sort();
                rows
            };

            let par_streams = execute_hash_join_parallel(
                l_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                r_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                spec,
                &tight_ctx,
            )
            .unwrap();
            assert!(
                !tight_ctx.eval.cancel.is_cancelled(),
                "spill fallback must NEVER poison ctx.eval.cancel"
            );

            let mut actual = Vec::new();
            for b in drain_parallel(par_streams, &tight_ctx.eval.cancel).unwrap() {
                for r in 0..b.num_rows() {
                    actual.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                }
            }
            actual.sort();
            assert_eq!(
                actual, expected,
                "spill fallback parity mismatch for {jt:?}"
            );
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        }
    }

    #[test]
    fn parallel_semi_anti_cancellation_and_shared_probe_table_api() {
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let make_b = |rows: &[([u8; 16], i64)]| -> Batch {
            let tids: Vec<[u8; 16]> = rows.iter().map(|(k, _)| *k).collect();
            let vs: Vec<i64> = rows.iter().map(|(_, v)| *v).collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(FlatColumn::try_new(FlatData::I64(vs), None).unwrap()),
                ],
                rows.len(),
            )
            .unwrap()
        };

        let l_src = BatchSource::new(
            Arc::clone(&schema),
            vec![
                make_b(&[(f16(1), 10), (f16(2), 20)]),
                make_b(&[(f16(3), 30), (f16(1), 40)]),
            ],
        )
        .unwrap();
        let r_src = BatchSource::new(
            Arc::clone(&schema),
            vec![make_b(&[(f16(1), 1)]), make_b(&[(f16(3), 2)])],
        )
        .unwrap();

        // 1. Pre-cancelled ctx.eval.cancel during RHS drain -> Err(Cancelled).
        let (c_ctx, _c_dir) = make_ctx(1024 * 1024, 1024 * 1024);
        let c_ctx = ExecContext {
            target_partitions: 2,
            ..c_ctx
        };
        c_ctx.eval.cancel.cancel();
        let err = execute_hash_join_parallel(
            l_src.open_partitions(&ScanSpec::default(), &c_ctx).unwrap(),
            Arc::clone(&schema),
            r_src.open_partitions(&ScanSpec::default(), &c_ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::LeftSemi,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            },
            &c_ctx,
        )
        .err()
        .unwrap();
        assert!(matches!(err, QueryError::Cancelled));
        assert_eq!(c_ctx.pool.reserved(), 0);

        // 2. Per-stream stop_cancel during probe does not poison ctx.eval.cancel.
        let (ctx, _dir) = make_ctx(4 * 1024 * 1024, 4 * 1024 * 1024);
        let ctx = ExecContext {
            target_partitions: 2,
            ..ctx
        };
        let streams = execute_hash_join_parallel(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&schema),
            HashJoinSpec {
                join_type: JoinType::LeftAnti,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        let stop = CancelToken::new();
        stop.cancel();
        let err = drain_parallel(streams, &stop).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        assert!(!ctx.eval.cancel.is_cancelled());
        assert_eq!(ctx.pool.reserved(), 0);

        // 3. try_build_semi_anti_probe_table + probe_semi_anti_streams:
        //    Empty, AlwaysEmpty, Ready, TooLargeForMemory.
        let empty_r = BatchSource::empty(Arc::clone(&schema));
        let key_tid = [col_expr(0, "tid", DataType::FixedBytes16)];
        assert!(matches!(
            try_build_semi_anti_probe_table(
                empty_r.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                &schema,
                &key_tid,
                JoinType::LeftAnti,
                false,
                &ctx,
            )
            .unwrap(),
            ProbeTableBuildOutcome::Empty
        ));

        let null_r_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::try_new_const(ScalarValue::Null(DataType::FixedBytes16), 1).unwrap(),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![1]), None).unwrap()),
            ],
            1,
        )
        .unwrap();
        let null_r = BatchSource::new(Arc::clone(&schema), vec![null_r_batch]).unwrap();
        assert!(matches!(
            try_build_semi_anti_probe_table(
                null_r.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                &schema,
                &key_tid,
                JoinType::LeftAntiNullAware,
                false,
                &ctx,
            )
            .unwrap(),
            ProbeTableBuildOutcome::AlwaysEmpty
        ));

        let ProbeTableBuildOutcome::Ready(tbl) = try_build_semi_anti_probe_table(
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            &schema,
            &key_tid,
            JoinType::LeftAnti,
            false,
            &ctx,
        )
        .unwrap() else {
            panic!("expected Ready probe table");
        };
        assert!(ctx.pool.reserved() > 0);
        let probed = probe_semi_anti_streams(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            &schema,
            &key_tid,
            &tbl,
            &ctx,
        )
        .unwrap();
        let kept = extract_fixed16_rows(&drain_parallel(probed, &ctx.eval.cancel).unwrap());
        assert_eq!(kept, vec![(Some(f16(2)), 20)]);
        drop(tbl);
        assert_eq!(ctx.pool.reserved(), 0);

        // TooLargeForMemory on tiny pool without poisoning ctx.eval.cancel.
        let (tiny_ctx, _t_dir) = make_ctx(64, 1024 * 1024);
        let big_r = make_b(&(0..20).map(|i| (f16(i), i64::from(i))).collect::<Vec<_>>());
        let big_r_src = BatchSource::new(Arc::clone(&schema), vec![big_r]).unwrap();
        assert!(matches!(
            try_build_semi_anti_probe_table(
                big_r_src
                    .open_partitions(&ScanSpec::default(), &tiny_ctx)
                    .unwrap(),
                &schema,
                &key_tid,
                JoinType::LeftAnti,
                false,
                &tiny_ctx,
            )
            .unwrap(),
            ProbeTableBuildOutcome::TooLargeForMemory
        ));
        assert!(!tiny_ctx.eval.cancel.is_cancelled());
        assert_eq!(tiny_ctx.pool.reserved(), 0);
    }

    #[test]
    fn parallel_semi_anti_8_right_partitions_with_sibling_spillable_stays_in_memory() {
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let make_b = |rows: &[([u8; 16], i64)]| -> Batch {
            let tids: Vec<[u8; 16]> = rows.iter().map(|(k, _)| *k).collect();
            let vs: Vec<i64> = rows.iter().map(|(_, v)| *v).collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(FlatColumn::try_new(FlatData::I64(vs), None).unwrap()),
                ],
                rows.len(),
            )
            .unwrap()
        };

        // 16 RHS batches across 8 partitions (2 batches per partition) + 4 LHS partitions.
        let r_batches: Vec<Batch> = (0..16_u8)
            .map(|i| make_b(&[(f16(i), i64::from(i)), (f16(i + 100), i64::from(i + 100))]))
            .collect();
        let l_batches: Vec<Batch> = (0..4_u8)
            .map(|p| {
                make_b(&[
                    (f16(p * 4), 10 + i64::from(p)),
                    (f16(200 + p), 20 + i64::from(p)),
                ])
            })
            .collect();
        let l_src = BatchSource::new(Arc::clone(&schema), l_batches).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), r_batches).unwrap();

        let (ctx, _dir) = make_ctx(32 * 1024 * 1024, 32 * 1024 * 1024);
        let ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(8).unwrap()),
            target_partitions: 8,
            ..ctx
        };
        let sibling_res = ctx.pool.register("sibling_spillable", true);

        let key_tid = [col_expr(0, "tid", DataType::FixedBytes16)];
        let mut semi_expected = Vec::new();
        for jt in [
            JoinType::LeftSemi,
            JoinType::LeftAnti,
            JoinType::LeftAntiNullAware,
        ] {
            let spec = HashJoinSpec {
                join_type: jt,
                left_keys: key_tid.to_vec(),
                right_keys: key_tid.to_vec(),
                null_equals_null: false,
                residual_filter: None,
            };
            let expected = extract_fixed16_rows(
                &drain_stream(
                    execute_hash_join(
                        l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                        Arc::clone(&schema),
                        r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                        Arc::clone(&schema),
                        spec.clone(),
                        &ctx,
                    )
                    .unwrap(),
                    &ctx.eval.cancel,
                )
                .unwrap(),
            );
            if jt == JoinType::LeftSemi {
                semi_expected = expected.clone();
            }

            let l_streams = l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
            let r_streams = r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
            assert_eq!(l_streams.len(), 4);
            assert_eq!(r_streams.len(), 8);

            let par_streams = execute_hash_join_parallel(
                l_streams,
                Arc::clone(&schema),
                r_streams,
                Arc::clone(&schema),
                spec,
                &ctx,
            )
            .unwrap();
            assert_eq!(
                par_streams.len(),
                4,
                "8 RHS partitions with sibling spillable must stay in memory for {jt:?}"
            );
            let actual =
                extract_fixed16_rows(&drain_parallel(par_streams, &ctx.eval.cancel).unwrap());
            assert_eq!(actual, expected);
            assert_eq!(ctx.spill.spilled_bytes(), 0);
        }

        let r_streams = r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
        assert_eq!(r_streams.len(), 8);
        let ProbeTableBuildOutcome::Ready(tbl) = try_build_semi_anti_probe_table(
            r_streams,
            &schema,
            &key_tid,
            JoinType::LeftSemi,
            false,
            &ctx,
        )
        .unwrap() else {
            panic!("expected Ready probe table with 8 RHS partitions and sibling spillable");
        };
        let probed = probe_semi_anti_streams(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            &schema,
            &key_tid,
            &tbl,
            &ctx,
        )
        .unwrap();
        assert_eq!(
            extract_fixed16_rows(&drain_parallel(probed, &ctx.eval.cancel).unwrap()),
            semi_expected
        );
        drop(tbl);
        drop(sibling_res);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn parallel_semi_anti_tight_64k_pool_4_right_partitions_spills_cleanly() {
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("pad", DataType::Utf8, false),
        ])
        .unwrap();

        let make_batches = |num_batches: usize,
                            rows_per_batch: usize,
                            offset: usize|
         -> Vec<Batch> {
            let mut out = Vec::with_capacity(num_batches);
            for b in 0..num_batches {
                let mut tids = Vec::with_capacity(rows_per_batch);
                let mut pads = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let g = offset + b * rows_per_batch + r;
                    let mut bytes = [0u8; 16];
                    bytes[..8].copy_from_slice(&(g as u64).to_le_bytes());
                    tids.push(bytes);
                    pads.push(format!(
                        "pad-{g:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                    ));
                }
                out.push(
                    Batch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                                    None,
                                )
                                .unwrap(),
                            ),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Utf8(
                                        Utf8Data::try_from_slices(pads.iter().map(String::as_str))
                                            .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        rows_per_batch,
                    )
                    .unwrap(),
                );
            }
            out
        };

        // 4 RHS batches of 300 rows (~21 KiB each): 4 concurrent pulls (~84 KiB) would exceed
        // the 64 KiB pool, while sequential drain + spill fallback completes cleanly.
        let l_src = BatchSource::new(Arc::clone(&schema), make_batches(4, 100, 0)).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), make_batches(4, 300, 150)).unwrap();

        let (big_ctx, _big_dir) = make_ctx(16 * 1024 * 1024, 32 * 1024 * 1024);
        let big_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            target_partitions: 4,
            ..big_ctx
        };
        let (tight_ctx, _tight_dir) = make_ctx(64 * 1024, 32 * 1024 * 1024);
        let tight_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            target_partitions: 4,
            ..tight_ctx
        };

        for jt in [
            JoinType::LeftSemi,
            JoinType::LeftAnti,
            JoinType::LeftAntiNullAware,
        ] {
            let spec = HashJoinSpec {
                join_type: jt,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            };
            let expected = {
                let s = execute_hash_join(
                    l_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    spec.clone(),
                    &big_ctx,
                )
                .unwrap();
                let mut rows = Vec::new();
                for b in drain_stream(s, &big_ctx.eval.cancel).unwrap() {
                    for r in 0..b.num_rows() {
                        rows.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                    }
                }
                rows.sort();
                rows
            };

            let r_streams = r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap();
            assert_eq!(r_streams.len(), 4);
            let par_streams = execute_hash_join_parallel(
                l_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                r_streams,
                Arc::clone(&schema),
                spec,
                &tight_ctx,
            )
            .unwrap();
            assert_eq!(par_streams.len(), 1);
            assert!(!tight_ctx.eval.cancel.is_cancelled());

            let mut actual = Vec::new();
            for b in drain_parallel(par_streams, &tight_ctx.eval.cancel).unwrap() {
                for r in 0..b.num_rows() {
                    actual.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                }
            }
            actual.sort();
            assert_eq!(
                actual, expected,
                "64 KiB tight pool parity mismatch for {jt:?}"
            );
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        }
    }

    #[test]
    fn parallel_semi_join_does_not_spill_when_lazy_rhs_registers_spillable_consumers() {
        struct LazySpillableStream {
            pool: Arc<cetra_column::ScopedPool>,
            lazy_res: Option<Reservation>,
            batches: VecDeque<Batch>,
        }

        impl PartitionStream for LazySpillableStream {
            fn next_batch(
                &mut self,
                cancel: &CancelToken,
                res: Option<&mut Reservation>,
            ) -> Result<Option<Batch>, QueryError> {
                if cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                if self.lazy_res.is_none() {
                    self.lazy_res = Some(self.pool.register("lazy_partition_sort", true));
                }
                let Some(batch) = self.batches.pop_front() else {
                    return Ok(None);
                };
                if let Some(r) = res {
                    r.try_grow(batch.memory_bytes())?;
                }
                Ok(Some(batch))
            }
        }

        let f16_u64 = |v: u64| -> [u8; 16] {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&v.to_le_bytes());
            b
        };

        let left_schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let right_schema =
            Schema::try_new_arc(vec![Field::new("tid", DataType::FixedBytes16, true)]).unwrap();

        // 20 RHS batches of 1,000 FixedBytes16 rows (~320 KiB total) across 8 RHS streams.
        let mut rhs_all_batches: Vec<Batch> = Vec::with_capacity(20);
        for b_idx in 0..20_u64 {
            let start = b_idx * 1_000;
            let tids: Vec<[u8; 16]> = (start..start + 1_000).map(f16_u64).collect();
            rhs_all_batches.push(
                Batch::try_new_all(
                    Arc::clone(&right_schema),
                    vec![Column::Flat(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                            None,
                        )
                        .unwrap(),
                    )],
                    1_000,
                )
                .unwrap(),
            );
        }

        // 8 left partitions with matching and non-matching keys.
        let mut left_batches = Vec::with_capacity(8);
        let mut expected_rows = Vec::new();
        for p in 0..8_u64 {
            let k_match_a = p * 2_000 + 42;
            let k_match_b = 19_000 + p * 100;
            let k_miss = 100_000 + p;
            let v_a = (p as i64) * 10 + 1;
            let v_b = (p as i64) * 10 + 2;
            let v_m = (p as i64) * 10 + 3;
            expected_rows.push((Some(f16_u64(k_match_a)), v_a));
            expected_rows.push((Some(f16_u64(k_match_b)), v_b));
            left_batches.push(
                Batch::try_new_all(
                    Arc::clone(&left_schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                                    f16_u64(k_match_a),
                                    f16_u64(k_miss),
                                    f16_u64(k_match_b),
                                ])),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(FlatData::I64(vec![v_a, v_m, v_b]), None).unwrap(),
                        ),
                    ],
                    3,
                )
                .unwrap(),
            );
        }
        expected_rows.sort();

        let (ctx, dir) = make_ctx(64 * 1024 * 1024, 64 * 1024 * 1024);
        let ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(8).unwrap()),
            target_partitions: 8,
            ..ctx
        };

        let l_src = BatchSource::new(Arc::clone(&left_schema), left_batches).unwrap();
        let l_streams = l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
        let left_len = l_streams.len();
        assert_eq!(left_len, 8);

        let mut rhs_iter = rhs_all_batches.into_iter();
        let mut r_streams: Vec<Box<dyn PartitionStream>> = Vec::with_capacity(8);
        for idx in 0..8 {
            let count = if idx < 4 { 3 } else { 2 };
            let batches: VecDeque<Batch> = rhs_iter.by_ref().take(count).collect();
            r_streams.push(Box::new(LazySpillableStream {
                pool: Arc::clone(&ctx.pool),
                lazy_res: None,
                batches,
            }));
        }
        assert!(rhs_iter.next().is_none());

        let par_streams = execute_hash_join_parallel(
            l_streams,
            Arc::clone(&left_schema),
            r_streams,
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::LeftSemi,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();

        assert_eq!(
            par_streams.len(),
            left_len,
            "lazy spillable consumers on 64 MiB pool must NOT cause spurious spill fallback"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(ctx.spill.spilled_bytes(), 0);

        let actual = extract_fixed16_rows(&drain_parallel(par_streams, &ctx.eval.cancel).unwrap());
        assert_eq!(actual, expected_rows);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn parallel_semi_join_still_spills_under_genuinely_tight_pool() {
        let schema = Schema::try_new_arc(vec![
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("pad", DataType::Utf8, false),
        ])
        .unwrap();

        let make_batches = |num_batches: usize,
                            rows_per_batch: usize,
                            offset: usize|
         -> Vec<Batch> {
            let mut out = Vec::with_capacity(num_batches);
            for b in 0..num_batches {
                let mut tids = Vec::with_capacity(rows_per_batch);
                let mut pads = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let g = offset + b * rows_per_batch + r;
                    let mut bytes = [0u8; 16];
                    bytes[..8].copy_from_slice(&(g as u64).to_le_bytes());
                    tids.push(bytes);
                    pads.push(format!(
                        "pad-{g:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                    ));
                }
                out.push(
                    Batch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                                    None,
                                )
                                .unwrap(),
                            ),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Utf8(
                                        Utf8Data::try_from_slices(pads.iter().map(String::as_str))
                                            .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        rows_per_batch,
                    )
                    .unwrap(),
                );
            }
            out
        };

        // 1 MiB tight pool with 2 partitions: live_share / 4 = 256 KiB.
        // Each RHS batch of 4,000 rows is ~320 KiB (> live_share / 4), so 4 RHS batches
        // (~1.28 MiB) must trigger spill cleanly without returning QueryError::TooLarge.
        let pool_cap = 1024 * 1024;
        let r_batches = make_batches(4, 4_000, 200);
        assert!(
            r_batches[0].memory_bytes() > pool_cap / 4,
            "test precondition: batch_bytes ({}) must exceed live_share / 4 ({})",
            r_batches[0].memory_bytes(),
            pool_cap / 4
        );
        let l_src = BatchSource::new(Arc::clone(&schema), make_batches(4, 200, 0)).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), r_batches).unwrap();

        let (big_ctx, _big_dir) = make_ctx(16 * 1024 * 1024, 32 * 1024 * 1024);
        let big_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            target_partitions: 2,
            ..big_ctx
        };
        let (tight_ctx, _tight_dir) = make_ctx(pool_cap, 32 * 1024 * 1024);
        let tight_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            target_partitions: 2,
            ..tight_ctx
        };

        for jt in [
            JoinType::LeftSemi,
            JoinType::LeftAnti,
            JoinType::LeftAntiNullAware,
        ] {
            let spec = HashJoinSpec {
                join_type: jt,
                left_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                right_keys: vec![col_expr(0, "tid", DataType::FixedBytes16)],
                null_equals_null: false,
                residual_filter: None,
            };
            let expected = {
                let s = execute_hash_join(
                    l_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    r_src
                        .open_partitions(&ScanSpec::default(), &big_ctx)
                        .unwrap(),
                    Arc::clone(&schema),
                    spec.clone(),
                    &big_ctx,
                )
                .unwrap();
                let mut rows = Vec::new();
                for b in drain_stream(s, &big_ctx.eval.cancel).unwrap() {
                    for r in 0..b.num_rows() {
                        rows.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                    }
                }
                rows.sort();
                rows
            };

            let r_streams = r_src
                .open_partitions(&ScanSpec::default(), &tight_ctx)
                .unwrap();
            assert_eq!(r_streams.len(), 2);
            let par_streams = execute_hash_join_parallel(
                l_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                r_streams,
                Arc::clone(&schema),
                spec,
                &tight_ctx,
            )
            .unwrap();
            assert_eq!(par_streams.len(), 1);
            assert!(!tight_ctx.eval.cancel.is_cancelled());

            let mut actual = Vec::new();
            for b in drain_parallel(par_streams, &tight_ctx.eval.cancel).unwrap() {
                for r in 0..b.num_rows() {
                    actual.push(read_str(b.column(1).unwrap(), r).unwrap().to_owned());
                }
            }
            actual.sort();
            assert_eq!(
                actual, expected,
                "large-batch tight pool spill parity mismatch for {jt:?}"
            );
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        }
    }

    fn make_utf8_i64_batch(
        schema: &Arc<Schema>,
        keys: &[Option<&str>],
        vals: &[i64],
        selection: Selection,
    ) -> Batch {
        let mut raw_keys = Vec::with_capacity(keys.len());
        let mut valid = Bitmap::new_ones(keys.len());
        for (i, k) in keys.iter().enumerate() {
            match k {
                Some(s) => raw_keys.push(*s),
                None => {
                    raw_keys.push("");
                    valid.set(i, false).unwrap();
                }
            }
        }
        let nulls = if valid.all_ones() { None } else { Some(valid) };
        Batch::try_new(
            Arc::clone(schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(raw_keys).unwrap()),
                        nulls,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vals.to_vec()), None).unwrap()),
            ],
            keys.len(),
            selection,
        )
        .unwrap()
    }

    type Utf8I64PairRow = (Option<String>, i64, Option<String>, Option<i64>);

    fn extract_utf8_i64_pair_rows(batches: &[Batch]) -> Vec<Utf8I64PairRow> {
        let mut rows = Vec::new();
        for b in batches {
            let indices = b.selection().to_indices(b.raw_len()).unwrap();
            for r_u32 in indices {
                let r = r_u32 as usize;
                let lk = (!b.column(0).unwrap().is_null(r))
                    .then(|| read_str(b.column(0).unwrap(), r).unwrap().to_owned());
                let lv = read_i64(b.column(1).unwrap(), r).unwrap();
                let rk = (!b.column(2).unwrap().is_null(r))
                    .then(|| read_str(b.column(2).unwrap(), r).unwrap().to_owned());
                let rv = (!b.column(3).unwrap().is_null(r))
                    .then(|| read_i64(b.column(3).unwrap(), r).unwrap());
                rows.push((lk, lv, rk, rv));
            }
        }
        rows.sort();
        rows
    }

    #[test]
    fn parallel_inner_and_left_join_match_single_stream_with_and_without_residual() {
        let left_schema = Schema::try_new_arc(vec![
            Field::new("lk", DataType::Utf8, true),
            Field::new("lv", DataType::I64, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("rk", DataType::Utf8, true),
            Field::new("rv", DataType::I64, false),
        ])
        .unwrap();

        // 3 left partitions including Selection::All, Selection::Mask, and Selection::Indices.
        let lb0 = make_utf8_i64_batch(
            &left_schema,
            &[Some("k1"), None, Some("miss"), Some("dup")],
            &[10, 20, 30, 40],
            Selection::All,
        );
        let lb1 = make_utf8_i64_batch(
            &left_schema,
            &[Some("skip"), Some("k2"), Some("dup"), None, Some("k1")],
            &[999, 50, 60, 70, 80],
            Selection::Mask(Bitmap::from_bools(&[false, true, true, true, true])),
        );
        let lb2 = make_utf8_i64_batch(
            &left_schema,
            &[Some("miss2"), Some("k1"), Some("k3"), Some("dup")],
            &[90, 100, 110, 120],
            Selection::Indices(vec![3, 1, 0, 1]),
        );

        // 2 right partitions with duplicates, NULL keys, and unmatched rows.
        let rb0 = make_utf8_i64_batch(
            &right_schema,
            &[Some("k1"), Some("dup"), None, Some("only_rhs")],
            &[50, 45, 500, 600],
            Selection::All,
        );
        let rb1 = make_utf8_i64_batch(
            &right_schema,
            &[Some("dup"), Some("k2"), Some("k1"), None],
            &[150, 25, 120, 700],
            Selection::All,
        );

        let l_src = BatchSource::new(Arc::clone(&left_schema), vec![lb0, lb1, lb2]).unwrap();
        let r_src = BatchSource::new(Arc::clone(&right_schema), vec![rb0, rb1]).unwrap();

        let (base_ctx, _dir) = make_ctx(8 * 1024 * 1024, 8 * 1024 * 1024);
        let residual = Expr::Binary {
            left: Box::new(col_expr(1, "lv", DataType::I64)),
            op: BinaryOp::Lt,
            right: Box::new(col_expr(3, "rv", DataType::I64)),
            data_type: DataType::Bool,
        };

        for batch_size in [2usize, 8192usize] {
            let ctx = ExecContext {
                target_partitions: 3,
                batch_size,
                ..base_ctx.clone()
            };
            for jt in [JoinType::Inner, JoinType::Left] {
                let expected_schema = join_output_schema(jt, &left_schema, &right_schema);
                for null_equals_null in [false, true] {
                    for res_filter in [None, Some(residual.clone())] {
                        let spec = HashJoinSpec {
                            join_type: jt,
                            left_keys: vec![col_expr(0, "lk", DataType::Utf8)],
                            right_keys: vec![col_expr(0, "rk", DataType::Utf8)],
                            null_equals_null,
                            residual_filter: res_filter,
                        };
                        let expected = extract_utf8_i64_pair_rows(
                            &drain_stream(
                                execute_hash_join(
                                    l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                                    Arc::clone(&left_schema),
                                    r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                                    Arc::clone(&right_schema),
                                    spec.clone(),
                                    &ctx,
                                )
                                .unwrap(),
                                &ctx.eval.cancel,
                            )
                            .unwrap(),
                        );

                        let l_streams = l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
                        let left_len = l_streams.len();
                        assert_eq!(left_len, 3);
                        let par_streams = execute_hash_join_parallel(
                            l_streams,
                            Arc::clone(&left_schema),
                            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                            Arc::clone(&right_schema),
                            spec,
                            &ctx,
                        )
                        .unwrap();
                        assert_eq!(par_streams.len(), left_len);

                        let mut caller_res = ctx.pool.register("caller_inner_left", false);
                        caller_res.try_grow(512).unwrap();
                        let mut out_batches = Vec::new();
                        for mut s in par_streams {
                            while let Some(b) = s
                                .next_batch(&ctx.eval.cancel, Some(&mut caller_res))
                                .unwrap()
                            {
                                assert_eq!(b.schema().as_ref(), expected_schema.as_ref());
                                assert!(b.num_rows() <= batch_size);
                                assert_eq!(caller_res.size(), 512 + b.memory_bytes());
                                caller_res.shrink(b.memory_bytes());
                                out_batches.push(b);
                            }
                            assert_eq!(caller_res.size(), 512);
                        }
                        drop(caller_res);

                        let actual = extract_utf8_i64_pair_rows(&out_batches);
                        assert_eq!(
                            actual, expected,
                            "parity mismatch for {jt:?} null_eq={null_equals_null} batch_size={batch_size}"
                        );
                        assert_eq!(ctx.pool.reserved(), 0);
                        assert_eq!(ctx.spill.spilled_bytes(), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn parallel_left_join_empty_right_pads_nulls_across_all_partitions() {
        let left_schema = Schema::try_new_arc(vec![
            Field::new("lk", DataType::Utf8, true),
            Field::new("lv", DataType::I64, false),
        ])
        .unwrap();
        let right_schema = Schema::try_new_arc(vec![
            Field::new("rk", DataType::Utf8, false),
            Field::new("rv", DataType::I64, false),
        ])
        .unwrap();

        let lb0 = make_utf8_i64_batch(&left_schema, &[Some("a"), None], &[1, 2], Selection::All);
        let lb1 = make_utf8_i64_batch(
            &left_schema,
            &[Some("skip"), Some("b"), Some("c")],
            &[9, 3, 4],
            Selection::Mask(Bitmap::from_bools(&[false, true, true])),
        );
        let lb2 = make_utf8_i64_batch(
            &left_schema,
            &[Some("x"), Some("y")],
            &[5, 6],
            Selection::Indices(vec![1, 0, 1]),
        );
        let lb_empty_mask = make_utf8_i64_batch(
            &left_schema,
            &[Some("z")],
            &[7],
            Selection::Mask(Bitmap::from_bools(&[false])),
        );

        let l_src =
            BatchSource::new(Arc::clone(&left_schema), vec![lb0, lb1, lb2, lb_empty_mask]).unwrap();
        let r_src = BatchSource::empty(Arc::clone(&right_schema));
        let (ctx, _dir) = make_ctx(4 * 1024 * 1024, 4 * 1024 * 1024);
        let ctx = ExecContext {
            target_partitions: 4,
            ..ctx
        };

        let expected_schema = join_output_schema(JoinType::Left, &left_schema, &right_schema);
        let spec = HashJoinSpec {
            join_type: JoinType::Left,
            left_keys: vec![col_expr(0, "lk", DataType::Utf8)],
            right_keys: vec![col_expr(0, "rk", DataType::Utf8)],
            null_equals_null: false,
            residual_filter: None,
        };
        let expected = extract_utf8_i64_pair_rows(
            &drain_stream(
                execute_hash_join(
                    l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                    Arc::clone(&left_schema),
                    r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
                    Arc::clone(&right_schema),
                    spec.clone(),
                    &ctx,
                )
                .unwrap(),
                &ctx.eval.cancel,
            )
            .unwrap(),
        );

        let l_streams = l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
        let left_len = l_streams.len();
        assert_eq!(left_len, 4);
        let par_streams = execute_hash_join_parallel(
            l_streams,
            Arc::clone(&left_schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&right_schema),
            spec,
            &ctx,
        )
        .unwrap();
        assert_eq!(par_streams.len(), left_len);

        let mut caller_res = ctx.pool.register("caller_left_empty_rhs", false);
        caller_res.try_grow(256).unwrap();
        let mut out_batches = Vec::new();
        for mut s in par_streams {
            while let Some(b) = s
                .next_batch(&ctx.eval.cancel, Some(&mut caller_res))
                .unwrap()
            {
                assert_eq!(b.schema().as_ref(), expected_schema.as_ref());
                assert_eq!(caller_res.size(), 256 + b.memory_bytes());
                caller_res.shrink(b.memory_bytes());
                out_batches.push(b);
            }
            assert_eq!(caller_res.size(), 256);
        }
        drop(caller_res);

        let actual = extract_utf8_i64_pair_rows(&out_batches);
        assert_eq!(actual, expected);
        assert!(
            actual
                .iter()
                .all(|(_, _, rk, rv)| rk.is_none() && rv.is_none())
        );
        assert_eq!(ctx.pool.reserved(), 0);

        // Inner join with empty RHS returns 0 streams.
        let inner_streams = execute_hash_join_parallel(
            l_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&left_schema),
            r_src.open_partitions(&ScanSpec::default(), &ctx).unwrap(),
            Arc::clone(&right_schema),
            HashJoinSpec {
                join_type: JoinType::Inner,
                left_keys: vec![col_expr(0, "lk", DataType::Utf8)],
                right_keys: vec![col_expr(0, "rk", DataType::Utf8)],
                null_equals_null: false,
                residual_filter: None,
            },
            &ctx,
        )
        .unwrap();
        assert!(inner_streams.is_empty());
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn parallel_inner_join_tight_pool_falls_back_to_spillable_stream() {
        let schema = Schema::try_new_arc(vec![
            Field::new("k", DataType::I64, true),
            Field::new("pad", DataType::Utf8, false),
        ])
        .unwrap();

        let make_batches = |num_batches: usize,
                            rows_per_batch: usize,
                            key_offset: i64|
         -> Vec<Batch> {
            let mut out = Vec::with_capacity(num_batches);
            for b in 0..num_batches {
                let mut keys = Vec::with_capacity(rows_per_batch);
                let mut pads = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let g = (b * rows_per_batch + r) as i64;
                    keys.push((key_offset + g) % 500);
                    pads.push(format!(
                        "row-{g:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                    ));
                }
                out.push(
                    Batch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            Column::Flat(FlatColumn::try_new(FlatData::I64(keys), None).unwrap()),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Utf8(
                                        Utf8Data::try_from_slices(pads.iter().map(String::as_str))
                                            .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        rows_per_batch,
                    )
                    .unwrap(),
                );
            }
            out
        };

        let l_src = BatchSource::new(Arc::clone(&schema), make_batches(4, 150, 0)).unwrap();
        let r_src = BatchSource::new(Arc::clone(&schema), make_batches(12, 200, 100)).unwrap();

        let (big_ctx, _big_dir) = make_ctx(16 * 1024 * 1024, 32 * 1024 * 1024);
        let big_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            target_partitions: 4,
            ..big_ctx
        };
        let (tight_ctx, _tight_dir) = make_ctx(64 * 1024, 32 * 1024 * 1024);
        let tight_ctx = ExecContext {
            workers: Arc::new(WorkerPool::new(4).unwrap()),
            target_partitions: 4,
            ..tight_ctx
        };

        for jt in [JoinType::Inner, JoinType::Left] {
            let spec = HashJoinSpec {
                join_type: jt,
                left_keys: vec![col_expr(0, "k", DataType::I64)],
                right_keys: vec![col_expr(0, "k", DataType::I64)],
                null_equals_null: false,
                residual_filter: None,
            };

            let extract_rows = |batches: &[Batch]| {
                let mut rows = Vec::new();
                for b in batches {
                    for r in 0..b.num_rows() {
                        let lk = read_i64(b.column(0).unwrap(), r).unwrap();
                        let lp = read_str(b.column(1).unwrap(), r).unwrap().to_owned();
                        let rk = (!b.column(2).unwrap().is_null(r))
                            .then(|| read_i64(b.column(2).unwrap(), r).unwrap());
                        let rp = (!b.column(3).unwrap().is_null(r))
                            .then(|| read_str(b.column(3).unwrap(), r).unwrap().to_owned());
                        rows.push((lk, lp, rk, rp));
                    }
                }
                rows.sort();
                rows
            };

            let expected = extract_rows(
                &drain_stream(
                    execute_hash_join(
                        l_src
                            .open_partitions(&ScanSpec::default(), &big_ctx)
                            .unwrap(),
                        Arc::clone(&schema),
                        r_src
                            .open_partitions(&ScanSpec::default(), &big_ctx)
                            .unwrap(),
                        Arc::clone(&schema),
                        spec.clone(),
                        &big_ctx,
                    )
                    .unwrap(),
                    &big_ctx.eval.cancel,
                )
                .unwrap(),
            );

            let par_streams = execute_hash_join_parallel(
                l_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                r_src
                    .open_partitions(&ScanSpec::default(), &tight_ctx)
                    .unwrap(),
                Arc::clone(&schema),
                spec,
                &tight_ctx,
            )
            .unwrap();
            assert_eq!(par_streams.len(), 1);
            assert!(!tight_ctx.eval.cancel.is_cancelled());

            let actual =
                extract_rows(&drain_parallel(par_streams, &tight_ctx.eval.cancel).unwrap());
            assert_eq!(actual, expected, "tight pool fallback mismatch for {jt:?}");
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        }
    }
}
