//! Spillable partitioned `HashAgg`, bounded-memory `DdSketch`, and `sessions` aggregates.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::sync::Arc;

use cetra_column::{
    Batch, Bitmap, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE, CancelToken, Column, ColumnError,
    DataType, Field, FlatColumn, FlatData, Interval, MAX_NESTING_DEPTH, Reservation, ScalarValue,
    Schema, ScopedPool, Selection,
};

use crate::error::{InvalidQuery, QueryError};
use crate::eval::{
    self, ElemRef, build_flat_from_elem_refs, compare_decimals, eval_expr, eval_filter,
    f64_canonical_bits, f64_cmp, list_ref_elem, list_ref_len, read_bool, read_date, read_decimal,
    read_f64, read_i64, read_interval, read_scalar, read_str, read_timestamp, reconcile_output,
};
use crate::ir::{EvalContext, Expr};

use super::pipeline::{ControlFlow, ExecContext, PushSink, run_pipeline, transfer_or_grow};
use super::sort_key::{SortKey, compare_rows_across_borrowed};
use super::sort_window::ExternalSort;
use super::source::{PartitionStream, ScanSource, ScanSpec};
use super::spill::{SpillAppender, SpillFile};

const NUM_SPILL_PARTITIONS: usize = 32;
const _: () = assert!(NUM_SPILL_PARTITIONS == 32);
const TABLE_HASH_DOMAIN_BIT: u64 = 1u64 << 63;

#[inline]
fn spill_partition(h: u64) -> usize {
    (h >> 59) as usize
}
const MAX_REPARTITION_DEPTH: usize = 4;
const DDSKETCH_ALPHA: f64 = 0.005;
const DDSKETCH_MAX_BUCKETS: usize = 2048;
const DDSKETCH_MAGIC_VERSION: u8 = 1;
const DDSKETCH_HEADER_BYTES: usize = 33;
const EMPTY_SLOT: u32 = u32::MAX;
const CANCEL_CHECK_MASK: usize = 1023;
const HEADROOM_CHECK_STRIDE_MASK: usize = 63;
const MIN_SPILL_FRAME_BYTES: usize = 4096;
const RESERVATION_QUANTUM: usize = 64 * 1024;
const MAX_DICT_CACHE_LEN: usize = 16_384;

fn try_grow_chunked(
    res: &mut Reservation,
    exact_delta: usize,
    pool: &ScopedPool,
) -> Result<(), ColumnError> {
    if exact_delta == 0 {
        return Ok(());
    }
    let quantum = RESERVATION_QUANTUM.min(pool.spill_share() / 8);
    let chunk = exact_delta.max(quantum);
    if chunk > exact_delta && res.try_grow(chunk).is_ok() {
        return Ok(());
    }
    res.try_grow(exact_delta)
}

fn gamma() -> f64 {
    (1.0 + DDSKETCH_ALPHA) / (1.0 - DDSKETCH_ALPHA)
}

fn ln_gamma() -> f64 {
    static LN_GAMMA: std::sync::LazyLock<f64> = std::sync::LazyLock::new(|| gamma().ln());
    *LN_GAMMA
}

/// Strict upper bound on `DdSketch::heap_bytes()` across both `pos` and `neg` stores:
/// each `Dense` side caps `capacity <= DDSKETCH_MAX_BUCKETS` (`16 KiB`), and each `Sparse` side
/// caps `capacity <= DDSKETCH_MAX_BUCKETS` (`32 KiB`, or `<= 32 KiB + 16 B` transiently before collapse).
const MAX_DDSKETCH_HEAP_BYTES: usize = 2 * (DDSKETCH_MAX_BUCKETS + 1) * size_of::<(i32, u64)>();

/// Hybrid bucket store for one sign (`pos` or `neg`) of [`DdSketch`].
///
/// Invariants:
/// - `Empty`: zero buckets, zero heap bytes.
/// - `Dense { offset, counts, non_zero }`:
///   - `!counts.is_empty()`, `counts.len() <= DDSKETCH_MAX_BUCKETS`,
///     `counts.capacity() <= DDSKETCH_MAX_BUCKETS` (enforced via exact capacity allocation).
///   - `counts[0] > 0 && counts[counts.len() - 1] > 0` (no leading/trailing zero slots).
///   - `non_zero` equals the exact count of slots with `c > 0` (`1 <= non_zero <= counts.len()`).
///   - All key differences (`key - offset`, `max_key - min_key + 1`) are computed in `i64`
///     (never `i32`, preventing overflow panics on extreme or untrusted `from_bytes` keys).
/// - `Sparse(Vec<(i32, u64)>)`:
///   - Non-empty, strictly ascending keys, every `cnt > 0`.
///   - Used only when the bucket key span exceeds `DDSKETCH_MAX_BUCKETS` (e.g. `1e-6..1e12` or `cost_total`).
#[derive(Clone, Default)]
enum BucketStore {
    #[default]
    Empty,
    Dense {
        offset: i32,
        counts: Vec<u64>,
        non_zero: usize,
    },
    Sparse(Vec<(i32, u64)>),
}

enum BucketIter<'a> {
    Empty,
    Dense {
        offset: i32,
        iter: std::iter::Enumerate<std::slice::Iter<'a, u64>>,
    },
    Sparse(std::slice::Iter<'a, (i32, u64)>),
}

impl Iterator for BucketIter<'_> {
    type Item = (i32, u64);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Dense { offset, iter } => {
                for (idx, &cnt) in iter.by_ref() {
                    if cnt > 0 {
                        return Some(((i64::from(*offset) + idx as i64) as i32, cnt));
                    }
                }
                None
            }
            Self::Sparse(iter) => iter.next().copied(),
        }
    }
}

impl DoubleEndedIterator for BucketIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Dense { offset, iter } => {
                while let Some((idx, &cnt)) = iter.next_back() {
                    if cnt > 0 {
                        return Some(((i64::from(*offset) + idx as i64) as i32, cnt));
                    }
                }
                None
            }
            Self::Sparse(iter) => iter.next_back().copied(),
        }
    }
}

impl PartialEq for BucketStore {
    fn eq(&self, other: &Self) -> bool {
        self.iter_non_zero().eq(other.iter_non_zero())
    }
}

impl BucketStore {
    fn iter_non_zero(&self) -> BucketIter<'_> {
        match self {
            Self::Empty => BucketIter::Empty,
            Self::Dense { offset, counts, .. } => BucketIter::Dense {
                offset: *offset,
                iter: counts.iter().enumerate(),
            },
            Self::Sparse(v) => BucketIter::Sparse(v.iter()),
        }
    }

    fn iter_non_zero_rev(&self) -> std::iter::Rev<BucketIter<'_>> {
        self.iter_non_zero().rev()
    }

    fn non_zero(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Dense { non_zero, .. } => *non_zero,
            Self::Sparse(v) => v.len(),
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Dense { counts, .. } => counts.capacity() * size_of::<u64>(),
            Self::Sparse(v) => v.capacity() * size_of::<(i32, u64)>(),
        }
    }

    fn promote_dense_to_sparse(offset: i32, counts: &[u64], non_zero: usize) -> Vec<(i32, u64)> {
        let mut vec = Vec::with_capacity(non_zero + 1);
        for (i, &c) in counts.iter().enumerate() {
            if c > 0 {
                vec.push(((i64::from(offset) + i as i64) as i32, c));
            }
        }
        vec
    }

    fn add(&mut self, key: i32, count: u64) {
        if count == 0 {
            return;
        }
        match self {
            Self::Empty => {
                let mut counts = Vec::new();
                counts.reserve_exact(1);
                counts.push(count);
                *self = Self::Dense {
                    offset: key,
                    counts,
                    non_zero: 1,
                };
            }
            Self::Dense {
                offset,
                counts,
                non_zero,
            } => {
                let diff = i64::from(key) - i64::from(*offset);
                if diff >= 0 && diff < counts.len() as i64 {
                    let slot = &mut counts[diff as usize];
                    if *slot == 0 {
                        *non_zero += 1;
                    }
                    *slot = slot.saturating_add(count);
                } else if diff >= counts.len() as i64 {
                    let new_len_i64 = diff + 1;
                    if new_len_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
                        let new_len = new_len_i64 as usize;
                        if new_len > counts.capacity() {
                            let target_cap = (counts.capacity().saturating_mul(2))
                                .max(new_len)
                                .min(DDSKETCH_MAX_BUCKETS);
                            counts.reserve_exact(target_cap - counts.len());
                        }
                        counts.resize(new_len, 0);
                        counts[new_len - 1] = count;
                        *non_zero += 1;
                    } else {
                        let mut vec = Self::promote_dense_to_sparse(*offset, counts, *non_zero);
                        insert_bucket(&mut vec, key, count);
                        *self = Self::Sparse(vec);
                    }
                } else {
                    let prepend_i64 = -diff;
                    let new_len_i64 = prepend_i64 + counts.len() as i64;
                    if new_len_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
                        let prepend = prepend_i64 as usize;
                        let new_len = new_len_i64 as usize;
                        if new_len <= counts.capacity() {
                            let old_len = counts.len();
                            counts.resize(new_len, 0);
                            counts.copy_within(0..old_len, prepend);
                            counts[0] = count;
                            counts[1..prepend].fill(0);
                            *offset = key;
                            *non_zero += 1;
                        } else {
                            let target_cap = (counts.capacity().saturating_mul(2))
                                .max(new_len)
                                .min(DDSKETCH_MAX_BUCKETS);
                            let mut new_counts = Vec::with_capacity(target_cap);
                            new_counts.resize(new_len, 0);
                            new_counts[0] = count;
                            new_counts[prepend..new_len].copy_from_slice(counts);
                            *offset = key;
                            *counts = new_counts;
                            *non_zero += 1;
                        }
                    } else {
                        let mut vec = Self::promote_dense_to_sparse(*offset, counts, *non_zero);
                        insert_bucket(&mut vec, key, count);
                        *self = Self::Sparse(vec);
                    }
                }
            }
            Self::Sparse(vec) => {
                insert_bucket(vec, key, count);
            }
        }
    }

    fn collapse_largest_key(&mut self) {
        match self {
            Self::Empty => {}
            Self::Dense {
                counts, non_zero, ..
            } => {
                if *non_zero <= 1 {
                    return;
                }
                if let Some(last_cnt) = counts.pop() {
                    while counts.last() == Some(&0) {
                        counts.pop();
                    }
                    if let Some(last) = counts.last_mut() {
                        *last = last.saturating_add(last_cnt);
                        *non_zero -= 1;
                    }
                }
            }
            Self::Sparse(vec) => {
                if vec.len() <= 1 {
                    return;
                }
                if let Some((_, cnt)) = vec.pop()
                    && let Some(last) = vec.last_mut()
                {
                    last.1 = last.1.saturating_add(cnt);
                }
            }
        }
    }

    fn collapse_smallest_key(&mut self) {
        match self {
            Self::Empty => {}
            Self::Dense {
                offset,
                counts,
                non_zero,
            } => {
                if *non_zero <= 1 {
                    return;
                }
                let first_cnt = counts[0];
                let mut next_idx = 1;
                while next_idx < counts.len() && counts[next_idx] == 0 {
                    next_idx += 1;
                }
                if next_idx < counts.len() {
                    counts[next_idx] = counts[next_idx].saturating_add(first_cnt);
                    counts.drain(0..next_idx);
                    *offset = (i64::from(*offset) + next_idx as i64) as i32;
                    *non_zero -= 1;
                }
            }
            Self::Sparse(vec) => {
                if vec.len() <= 1 {
                    return;
                }
                let first_cnt = vec[0].1;
                vec.remove(0);
                vec[0].1 = vec[0].1.saturating_add(first_cnt);
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        if matches!(other, Self::Empty) {
            return;
        }
        if matches!(self, Self::Empty) {
            *self = other.clone();
            return;
        }
        if let (
            Self::Dense {
                offset: o1,
                counts: c1,
                non_zero: nz1,
            },
            Self::Dense {
                offset: o2,
                counts: c2,
                ..
            },
        ) = (&mut *self, other)
        {
            let o1_i64 = i64::from(*o1);
            let o2_i64 = i64::from(*o2);
            let min_k = o1_i64.min(o2_i64);
            let max_k = (o1_i64 + c1.len() as i64 - 1).max(o2_i64 + c2.len() as i64 - 1);
            let span_i64 = max_k - min_k + 1;
            if span_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
                let span = span_i64 as usize;
                let mut merged = vec![0; span];
                let shift1 = (o1_i64 - min_k) as usize;
                let shift2 = (o2_i64 - min_k) as usize;
                let mut nz = 0usize;
                for (i, &c) in c1.iter().enumerate() {
                    if c > 0 {
                        merged[shift1 + i] = c;
                        nz += 1;
                    }
                }
                for (i, &c) in c2.iter().enumerate() {
                    if c > 0 {
                        let slot = &mut merged[shift2 + i];
                        if *slot == 0 {
                            nz += 1;
                        }
                        *slot = slot.saturating_add(c);
                    }
                }
                *o1 = min_k as i32;
                *c1 = merged;
                *nz1 = nz;
                return;
            }
        }
        // At least one side is Sparse, or two Dense stores whose combined span exceeds DDSKETCH_MAX_BUCKETS.
        if let Self::Dense {
            offset,
            counts,
            non_zero,
        } = self
        {
            let mut vec = Vec::with_capacity(*non_zero);
            for (i, &c) in counts.iter().enumerate() {
                if c > 0 {
                    vec.push(((i64::from(*offset) + i as i64) as i32, c));
                }
            }
            *self = Self::Sparse(vec);
        }
        if let Self::Sparse(dst) = self {
            match other {
                Self::Empty => {}
                Self::Sparse(src) => merge_bucket_vecs(dst, src),
                Self::Dense { .. } => {
                    let mut src = Vec::with_capacity(other.non_zero());
                    src.extend(other.iter_non_zero());
                    merge_bucket_vecs(dst, &src);
                }
            }
        }
    }

    fn estimate_add_growth(&self, key: i32) -> usize {
        match self {
            Self::Empty => size_of::<u64>(),
            Self::Dense {
                offset,
                counts,
                non_zero,
            } => {
                let diff = i64::from(key) - i64::from(*offset);
                if diff >= 0 && diff < counts.len() as i64 {
                    0
                } else if diff >= counts.len() as i64 {
                    let new_len_i64 = diff + 1;
                    if new_len_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
                        let new_len = new_len_i64 as usize;
                        if new_len <= counts.capacity() {
                            0
                        } else {
                            let target_cap = (counts.capacity().saturating_mul(2))
                                .max(new_len)
                                .min(DDSKETCH_MAX_BUCKETS);
                            target_cap
                                .saturating_sub(counts.capacity())
                                .saturating_mul(size_of::<u64>())
                        }
                    } else {
                        (*non_zero + 1).saturating_mul(size_of::<(i32, u64)>())
                    }
                } else {
                    let prepend_i64 = -diff;
                    let new_len_i64 = prepend_i64 + counts.len() as i64;
                    if new_len_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
                        let new_len = new_len_i64 as usize;
                        if new_len <= counts.capacity() {
                            0
                        } else {
                            let target_cap = (counts.capacity().saturating_mul(2))
                                .max(new_len)
                                .min(DDSKETCH_MAX_BUCKETS);
                            target_cap
                                .saturating_sub(counts.capacity())
                                .saturating_mul(size_of::<u64>())
                        }
                    } else {
                        (*non_zero + 1).saturating_mul(size_of::<(i32, u64)>())
                    }
                }
            }
            Self::Sparse(v) => {
                vec_growth_slots(v.len(), v.capacity(), 1).saturating_mul(size_of::<(i32, u64)>())
            }
        }
    }

    fn estimate_merge_span_growth(
        &self,
        other_first: i32,
        other_last: i32,
        other_len: usize,
        other_is_dense: bool,
    ) -> usize {
        if other_len == 0 {
            return 0;
        }
        let other_span = i64::from(other_last) - i64::from(other_first) + 1;
        let other_dense =
            other_is_dense && other_span >= 1 && other_span <= DDSKETCH_MAX_BUCKETS as i64;
        match self {
            Self::Empty => {
                if other_dense {
                    (other_span as usize) * size_of::<u64>()
                } else {
                    other_len * size_of::<(i32, u64)>()
                }
            }
            Self::Dense {
                offset,
                counts,
                non_zero,
            } => {
                let min_k = i64::from(*offset).min(i64::from(other_first));
                let max_k =
                    (i64::from(*offset) + counts.len() as i64 - 1).max(i64::from(other_last));
                let span = max_k - min_k + 1;
                if other_dense && span >= 1 && span <= DDSKETCH_MAX_BUCKETS as i64 {
                    ((span as usize) * size_of::<u64>()).saturating_sub(self.heap_bytes())
                } else {
                    ((*non_zero + other_len).min(DDSKETCH_MAX_BUCKETS + 1)
                        * size_of::<(i32, u64)>())
                    .saturating_sub(self.heap_bytes())
                }
            }
            Self::Sparse(v) => ((v.len() + other_len).min(DDSKETCH_MAX_BUCKETS + 1)
                * size_of::<(i32, u64)>())
            .saturating_sub(self.heap_bytes()),
        }
    }

    fn estimate_merge_wire_growth(&self, bytes: &[u8], off: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let Some(end) = len.checked_mul(12).and_then(|n| off.checked_add(n)) else {
            return 0;
        };
        if end > bytes.len() {
            return 0;
        }
        let Ok(first_bytes) = bytes[off..off + 4].try_into() else {
            return 0;
        };
        let Ok(last_bytes) = bytes[end - 12..end - 8].try_into() else {
            return 0;
        };
        let b_first = i32::from_le_bytes(first_bytes);
        let b_last = i32::from_le_bytes(last_bytes);
        self.estimate_merge_span_growth(b_first, b_last, len, true)
    }

    fn estimate_merge_store_growth(&self, other: &Self) -> usize {
        match other {
            Self::Empty => 0,
            Self::Dense {
                offset,
                counts,
                non_zero,
            } => {
                let last = (i64::from(*offset) + counts.len() as i64 - 1) as i32;
                self.estimate_merge_span_growth(*offset, last, *non_zero, true)
            }
            Self::Sparse(v) => match (v.first(), v.last()) {
                (Some(&(first, _)), Some(&(last, _))) => {
                    self.estimate_merge_span_growth(first, last, v.len(), false)
                }
                _ => 0,
            },
        }
    }

    fn from_sorted_pairs(pairs: Vec<(i32, u64)>) -> Self {
        if pairs.is_empty() {
            return Self::Empty;
        }
        let first_key = pairs[0].0;
        let last_key = pairs[pairs.len() - 1].0;
        let span_i64 = i64::from(last_key) - i64::from(first_key) + 1;
        if span_i64 <= DDSKETCH_MAX_BUCKETS as i64 {
            let span = span_i64 as usize;
            let mut counts = vec![0; span];
            let non_zero = pairs.len();
            for (k, cnt) in pairs {
                let idx = (i64::from(k) - i64::from(first_key)) as usize;
                counts[idx] = cnt;
            }
            Self::Dense {
                offset: first_key,
                counts,
                non_zero,
            }
        } else {
            Self::Sparse(pairs)
        }
    }
}

/// Bounded-memory logarithmic quantile sketch (`alpha = 0.005`, `<= 0.5%` relative error,
/// `max_buckets = 2048` collapsing lowest-value buckets).
///
/// Handles positive, zero, and negative finite `f64` values and ignores `NaN` / non-finite inputs.
#[derive(Clone, PartialEq)]
pub struct DdSketch {
    pos: BucketStore,
    neg: BucketStore,
    zero_count: u64,
    total_count: u64,
    min: f64,
    max: f64,
}

impl fmt::Debug for DdSketch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DdSketch")
            .field("count", &self.total_count)
            .field("buckets", &(self.pos.non_zero() + self.neg.non_zero()))
            .finish()
    }
}

impl Default for DdSketch {
    fn default() -> Self {
        Self::new()
    }
}

impl DdSketch {
    /// Creates an empty [`DdSketch`].
    pub fn new() -> Self {
        Self {
            pos: BucketStore::Empty,
            neg: BucketStore::Empty,
            zero_count: 0,
            total_count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }

    /// Total finite values recorded in this sketch.
    pub fn count(&self) -> u64 {
        self.total_count
    }

    #[inline]
    fn record_finite_value(&mut self, v: f64) {
        if self.total_count == 0 {
            self.min = v;
            self.max = v;
        } else {
            if v < self.min {
                self.min = v;
            }
            if v > self.max {
                self.max = v;
            }
        }
        self.total_count = self.total_count.saturating_add(1);
    }

    /// Inserts one value, ignoring `NaN` and non-finite floats.
    pub fn add(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let v = if value == 0.0 { 0.0 } else { value };
        self.record_finite_value(v);

        if v == 0.0 {
            self.zero_count = self.zero_count.saturating_add(1);
            return;
        }

        let lg = ln_gamma();
        if v > 0.0 {
            let key = (v.ln() / lg).floor() as i32;
            self.pos.add(key, 1);
        } else {
            let key = ((-v).ln() / lg).floor() as i32;
            self.neg.add(key, 1);
        }
        self.collapse_if_needed();
    }

    /// Inserts one value and returns the exact `heap_bytes()` delta (`isize`),
    /// avoiding `collapse_if_needed()` on occupied `Dense` buckets where `non_zero` cannot grow.
    fn add_returning_delta(&mut self, value: f64) -> isize {
        if !value.is_finite() {
            return 0;
        }
        if value != 0.0 {
            let (store, mag) = if value > 0.0 {
                (&mut self.pos, value)
            } else {
                (&mut self.neg, -value)
            };
            let key = (mag.ln() / ln_gamma()).floor() as i32;
            if let BucketStore::Dense { offset, counts, .. } = store {
                let diff = i64::from(key) - i64::from(*offset);
                if diff >= 0 && diff < counts.len() as i64 {
                    let idx = diff as usize;
                    if counts[idx] > 0 {
                        counts[idx] = counts[idx].saturating_add(1);
                        self.record_finite_value(value);
                        return 0;
                    }
                }
            }
        }
        let before = self.heap_bytes();
        self.add(value);
        (self.heap_bytes() as isize) - (before as isize)
    }

    fn estimate_add_growth(&self, v: f64) -> usize {
        if !v.is_finite() || v == 0.0 {
            return 0;
        }
        let lg = ln_gamma();
        if v > 0.0 {
            let key = (v.ln() / lg).floor() as i32;
            self.pos.estimate_add_growth(key)
        } else {
            let key = ((-v).ln() / lg).floor() as i32;
            self.neg.estimate_add_growth(key)
        }
    }

    /// Merges `other` into `self`, collapsing lowest-value buckets if total buckets exceed 2048.
    pub fn merge(&mut self, other: &DdSketch) {
        if other.total_count == 0 {
            return;
        }
        if self.total_count == 0 {
            *self = other.clone();
            return;
        }
        if other.min < self.min {
            self.min = other.min;
        }
        if other.max > self.max {
            self.max = other.max;
        }
        self.total_count = self.total_count.saturating_add(other.total_count);
        self.zero_count = self.zero_count.saturating_add(other.zero_count);
        self.pos.merge(&other.pos);
        self.neg.merge(&other.neg);
        self.collapse_if_needed();
    }

    /// Estimates the quantile `p` in `[0.0, 1.0]`.
    ///
    /// Returns `Ok(None)` when empty and `Err(QueryError::Failed)` when `p` is invalid.
    pub fn quantile(&self, p: f64) -> Result<Option<f64>, QueryError> {
        if !p.is_finite() || !(0.0..=1.0).contains(&p) {
            return Err(QueryError::failed(
                "percentile quantile must be a finite number between 0.0 and 1.0",
            ));
        }
        if self.total_count == 0 {
            return Ok(None);
        }
        if p == 0.0 {
            return Ok(Some(self.min));
        }
        if p == 1.0 {
            return Ok(Some(self.max));
        }

        let target = ((p * (self.total_count - 1) as f64).round() as u64).min(self.total_count - 1);
        let mut seen: u64 = 0;
        let g = gamma();
        let lg = ln_gamma();
        let factor = (2.0 * g) / (g + 1.0);

        for (k, cnt) in self.neg.iter_non_zero_rev() {
            seen = seen.saturating_add(cnt);
            if seen > target {
                let mag = (f64::from(k) * lg).exp() * factor;
                let est = if mag.is_finite() { -mag } else { self.min };
                return Ok(Some(est.clamp(self.min, self.max)));
            }
        }

        if self.zero_count > 0 {
            seen = seen.saturating_add(self.zero_count);
            if seen > target {
                return Ok(Some(0.0f64.clamp(self.min, self.max)));
            }
        }

        for (k, cnt) in self.pos.iter_non_zero() {
            seen = seen.saturating_add(cnt);
            if seen > target {
                let val = (f64::from(k) * lg).exp() * factor;
                let est = if val.is_finite() { val } else { self.max };
                return Ok(Some(est.clamp(self.min, self.max)));
            }
        }

        Ok(Some(self.max))
    }

    /// Encodes the sketch into a compact little-endian byte buffer for partial-state batches.
    pub fn to_bytes(&self) -> Vec<u8> {
        let pos_len = self.pos.non_zero();
        let neg_len = self.neg.non_zero();
        let mut out = Vec::with_capacity(DDSKETCH_HEADER_BYTES + (pos_len + neg_len) * 12);
        out.push(DDSKETCH_MAGIC_VERSION);
        out.extend_from_slice(&self.zero_count.to_le_bytes());
        out.extend_from_slice(&self.min.to_le_bytes());
        out.extend_from_slice(&self.max.to_le_bytes());
        out.extend_from_slice(&(pos_len as u32).to_le_bytes());
        out.extend_from_slice(&(neg_len as u32).to_le_bytes());
        for (k, cnt) in self.pos.iter_non_zero() {
            out.extend_from_slice(&k.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
        }
        for (k, cnt) in self.neg.iter_non_zero() {
            out.extend_from_slice(&k.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
        }
        out
    }

    /// Decodes a sketch from bytes previously produced by [`DdSketch::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, QueryError> {
        if bytes.len() < DDSKETCH_HEADER_BYTES {
            return Err(QueryError::internal("corrupt DDSketch partial state"));
        }
        if bytes[0] != DDSKETCH_MAGIC_VERSION {
            return Err(QueryError::internal("unsupported DDSketch state version"));
        }
        let zero_count = u64::from_le_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch header"))?,
        );
        let min = f64::from_le_bytes(
            bytes[9..17]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch header"))?,
        );
        let max = f64::from_le_bytes(
            bytes[17..25]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch header"))?,
        );
        let pos_len = u32::from_le_bytes(
            bytes[25..29]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch header"))?,
        ) as usize;
        let neg_len = u32::from_le_bytes(
            bytes[29..33]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch header"))?,
        ) as usize;

        let total_buckets = pos_len
            .checked_add(neg_len)
            .ok_or_else(|| QueryError::internal("DDSketch bucket count overflow"))?;
        if total_buckets > DDSKETCH_MAX_BUCKETS {
            return Err(QueryError::internal(
                "DDSketch bucket count exceeds max_buckets",
            ));
        }
        let expected_len = total_buckets
            .checked_mul(12)
            .and_then(|n| n.checked_add(DDSKETCH_HEADER_BYTES))
            .ok_or_else(|| QueryError::internal("DDSketch byte length overflow"))?;
        if bytes.len() != expected_len {
            return Err(QueryError::internal("corrupt DDSketch payload length"));
        }

        let mut offset = DDSKETCH_HEADER_BYTES;
        let mut total_count = zero_count;
        let pos = BucketStore::from_sorted_pairs(decode_buckets(
            bytes,
            &mut offset,
            pos_len,
            &mut total_count,
        )?);
        let neg = BucketStore::from_sorted_pairs(decode_buckets(
            bytes,
            &mut offset,
            neg_len,
            &mut total_count,
        )?);

        if total_count > 0 && (!min.is_finite() || !max.is_finite() || min > max) {
            return Err(QueryError::internal("corrupt DDSketch min/max bounds"));
        }

        Ok(Self {
            pos,
            neg,
            zero_count,
            total_count,
            min,
            max,
        })
    }

    fn collapse_if_needed(&mut self) {
        while self.pos.non_zero() + self.neg.non_zero() > DDSKETCH_MAX_BUCKETS {
            if self.neg.non_zero() > 1 {
                // Largest key in `neg` corresponds to the lowest (most-negative) value.
                self.neg.collapse_largest_key();
            } else if self.pos.non_zero() > 1 {
                self.pos.collapse_smallest_key();
            } else {
                break;
            }
        }
        if let BucketStore::Sparse(v) = &mut self.pos
            && v.capacity() > DDSKETCH_MAX_BUCKETS + 1
        {
            v.shrink_to(DDSKETCH_MAX_BUCKETS);
        }
        if let BucketStore::Sparse(v) = &mut self.neg
            && v.capacity() > DDSKETCH_MAX_BUCKETS + 1
        {
            v.shrink_to(DDSKETCH_MAX_BUCKETS);
        }
    }

    fn heap_bytes(&self) -> usize {
        self.pos.heap_bytes() + self.neg.heap_bytes()
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.pos.non_zero() + self.neg.non_zero()
    }

    #[cfg(test)]
    fn pos_buckets(&self) -> Vec<(i32, u64)> {
        self.pos.iter_non_zero().collect()
    }

    #[cfg(test)]
    fn neg_buckets(&self) -> Vec<(i32, u64)> {
        self.neg.iter_non_zero().collect()
    }

    #[cfg(test)]
    fn with_dense_cap_for_test(cap: usize, len: usize) -> Self {
        assert!(len >= 1 && len <= cap && cap <= DDSKETCH_MAX_BUCKETS);
        let mut pos_counts = Vec::with_capacity(cap);
        pos_counts.resize(len, 1);
        let mut neg_counts = Vec::with_capacity(cap);
        neg_counts.resize(len, 1);
        Self {
            pos: BucketStore::Dense {
                offset: 0,
                counts: pos_counts,
                non_zero: len,
            },
            neg: BucketStore::Dense {
                offset: 0,
                counts: neg_counts,
                non_zero: len,
            },
            zero_count: 0,
            total_count: (len * 2) as u64,
            min: -10.0,
            max: 10.0,
        }
    }
}

fn decode_buckets(
    bytes: &[u8],
    offset: &mut usize,
    len: usize,
    total_count: &mut u64,
) -> Result<Vec<(i32, u64)>, QueryError> {
    let mut out = Vec::with_capacity(len);
    let mut prev_key: Option<i32> = None;
    for _ in 0..len {
        let key = i32::from_le_bytes(
            bytes[*offset..*offset + 4]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch bucket key"))?,
        );
        let cnt = u64::from_le_bytes(
            bytes[*offset + 4..*offset + 12]
                .try_into()
                .map_err(|_| QueryError::internal("corrupt DDSketch bucket count"))?,
        );
        *offset += 12;
        if cnt == 0 {
            return Err(QueryError::internal("corrupt DDSketch zero bucket count"));
        }
        if let Some(pk) = prev_key
            && key <= pk
        {
            return Err(QueryError::internal("unsorted DDSketch buckets"));
        }
        prev_key = Some(key);
        *total_count = total_count.saturating_add(cnt);
        out.push((key, cnt));
    }
    Ok(out)
}

fn insert_bucket(buckets: &mut Vec<(i32, u64)>, key: i32, count: u64) {
    match buckets.binary_search_by_key(&key, |(k, _)| *k) {
        Ok(idx) => {
            buckets[idx].1 = buckets[idx].1.saturating_add(count);
        }
        Err(idx) => {
            if buckets.len() == buckets.capacity() {
                let target_cap = (buckets.capacity().saturating_mul(2))
                    .max(buckets.len() + 1)
                    .min(DDSKETCH_MAX_BUCKETS + 1);
                if target_cap > buckets.len() {
                    buckets.reserve_exact(target_cap - buckets.len());
                }
            }
            buckets.insert(idx, (key, count));
        }
    }
}

fn merge_bucket_vecs(dst: &mut Vec<(i32, u64)>, src: &[(i32, u64)]) {
    if src.is_empty() {
        return;
    }
    if dst.is_empty() {
        dst.extend_from_slice(src);
        return;
    }
    let mut merged = Vec::with_capacity(dst.len() + src.len());
    let mut i = 0;
    let mut j = 0;
    while i < dst.len() && j < src.len() {
        match dst[i].0.cmp(&src[j].0) {
            Ordering::Less => {
                merged.push(dst[i]);
                i += 1;
            }
            Ordering::Greater => {
                merged.push(src[j]);
                j += 1;
            }
            Ordering::Equal => {
                merged.push((dst[i].0, dst[i].1.saturating_add(src[j].1)));
                i += 1;
                j += 1;
            }
        }
    }
    merged.extend_from_slice(&dst[i..]);
    merged.extend_from_slice(&src[j..]);
    *dst = merged;
}

/// Supported aggregate functions in [`HashAgg`].
#[derive(Debug, Clone, PartialEq)]
pub enum AggFunc {
    /// `COUNT(*)` (`I64`, non-null, 0 on empty).
    CountStar,
    /// `COUNT(expr)` (`I64`, non-null, 0 on empty).
    Count(Expr),
    /// `COUNT(DISTINCT expr)` (`I64`, non-null, 0 on empty; spillable partial state).
    CountDistinct(Expr),
    /// `SUM(expr)` (`I64` checked overflow -> `Failed`, `F64`, or `Decimal128(38, s)`; `NULL` on empty).
    Sum(Expr),
    /// Deterministic `Decimal128(38, 18)` cost sum (`D-A2-4`); rejects `NaN`/`±inf`/out-of-range `F64`.
    SumCostDecimal(Expr),
    /// `AVG(expr)` (`F64`, or `Decimal128` on `Decimal128` input; `NULL` on empty).
    Avg(Expr),
    /// `MIN(expr)` (total order with `f64_cmp`; `NULL` on empty).
    Min(Expr),
    /// `MAX(expr)` (total order with `f64_cmp`; `NULL` on empty).
    Max(Expr),
    /// `BOOL_OR(expr)` (`Bool`; `NULL` on empty).
    BoolOr(Expr),
    /// `BOOL_AND(expr)` (`Bool`; `NULL` on empty).
    BoolAnd(Expr),
    /// `approx_percentile_cont(expr, quantile)` backed by [`DdSketch`] (`F64`; `NULL` on empty).
    ApproxPercentileCont {
        /// Numeric input expression.
        expr: Expr,
        /// Target quantile in `[0.0, 1.0]`.
        quantile: f64,
    },
    /// Exact `percentile_cont(quantile) WITHIN GROUP (ORDER BY expr)` (`F64`, unspillable `Reservation`; `NULL` on empty).
    PercentileCont {
        /// Numeric input expression.
        expr: Expr,
        /// Target quantile in `[0.0, 1.0]`.
        quantile: f64,
    },
    /// `ARRAY_AGG([DISTINCT] expr)` (`List(input_type)`, unspillable `Reservation`; `NULL` on empty).
    ArrayAgg {
        /// Element expression.
        expr: Expr,
        /// True for `ARRAY_AGG(DISTINCT ...)`.
        distinct: bool,
    },
    /// Dedicated `sessions` internal aggregate: first non-null `value` ordered by `order_by`.
    FirstNonNullByOrder {
        /// Value expression (e.g. `user_id`).
        value: Expr,
        /// Sort keys (e.g. `(start_time ASC, trace_id ASC)`).
        order_by: Vec<SortKey>,
    },
    /// First `value` ordered by `order_by`, preserving `NULL` when the winning row's `value` is `NULL`.
    FirstByOrder {
        /// Value expression.
        value: Expr,
        /// Sort keys.
        order_by: Vec<SortKey>,
    },
    /// Dedicated `sessions` internal aggregate: sorted distinct union of `List(Utf8)` (empty `[]` on empty).
    TagUnion(Expr),
}

/// One aggregate output column in [`HashAggSpec`].
#[derive(Debug, Clone, PartialEq)]
pub struct AggExpr {
    /// Aggregate function.
    pub func: AggFunc,
    /// Optional per-row `FILTER (WHERE ...)` predicate.
    pub filter: Option<Expr>,
    /// Output field name.
    pub output_name: String,
}

/// Specification for [`HashAgg`].
#[derive(Debug, Clone, PartialEq)]
pub struct HashAggSpec {
    /// Grouping expressions `(output_name, expr)` (empty for global aggregation).
    pub group_by: Vec<(String, Expr)>,
    /// Aggregate output expressions.
    pub aggs: Vec<AggExpr>,
}

// ---------------------------------------------------------------------------
// Canonical hashable / comparable key atom
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum KeyAtom {
    Null,
    Bool(bool),
    I64(i64),
    F64(u64),
    Decimal128(i128),
    TimestampNs(i64),
    Date(i32),
    Interval(Interval),
    Utf8(String),
    Binary(Vec<u8>),
    FixedBytes8([u8; 8]),
    FixedBytes16([u8; 16]),
    Scalar(ScalarValue),
}

impl PartialEq for KeyAtom {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a == b,
            (Self::Decimal128(a), Self::Decimal128(b)) => a == b,
            (Self::TimestampNs(a), Self::TimestampNs(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::Interval(a), Self::Interval(b)) => a.canonical_key() == b.canonical_key(),
            (Self::Utf8(a), Self::Utf8(b)) => a == b,
            (Self::Binary(a), Self::Binary(b)) => a == b,
            (Self::FixedBytes8(a), Self::FixedBytes8(b)) => a == b,
            (Self::FixedBytes16(a), Self::FixedBytes16(b)) => a == b,
            (Self::Scalar(a), Self::Scalar(b)) => scalar_key_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for KeyAtom {}

impl Hash for KeyAtom {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Null => {}
            Self::Bool(b) => b.hash(state),
            Self::I64(v) | Self::TimestampNs(v) => v.hash(state),
            Self::F64(bits) => bits.hash(state),
            Self::Decimal128(v) => v.hash(state),
            Self::Date(d) => d.hash(state),
            Self::Interval(iv) => iv.canonical_key().hash(state),
            Self::Utf8(s) => s.hash(state),
            Self::Binary(b) => b.hash(state),
            Self::FixedBytes8(b) => b.hash(state),
            Self::FixedBytes16(b) => b.hash(state),
            Self::Scalar(sv) => hash_scalar_value(sv, state),
        }
    }
}

impl KeyAtom {
    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Utf8(s) => s.capacity(),
            Self::Binary(b) => b.capacity(),
            Self::Scalar(sv) => sv.heap_bytes(),
            _ => 0,
        }
    }

    fn to_scalar(&self, dt: &DataType) -> ScalarValue {
        match self {
            Self::Null => ScalarValue::Null(dt.clone()),
            Self::Bool(b) => ScalarValue::Bool(*b),
            Self::I64(v) => ScalarValue::I64(*v),
            Self::F64(bits) => ScalarValue::F64(f64::from_bits(*bits)),
            Self::Decimal128(v) => match dt {
                DataType::Decimal128 { precision, scale } => ScalarValue::Decimal128 {
                    value: *v,
                    precision: *precision,
                    scale: *scale,
                },
                _ => ScalarValue::Null(dt.clone()),
            },
            Self::TimestampNs(v) => match dt {
                DataType::TimestampNs { utc } => ScalarValue::TimestampNs {
                    value: *v,
                    utc: *utc,
                },
                _ => ScalarValue::Null(dt.clone()),
            },
            Self::Date(d) => ScalarValue::Date(*d),
            Self::Interval(iv) => ScalarValue::Interval(*iv),
            Self::Utf8(s) => ScalarValue::Utf8(s.clone()),
            Self::Binary(b) => ScalarValue::Binary(b.clone()),
            Self::FixedBytes8(b) => ScalarValue::FixedBytes8(*b),
            Self::FixedBytes16(b) => ScalarValue::FixedBytes16(*b),
            Self::Scalar(sv) => sv.clone(),
        }
    }
}

fn scalar_key_eq(a: &ScalarValue, b: &ScalarValue) -> bool {
    match (a, b) {
        (ScalarValue::Null(_), ScalarValue::Null(_)) => true,
        (ScalarValue::Bool(x), ScalarValue::Bool(y)) => x == y,
        (ScalarValue::I64(x), ScalarValue::I64(y)) => x == y,
        (ScalarValue::F64(x), ScalarValue::F64(y)) => {
            f64_canonical_bits(*x) == f64_canonical_bits(*y)
        }
        (
            ScalarValue::Decimal128 {
                value: v1,
                scale: s1,
                ..
            },
            ScalarValue::Decimal128 {
                value: v2,
                scale: s2,
                ..
            },
        ) => v1 == v2 && s1 == s2,
        (
            ScalarValue::TimestampNs { value: v1, utc: u1 },
            ScalarValue::TimestampNs { value: v2, utc: u2 },
        ) => v1 == v2 && u1 == u2,
        (ScalarValue::Date(x), ScalarValue::Date(y)) => x == y,
        (ScalarValue::Interval(x), ScalarValue::Interval(y)) => {
            x.canonical_key() == y.canonical_key()
        }
        (ScalarValue::Utf8(x), ScalarValue::Utf8(y)) => x == y,
        (ScalarValue::Binary(x), ScalarValue::Binary(y)) => x == y,
        (ScalarValue::FixedBytes8(x), ScalarValue::FixedBytes8(y)) => x == y,
        (ScalarValue::FixedBytes16(x), ScalarValue::FixedBytes16(y)) => x == y,
        (ScalarValue::List { values: v1, .. }, ScalarValue::List { values: v2, .. }) => {
            v1.len() == v2.len() && v1.iter().zip(v2).all(|(x, y)| scalar_key_eq(x, y))
        }
        (ScalarValue::MapUtf8(x), ScalarValue::MapUtf8(y)) => x == y,
        (ScalarValue::Events(x), ScalarValue::Events(y)) => x == y,
        (ScalarValue::Links(x), ScalarValue::Links(y)) => x == y,
        _ => false,
    }
}

fn hash_scalar_value<H: Hasher>(sv: &ScalarValue, state: &mut H) {
    std::mem::discriminant(sv).hash(state);
    match sv {
        ScalarValue::Null(_) => {}
        ScalarValue::Bool(b) => b.hash(state),
        ScalarValue::I64(v) => v.hash(state),
        ScalarValue::F64(v) => f64_canonical_bits(*v).hash(state),
        ScalarValue::Decimal128 { value, scale, .. } => {
            value.hash(state);
            scale.hash(state);
        }
        ScalarValue::TimestampNs { value, utc } => {
            value.hash(state);
            utc.hash(state);
        }
        ScalarValue::Date(d) => d.hash(state),
        ScalarValue::Interval(iv) => iv.canonical_key().hash(state),
        ScalarValue::Utf8(s) => s.hash(state),
        ScalarValue::Binary(b) => b.hash(state),
        ScalarValue::FixedBytes8(b) => b.hash(state),
        ScalarValue::FixedBytes16(b) => b.hash(state),
        ScalarValue::List { values, .. } => {
            values.len().hash(state);
            for v in values {
                hash_scalar_value(v, state);
            }
        }
        ScalarValue::MapUtf8(entries) => {
            entries.len().hash(state);
            for (k, v) in entries {
                k.hash(state);
                v.hash(state);
            }
        }
        ScalarValue::Events(evs) => {
            evs.len().hash(state);
            for ev in evs {
                ev.time.hash(state);
                ev.name.hash(state);
                ev.attributes.hash(state);
            }
        }
        ScalarValue::Links(lks) => {
            lks.len().hash(state);
            for lk in lks {
                lk.trace_id.hash(state);
                lk.span_id.hash(state);
                lk.attributes.hash(state);
            }
        }
    }
}

fn read_key_atom(col: &Column, row: usize) -> KeyAtom {
    if col.is_null(row) {
        return KeyAtom::Null;
    }
    match col.data_type() {
        DataType::Null => KeyAtom::Null,
        DataType::Bool => read_bool(col, row).map_or(KeyAtom::Null, KeyAtom::Bool),
        DataType::I64 => read_i64(col, row).map_or(KeyAtom::Null, KeyAtom::I64),
        DataType::F64 => {
            read_f64(col, row).map_or(KeyAtom::Null, |v| KeyAtom::F64(f64_canonical_bits(v)))
        }
        DataType::Decimal128 { .. } => {
            read_decimal(col, row).map_or(KeyAtom::Null, KeyAtom::Decimal128)
        }
        DataType::TimestampNs { .. } => {
            read_timestamp(col, row).map_or(KeyAtom::Null, KeyAtom::TimestampNs)
        }
        DataType::Date => read_date(col, row).map_or(KeyAtom::Null, KeyAtom::Date),
        DataType::Interval => read_interval(col, row).map_or(KeyAtom::Null, KeyAtom::Interval),
        DataType::Utf8 => read_str(col, row).map_or(KeyAtom::Null, |s| KeyAtom::Utf8(s.to_owned())),
        DataType::Binary => {
            eval::read_bytes(col, row).map_or(KeyAtom::Null, |b| KeyAtom::Binary(b.to_vec()))
        }
        DataType::FixedBytes8 => eval::read_bytes(col, row)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map_or(KeyAtom::Null, KeyAtom::FixedBytes8),
        DataType::FixedBytes16 => eval::read_bytes(col, row)
            .and_then(|b| <[u8; 16]>::try_from(b).ok())
            .map_or(KeyAtom::Null, KeyAtom::FixedBytes16),
        DataType::List(_) | DataType::MapUtf8 | DataType::Events | DataType::Links => {
            let sv = read_scalar(col, row);
            if sv.is_null() {
                KeyAtom::Null
            } else {
                KeyAtom::Scalar(sv)
            }
        }
    }
}

fn col_row_eq_atom(col: &Column, row: usize, atom: &KeyAtom) -> bool {
    if col.is_null(row) {
        return atom.is_null();
    }
    match (col.data_type(), atom) {
        (DataType::Null, KeyAtom::Null) => true,
        (DataType::Bool, KeyAtom::Bool(b)) => read_bool(col, row) == Some(*b),
        (DataType::I64, KeyAtom::I64(v)) => read_i64(col, row) == Some(*v),
        (DataType::F64, KeyAtom::F64(bits)) => {
            read_f64(col, row).is_some_and(|v| f64_canonical_bits(v) == *bits)
        }
        (DataType::Decimal128 { .. }, KeyAtom::Decimal128(v)) => read_decimal(col, row) == Some(*v),
        (DataType::TimestampNs { .. }, KeyAtom::TimestampNs(v)) => {
            read_timestamp(col, row) == Some(*v)
        }
        (DataType::Date, KeyAtom::Date(d)) => read_date(col, row) == Some(*d),
        (DataType::Interval, KeyAtom::Interval(iv)) => {
            read_interval(col, row).is_some_and(|x| x.canonical_key() == iv.canonical_key())
        }
        (DataType::Utf8, KeyAtom::Utf8(s)) => read_str(col, row) == Some(s.as_str()),
        (DataType::Binary, KeyAtom::Binary(b)) => eval::read_bytes(col, row) == Some(b.as_slice()),
        (DataType::FixedBytes8, KeyAtom::FixedBytes8(b)) => {
            eval::read_bytes(col, row) == Some(b.as_slice())
        }
        (DataType::FixedBytes16, KeyAtom::FixedBytes16(b)) => {
            eval::read_bytes(col, row) == Some(b.as_slice())
        }
        (
            DataType::List(_) | DataType::MapUtf8 | DataType::Events | DataType::Links,
            KeyAtom::Scalar(sv),
        ) => scalar_key_eq(&read_scalar(col, row), sv),
        _ => false,
    }
}

fn hash_col_row<H: Hasher>(col: &Column, row: usize, state: &mut H) {
    if col.is_null(row) {
        0u8.hash(state);
        return;
    }
    1u8.hash(state);
    match col.data_type() {
        DataType::Null => {}
        DataType::Bool => {
            if let Some(b) = read_bool(col, row) {
                b.hash(state);
            }
        }
        DataType::I64 => {
            if let Some(v) = read_i64(col, row) {
                v.hash(state);
            }
        }
        DataType::F64 => {
            if let Some(v) = read_f64(col, row) {
                f64_canonical_bits(v).hash(state);
            }
        }
        DataType::Decimal128 { .. } => {
            if let Some(v) = read_decimal(col, row) {
                v.hash(state);
            }
        }
        DataType::TimestampNs { .. } => {
            if let Some(v) = read_timestamp(col, row) {
                v.hash(state);
            }
        }
        DataType::Date => {
            if let Some(d) = read_date(col, row) {
                d.hash(state);
            }
        }
        DataType::Interval => {
            if let Some(iv) = read_interval(col, row) {
                iv.canonical_key().hash(state);
            }
        }
        DataType::Utf8 => {
            if let Some(s) = read_str(col, row) {
                s.hash(state);
            }
        }
        DataType::Binary | DataType::FixedBytes8 | DataType::FixedBytes16 => {
            if let Some(b) = eval::read_bytes(col, row) {
                b.hash(state);
            }
        }
        DataType::List(_) | DataType::MapUtf8 | DataType::Events | DataType::Links => {
            let sv = read_scalar(col, row);
            hash_scalar_value(&sv, state);
        }
    }
}

const FAST_HASH_K: u64 = 0x517c_c1b7_2722_0a95;

/// Fast non-cryptographic `Hasher` for internal query-execution hash tables and
/// `COUNT(DISTINCT)` / `ARRAY_AGG(DISTINCT)` sets. Implements `std::hash::Hasher`
/// so `hash_cols_row` and `hash_atoms` preserve bit-for-bit parity across all `DataType`s.
#[derive(Clone)]
struct FastHasher {
    state: u64,
}

impl FastHasher {
    #[inline]
    fn with_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    #[inline]
    fn mix_word(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(FAST_HASH_K);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        mix64(self.state)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Length-mix prevents prefix collisions on variable-length slices.
        self.mix_word(bytes.len() as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix_word(u64::from_le_bytes(*chunk));
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.mix_word(u64::from_le_bytes(tail));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix_word(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.mix_word(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.mix_word(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix_word(i);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        self.mix_word(i as u64);
        self.mix_word((i >> 64) as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix_word(i as u64);
    }

    #[inline]
    fn write_i8(&mut self, i: i8) {
        self.mix_word(u64::from(i as u8));
    }

    #[inline]
    fn write_i16(&mut self, i: i16) {
        self.mix_word(u64::from(i as u16));
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.mix_word(u64::from(i as u32));
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.mix_word(i as u64);
    }

    #[inline]
    fn write_i128(&mut self, i: i128) {
        self.mix_word(i as u64);
        self.mix_word((i as u128 >> 64) as u64);
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.mix_word(i as u64);
    }
}

#[derive(Clone, Copy, Default)]
struct FastBuildHasher;

static FAST_SET_SEED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    use std::hash::BuildHasher;
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(0x9E37_79B9_7F4A_7C15);
    h.finish()
});

impl std::hash::BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher::with_seed(*FAST_SET_SEED)
    }
}

type FastHashSet<T> = HashSet<T, FastBuildHasher>;

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

fn hash_cols_row(cols: &[&Column], row: usize, mix_round: u64) -> u64 {
    let mut h = FastHasher::with_seed(mix64(mix_round ^ 0x9E37_79B9_7F4A_7C15));
    mix_round.hash(&mut h);
    for col in cols {
        hash_col_row(col, row, &mut h);
    }
    mix64(h.finish() ^ mix_round.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

fn hash_atoms(atoms: &[KeyAtom], mix_round: u64) -> u64 {
    let mut h = FastHasher::with_seed(mix64(mix_round ^ 0x9E37_79B9_7F4A_7C15));
    mix_round.hash(&mut h);
    for atom in atoms {
        if atom.is_null() {
            0u8.hash(&mut h);
        } else {
            1u8.hash(&mut h);
            match atom {
                KeyAtom::Null => {}
                KeyAtom::Bool(b) => b.hash(&mut h),
                KeyAtom::I64(v) | KeyAtom::TimestampNs(v) => v.hash(&mut h),
                KeyAtom::F64(bits) => bits.hash(&mut h),
                KeyAtom::Decimal128(v) => v.hash(&mut h),
                KeyAtom::Date(d) => d.hash(&mut h),
                KeyAtom::Interval(iv) => iv.canonical_key().hash(&mut h),
                KeyAtom::Utf8(s) => s.hash(&mut h),
                KeyAtom::Binary(b) => b.hash(&mut h),
                KeyAtom::FixedBytes8(b) => b.as_slice().hash(&mut h),
                KeyAtom::FixedBytes16(b) => b.as_slice().hash(&mut h),
                KeyAtom::Scalar(sv) => hash_scalar_value(sv, &mut h),
            }
        }
    }
    mix64(h.finish() ^ mix_round.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

#[inline]
fn hash_single_null() -> u64 {
    let mut h = FastHasher::with_seed(mix64(0x9E37_79B9_7F4A_7C15));
    0u64.hash(&mut h);
    0u8.hash(&mut h);
    mix64(h.finish())
}

#[inline]
fn hash_single_i64(v: i64) -> u64 {
    let mut h = FastHasher::with_seed(mix64(0x9E37_79B9_7F4A_7C15));
    0u64.hash(&mut h);
    1u8.hash(&mut h);
    v.hash(&mut h);
    mix64(h.finish())
}

#[inline]
fn hash_single_utf8(s: &str) -> u64 {
    let mut h = FastHasher::with_seed(mix64(0x9E37_79B9_7F4A_7C15));
    0u64.hash(&mut h);
    1u8.hash(&mut h);
    s.hash(&mut h);
    mix64(h.finish())
}

fn compare_non_null_atoms(a: &KeyAtom, b: &KeyAtom, dt: &DataType) -> Result<Ordering, QueryError> {
    match (a, b) {
        (KeyAtom::Bool(x), KeyAtom::Bool(y)) => Ok(x.cmp(y)),
        (KeyAtom::I64(x), KeyAtom::I64(y)) | (KeyAtom::TimestampNs(x), KeyAtom::TimestampNs(y)) => {
            Ok(x.cmp(y))
        }
        (KeyAtom::F64(bx), KeyAtom::F64(by)) => {
            Ok(f64_cmp(f64::from_bits(*bx), f64::from_bits(*by)))
        }
        (KeyAtom::Decimal128(x), KeyAtom::Decimal128(y)) => {
            let DataType::Decimal128 { scale, .. } = dt else {
                return Ok(x.cmp(y));
            };
            compare_decimals(*x, *scale, *y, *scale)
        }
        (KeyAtom::Date(x), KeyAtom::Date(y)) => Ok(x.cmp(y)),
        (KeyAtom::Interval(x), KeyAtom::Interval(y)) => {
            Ok(x.canonical_key().cmp(&y.canonical_key()))
        }
        (KeyAtom::Utf8(x), KeyAtom::Utf8(y)) => Ok(x.cmp(y)),
        (KeyAtom::Binary(x), KeyAtom::Binary(y)) => Ok(x.cmp(y)),
        (KeyAtom::FixedBytes8(x), KeyAtom::FixedBytes8(y)) => Ok(x.cmp(y)),
        (KeyAtom::FixedBytes16(x), KeyAtom::FixedBytes16(y)) => Ok(x.cmp(y)),
        (KeyAtom::Scalar(x), KeyAtom::Scalar(y)) => compare_scalars_for_agg(x, y),
        _ => Err(QueryError::internal("mismatched key atom types")),
    }
}

fn compare_scalars_for_agg(a: &ScalarValue, b: &ScalarValue) -> Result<Ordering, QueryError> {
    match (a.is_null(), b.is_null()) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => return Ok(Ordering::Less),
        (false, true) => return Ok(Ordering::Greater),
        (false, false) => {}
    }
    match (a, b) {
        (ScalarValue::Bool(x), ScalarValue::Bool(y)) => Ok(x.cmp(y)),
        (ScalarValue::I64(x), ScalarValue::I64(y)) => Ok(x.cmp(y)),
        (ScalarValue::F64(x), ScalarValue::F64(y)) => Ok(f64_cmp(*x, *y)),
        (
            ScalarValue::Decimal128 {
                value: x,
                scale: s1,
                ..
            },
            ScalarValue::Decimal128 {
                value: y,
                scale: s2,
                ..
            },
        ) => compare_decimals(*x, *s1, *y, *s2),
        (ScalarValue::TimestampNs { value: x, .. }, ScalarValue::TimestampNs { value: y, .. }) => {
            Ok(x.cmp(y))
        }
        (ScalarValue::Date(x), ScalarValue::Date(y)) => Ok(x.cmp(y)),
        (ScalarValue::Interval(x), ScalarValue::Interval(y)) => {
            Ok(x.canonical_key().cmp(&y.canonical_key()))
        }
        (ScalarValue::Utf8(x), ScalarValue::Utf8(y)) => Ok(x.cmp(y)),
        (ScalarValue::Binary(x), ScalarValue::Binary(y)) => Ok(x.cmp(y)),
        (ScalarValue::FixedBytes8(x), ScalarValue::FixedBytes8(y)) => Ok(x.cmp(y)),
        (ScalarValue::FixedBytes16(x), ScalarValue::FixedBytes16(y)) => Ok(x.cmp(y)),
        (ScalarValue::List { values: va, .. }, ScalarValue::List { values: vb, .. }) => {
            for (ea, eb) in va.iter().zip(vb.iter()) {
                let ord = compare_scalars_for_agg(ea, eb)?;
                if ord != Ordering::Equal {
                    return Ok(ord);
                }
            }
            Ok(va.len().cmp(&vb.len()))
        }
        _ => Ok(Ordering::Equal),
    }
}

fn compare_order_keys(
    incoming_cols: &[&Column],
    row: usize,
    existing: &[KeyAtom],
    keys: &[SortKey],
) -> Result<Ordering, QueryError> {
    for (idx, key) in keys.iter().enumerate() {
        let Some(col) = incoming_cols.get(idx) else {
            continue;
        };
        let Some(ex) = existing.get(idx) else {
            continue;
        };
        let null_in = col.is_null(row);
        let null_ex = ex.is_null();
        match (null_in, null_ex) {
            (true, true) => continue,
            (true, false) => {
                return Ok(if key.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                });
            }
            (false, true) => {
                return Ok(if key.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                });
            }
            (false, false) => {}
        }
        let in_atom = read_key_atom(col, row);
        let dt = key.expr.data_type();
        let raw = compare_non_null_atoms(&in_atom, ex, &dt)?;
        let ord = if key.descending { raw.reverse() } else { raw };
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

fn compare_order_key_atoms(
    cand: &[KeyAtom],
    cur: &[KeyAtom],
    order_by: &[SortKey],
) -> Result<Ordering, QueryError> {
    for (idx, key) in order_by.iter().enumerate() {
        let Some(c_atom) = cand.get(idx) else {
            continue;
        };
        let Some(ex_atom) = cur.get(idx) else {
            continue;
        };
        let null_c = c_atom.is_null();
        let null_ex = ex_atom.is_null();
        match (null_c, null_ex) {
            (true, true) => continue,
            (true, false) => {
                return Ok(if key.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                });
            }
            (false, true) => {
                return Ok(if key.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                });
            }
            (false, false) => {}
        }
        let dt = key.expr.data_type();
        let raw = compare_non_null_atoms(c_atom, ex_atom, &dt)?;
        let ord = if key.descending { raw.reverse() } else { raw };
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

// ---------------------------------------------------------------------------
// Decimal helpers (matching `eval.rs`)
// ---------------------------------------------------------------------------

fn check_decimal_bounds(val: i128, precision: u8) -> Result<i128, QueryError> {
    if precision == 0 || precision > 38 {
        return Err(QueryError::failed("decimal precision out of range"));
    }
    let limit = 10u128.pow(u32::from(precision));
    if val.unsigned_abs() >= limit {
        return Err(QueryError::failed("decimal overflow"));
    }
    Ok(val)
}

fn i64_to_decimal(v: i64, precision: u8, scale: i8) -> Result<i128, QueryError> {
    let scaled = if scale >= 0 {
        let factor = 10i128
            .checked_pow(scale as u32)
            .ok_or_else(|| QueryError::failed("decimal scale overflow"))?;
        i128::from(v)
            .checked_mul(factor)
            .ok_or_else(|| QueryError::failed("decimal overflow"))?
    } else {
        let denom = 10i128
            .checked_pow(u32::from(scale.unsigned_abs()))
            .ok_or_else(|| QueryError::failed("decimal scale overflow"))?;
        i128::from(v) / denom
    };
    check_decimal_bounds(scaled, precision)
}

fn rescale_decimal(v: i128, s1: i8, p2: u8, s2: i8) -> Result<i128, QueryError> {
    let res = if s2 >= s1 {
        let diff = (s2 as i32 - s1 as i32) as u32;
        let factor = 10i128
            .checked_pow(diff)
            .ok_or_else(|| QueryError::failed("decimal scale overflow"))?;
        v.checked_mul(factor)
            .ok_or_else(|| QueryError::failed("decimal overflow"))?
    } else {
        let diff = (s1 as i32 - s2 as i32) as u32;
        let denom = 10u128
            .checked_pow(diff)
            .ok_or_else(|| QueryError::failed("decimal scale overflow"))?;
        let neg = v < 0;
        let abs = v.unsigned_abs();
        let mut q = abs / denom;
        let r = abs % denom;
        if r >= denom.div_ceil(2) {
            q = q
                .checked_add(1)
                .ok_or_else(|| QueryError::failed("decimal overflow"))?;
        }
        let mag = i128::try_from(q).map_err(|_| QueryError::failed("decimal overflow"))?;
        if neg {
            mag.checked_neg()
                .ok_or_else(|| QueryError::failed("decimal overflow"))?
        } else {
            mag
        }
    };
    check_decimal_bounds(res, p2)
}

fn decimal_avg_finalize(
    sum: i128,
    in_scale: i8,
    out_precision: u8,
    out_scale: i8,
    count: i64,
) -> Result<i128, QueryError> {
    if count <= 0 {
        return Err(QueryError::internal("invalid decimal avg count"));
    }
    let diff = (i32::from(out_scale) - i32::from(in_scale)) as u32;
    let factor = 10u128
        .checked_pow(diff)
        .ok_or_else(|| QueryError::failed("decimal scale overflow"))?;
    let neg = sum < 0;
    let (hi, lo) = u256_mul(sum.unsigned_abs(), factor);
    let denom = count as u128;
    let (mut q, rem) =
        u256_div_rem(hi, lo, denom).ok_or_else(|| QueryError::failed("decimal avg overflow"))?;
    if rem >= denom.div_ceil(2) {
        q = q
            .checked_add(1)
            .ok_or_else(|| QueryError::failed("decimal avg overflow"))?;
    }
    let mag = i128::try_from(q).map_err(|_| QueryError::failed("decimal avg overflow"))?;
    let signed = if neg {
        mag.checked_neg()
            .ok_or_else(|| QueryError::failed("decimal avg overflow"))?
    } else {
        mag
    };
    check_decimal_bounds(signed, out_precision)
}

fn u256_mul(a: u128, b: u128) -> (u128, u128) {
    let a_lo = a & 0xffff_ffff_ffff_ffff;
    let a_hi = a >> 64;
    let b_lo = b & 0xffff_ffff_ffff_ffff;
    let b_hi = b >> 64;

    let p0 = a_lo * b_lo;
    let p1 = a_lo * b_hi;
    let p2 = a_hi * b_lo;
    let p3 = a_hi * b_hi;

    let mid1 = (p0 >> 64) + (p1 & 0xffff_ffff_ffff_ffff) + (p2 & 0xffff_ffff_ffff_ffff);
    let lo = (p0 & 0xffff_ffff_ffff_ffff) | (mid1 << 64);
    let hi = p3 + (p1 >> 64) + (p2 >> 64) + (mid1 >> 64);
    (hi, lo)
}

fn u256_div_rem(hi: u128, lo: u128, d: u128) -> Option<(u128, u128)> {
    if d == 0 || hi >= d {
        return None;
    }
    let mut q = 0u128;
    let mut r = hi;
    for bit in (0..128).rev() {
        let r_high = r >> 127;
        r = (r << 1) | ((lo >> bit) & 1);
        if r_high != 0 || r >= d {
            r = r.wrapping_sub(d);
            q |= 1u128 << bit;
        }
    }
    Some((q, r))
}

// ---------------------------------------------------------------------------
// Accumulator specifications & states
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum AccKind {
    CountStar,
    Count,
    CountDistinct(DataType),
    SumI64,
    SumF64,
    SumDecimal {
        scale: i8,
    },
    SumCostDecimal(DataType),
    AvgFloat(DataType),
    AvgDecimal {
        in_scale: i8,
        out_precision: u8,
        out_scale: i8,
    },
    Min(DataType),
    Max(DataType),
    BoolOr,
    BoolAnd,
    ApproxPercentile {
        input_type: DataType,
        quantile: f64,
    },
    Percentile {
        input_type: DataType,
        quantile: f64,
    },
    ArrayAgg {
        input_type: DataType,
        distinct: bool,
    },
    FirstNonNullByOrder {
        value_type: DataType,
        order_by: Vec<SortKey>,
    },
    FirstByOrder {
        value_type: DataType,
        order_by: Vec<SortKey>,
    },
    TagUnion,
}

impl AccKind {
    fn output_field(&self, name: &str) -> Field {
        match self {
            Self::CountStar | Self::Count | Self::CountDistinct(_) => {
                Field::new(name, DataType::I64, false)
            }
            Self::SumI64 => Field::new(name, DataType::I64, true),
            Self::SumF64 => Field::new(name, DataType::F64, true),
            Self::SumDecimal { scale } => Field::new(
                name,
                DataType::Decimal128 {
                    precision: 38,
                    scale: *scale,
                },
                true,
            ),
            Self::SumCostDecimal(_) => Field::new(name, DataType::cost_decimal(), true),
            Self::AvgFloat(_) => Field::new(name, DataType::F64, true),
            Self::AvgDecimal {
                out_precision,
                out_scale,
                ..
            } => Field::new(
                name,
                DataType::Decimal128 {
                    precision: *out_precision,
                    scale: *out_scale,
                },
                true,
            ),
            Self::Min(dt) | Self::Max(dt) => Field::new(name, dt.clone(), true),
            Self::BoolOr | Self::BoolAnd => Field::new(name, DataType::Bool, true),
            Self::ApproxPercentile { .. } | Self::Percentile { .. } => {
                Field::new(name, DataType::F64, true)
            }
            Self::ArrayAgg { input_type, .. } => {
                Field::new(name, DataType::List(Box::new(input_type.clone())), true)
            }
            Self::FirstNonNullByOrder { value_type, .. }
            | Self::FirstByOrder { value_type, .. } => Field::new(name, value_type.clone(), true),
            Self::TagUnion => Field::new(name, DataType::List(Box::new(DataType::Utf8)), false),
        }
    }

    fn partial_fields(&self, agg_idx: usize) -> Vec<Field> {
        match self {
            Self::CountStar | Self::Count => {
                vec![Field::new(format!("a_{agg_idx}_cnt"), DataType::I64, false)]
            }
            Self::CountDistinct(dt) => vec![Field::new(
                format!("a_{agg_idx}_cd"),
                DataType::List(Box::new(dt.clone())),
                false,
            )],
            Self::SumI64 => vec![Field::new(format!("a_{agg_idx}_sum"), DataType::I64, true)],
            Self::SumF64 => vec![Field::new(format!("a_{agg_idx}_sum"), DataType::F64, true)],
            Self::SumDecimal { scale } => vec![Field::new(
                format!("a_{agg_idx}_sum"),
                DataType::Decimal128 {
                    precision: 38,
                    scale: *scale,
                },
                true,
            )],
            Self::SumCostDecimal(_) => vec![Field::new(
                format!("a_{agg_idx}_cost"),
                DataType::cost_decimal(),
                true,
            )],
            Self::AvgFloat(_) => vec![
                Field::new(format!("a_{agg_idx}_sum"), DataType::F64, true),
                Field::new(format!("a_{agg_idx}_cnt"), DataType::I64, false),
            ],
            Self::AvgDecimal { in_scale, .. } => vec![
                Field::new(
                    format!("a_{agg_idx}_sum"),
                    DataType::Decimal128 {
                        precision: 38,
                        scale: *in_scale,
                    },
                    true,
                ),
                Field::new(format!("a_{agg_idx}_cnt"), DataType::I64, false),
            ],
            Self::Min(dt) | Self::Max(dt) => {
                vec![Field::new(format!("a_{agg_idx}_mm"), dt.clone(), true)]
            }
            Self::BoolOr | Self::BoolAnd => {
                vec![Field::new(format!("a_{agg_idx}_b"), DataType::Bool, true)]
            }
            Self::ApproxPercentile { .. } => {
                vec![Field::new(
                    format!("a_{agg_idx}_dd"),
                    DataType::Binary,
                    false,
                )]
            }
            Self::Percentile { .. } => vec![Field::new(
                format!("a_{agg_idx}_pct"),
                DataType::List(Box::new(DataType::F64)),
                false,
            )],
            Self::ArrayAgg { input_type, .. } => vec![Field::new(
                format!("a_{agg_idx}_arr"),
                DataType::List(Box::new(input_type.clone())),
                true,
            )],
            Self::FirstNonNullByOrder {
                value_type,
                order_by,
            } => {
                let mut fields = Vec::with_capacity(1 + order_by.len());
                fields.push(Field::new(
                    format!("a_{agg_idx}_val"),
                    value_type.clone(),
                    true,
                ));
                for (k_idx, key) in order_by.iter().enumerate() {
                    fields.push(Field::new(
                        format!("a_{agg_idx}_k_{k_idx}"),
                        key.expr.data_type(),
                        true,
                    ));
                }
                fields
            }
            Self::FirstByOrder {
                value_type,
                order_by,
            } => {
                let mut fields = Vec::with_capacity(2 + order_by.len());
                fields.push(Field::new(
                    format!("a_{agg_idx}_has"),
                    DataType::Bool,
                    false,
                ));
                fields.push(Field::new(
                    format!("a_{agg_idx}_val"),
                    value_type.clone(),
                    true,
                ));
                for (k_idx, key) in order_by.iter().enumerate() {
                    fields.push(Field::new(
                        format!("a_{agg_idx}_k_{k_idx}"),
                        key.expr.data_type(),
                        true,
                    ));
                }
                fields
            }
            Self::TagUnion => vec![Field::new(
                format!("a_{agg_idx}_tags"),
                DataType::List(Box::new(DataType::Utf8)),
                false,
            )],
        }
    }

    fn partial_col_count(&self) -> usize {
        match self {
            Self::AvgFloat(_) | Self::AvgDecimal { .. } => 2,
            Self::FirstNonNullByOrder { order_by, .. } => 1 + order_by.len(),
            Self::FirstByOrder { order_by, .. } => 2 + order_by.len(),
            _ => 1,
        }
    }

    fn make_state(&self) -> AccState {
        match self {
            Self::CountStar | Self::Count => AccState::Count(0),
            Self::CountDistinct(dt) => match dt {
                DataType::FixedBytes16 => AccState::CountDistinctFixed16 {
                    set: FastHashSet::default(),
                },
                DataType::Utf8 => AccState::CountDistinctUtf8 {
                    set: FastHashSet::default(),
                    heap_bytes: 0,
                },
                _ => AccState::CountDistinct {
                    set: FastHashSet::default(),
                    heap_bytes: 0,
                },
            },
            Self::SumI64 => AccState::SumI64(None),
            Self::SumF64 => AccState::SumF64(None),
            Self::SumDecimal { .. } => AccState::SumDecimal(None),
            Self::SumCostDecimal(_) => AccState::SumCostDecimal(None),
            Self::AvgFloat(_) => AccState::AvgFloat { sum: 0.0, count: 0 },
            Self::AvgDecimal { .. } => AccState::AvgDecimal { sum: 0, count: 0 },
            Self::Min(_) => AccState::Min(None),
            Self::Max(_) => AccState::Max(None),
            Self::BoolOr => AccState::BoolOr(None),
            Self::BoolAnd => AccState::BoolAnd(None),
            Self::ApproxPercentile { .. } => AccState::ApproxPercentile(DdSketch::new()),
            Self::Percentile { .. } => AccState::Percentile(Vec::new()),
            Self::ArrayAgg { distinct, .. } => AccState::ArrayAgg {
                seen_any: false,
                values: Vec::new(),
                set: distinct.then(FastHashSet::default),
                heap_bytes: 0,
            },
            Self::FirstNonNullByOrder { .. } => AccState::FirstNonNullByOrder {
                best: None,
                heap_bytes: 0,
            },
            Self::FirstByOrder { .. } => AccState::FirstByOrder {
                best: None,
                heap_bytes: 0,
            },
            Self::TagUnion => AccState::TagUnion {
                tags: BTreeSet::new(),
                heap_bytes: 0,
            },
        }
    }
}

#[derive(Clone)]
enum AccState {
    Count(i64),
    CountDistinct {
        set: FastHashSet<KeyAtom>,
        heap_bytes: usize,
    },
    CountDistinctFixed16 {
        set: FastHashSet<[u8; 16]>,
    },
    CountDistinctUtf8 {
        set: FastHashSet<String>,
        heap_bytes: usize,
    },
    CountDistinctFinal(i64),
    SumI64(Option<i64>),
    SumF64(Option<f64>),
    SumDecimal(Option<i128>),
    SumCostDecimal(Option<i128>),
    AvgFloat {
        sum: f64,
        count: i64,
    },
    AvgDecimal {
        sum: i128,
        count: i64,
    },
    Min(Option<KeyAtom>),
    Max(Option<KeyAtom>),
    BoolOr(Option<bool>),
    BoolAnd(Option<bool>),
    ApproxPercentile(DdSketch),
    Percentile(Vec<f64>),
    ArrayAgg {
        seen_any: bool,
        values: Vec<KeyAtom>,
        set: Option<FastHashSet<KeyAtom>>,
        heap_bytes: usize,
    },
    FirstNonNullByOrder {
        best: Option<(KeyAtom, Vec<KeyAtom>)>,
        heap_bytes: usize,
    },
    FirstByOrder {
        best: Option<(KeyAtom, Vec<KeyAtom>)>,
        heap_bytes: usize,
    },
    TagUnion {
        tags: BTreeSet<String>,
        heap_bytes: usize,
    },
}

impl AccState {
    fn has_non_empty_distinct(&self) -> bool {
        match self {
            Self::CountDistinct { set, .. } => !set.is_empty(),
            Self::CountDistinctFixed16 { set } => !set.is_empty(),
            Self::CountDistinctUtf8 { set, .. } => !set.is_empty(),
            _ => false,
        }
    }

    fn spillable_heap_bytes(&self) -> usize {
        match self {
            Self::CountDistinct { set, heap_bytes } => {
                set.capacity() * (size_of::<KeyAtom>() + 8) + *heap_bytes
            }
            Self::CountDistinctFixed16 { set } => set.capacity() * (size_of::<[u8; 16]>() + 8),
            Self::CountDistinctUtf8 { set, heap_bytes } => {
                set.capacity() * (size_of::<String>() + 8) + *heap_bytes
            }
            Self::Min(Some(k)) | Self::Max(Some(k)) => k.heap_bytes(),
            Self::ApproxPercentile(sk) => sk.heap_bytes(),
            Self::FirstNonNullByOrder { best, heap_bytes }
            | Self::FirstByOrder { best, heap_bytes } => {
                best.as_ref()
                    .map_or(0, |(_, ks)| ks.capacity() * size_of::<KeyAtom>())
                    + *heap_bytes
            }
            Self::TagUnion { heap_bytes, .. } => *heap_bytes,
            _ => 0,
        }
    }

    fn unspillable_heap_bytes(&self) -> usize {
        match self {
            Self::Percentile(v) => v.capacity() * size_of::<f64>(),
            Self::ArrayAgg {
                values,
                set,
                heap_bytes,
                ..
            } => {
                values.capacity() * size_of::<KeyAtom>()
                    + set
                        .as_ref()
                        .map_or(0, |s| s.capacity() * (size_of::<KeyAtom>() + 8))
                    + *heap_bytes
            }
            _ => 0,
        }
    }

    /// Upper-bound additional `(spillable, unspillable)` bytes that folding `row` could allocate.
    fn estimate_fold_growth(
        &self,
        kind: &AccKind,
        inputs: &[&Column],
        row: usize,
    ) -> (usize, usize) {
        match (self, kind) {
            (Self::CountDistinct { set, .. }, _) => {
                let col = inputs[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    let item = col_row_heap_estimate(col, row);
                    let table_growth = hashset_growth_slots(set.len(), set.capacity(), 1)
                        .saturating_mul(size_of::<KeyAtom>() + 8);
                    (item.saturating_add(table_growth), 0)
                }
            }
            (Self::CountDistinctFixed16 { set }, _) => {
                let col = inputs[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    let table_growth = hashset_growth_slots(set.len(), set.capacity(), 1)
                        .saturating_mul(size_of::<[u8; 16]>() + 8);
                    (table_growth, 0)
                }
            }
            (Self::CountDistinctUtf8 { set, .. }, _) => match read_str(inputs[0], row) {
                None => (0, 0),
                Some(s) if set.contains(s) => (0, 0),
                Some(s) => {
                    let table_growth = hashset_growth_slots(set.len(), set.capacity(), 1)
                        .saturating_mul(size_of::<String>() + 8);
                    (s.len().saturating_add(table_growth), 0)
                }
            },
            (Self::Min(_) | Self::Max(_), _) => {
                let col = inputs[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    (col_row_heap_estimate(col, row), 0)
                }
            }
            (Self::ApproxPercentile(sk), AccKind::ApproxPercentile { input_type, .. }) => {
                let bytes = read_numeric_as_f64(inputs[0], row, input_type)
                    .map_or(0, |v| sk.estimate_add_growth(v));
                (bytes, 0)
            }
            (Self::Percentile(vals), _) => {
                let col = inputs[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    let vec_growth = vec_growth_slots(vals.len(), vals.capacity(), 1)
                        .saturating_mul(size_of::<f64>());
                    (0, vec_growth)
                }
            }
            (Self::ArrayAgg { values, set, .. }, _) => {
                let col = inputs[0];
                let item = if col.is_null(row) {
                    0
                } else {
                    col_row_heap_estimate(col, row)
                };
                let item_heap = if set.is_some() {
                    item.saturating_mul(2)
                } else {
                    item
                };
                let vec_growth = vec_growth_slots(values.len(), values.capacity(), 1)
                    .saturating_mul(size_of::<KeyAtom>());
                let set_growth = set.as_ref().map_or(0, |s| {
                    hashset_growth_slots(s.len(), s.capacity(), 1)
                        .saturating_mul(size_of::<KeyAtom>() + 8)
                });
                (
                    0,
                    item_heap
                        .saturating_add(vec_growth)
                        .saturating_add(set_growth),
                )
            }
            (Self::FirstNonNullByOrder { .. }, AccKind::FirstNonNullByOrder { order_by, .. }) => {
                let val_col = inputs[0];
                if val_col.is_null(row) {
                    (0, 0)
                } else {
                    (
                        estimate_first_by_order_bytes(val_col, &inputs[1..], row, order_by.len()),
                        0,
                    )
                }
            }
            (Self::FirstByOrder { .. }, AccKind::FirstByOrder { order_by, .. }) => (
                estimate_first_by_order_bytes(inputs[0], &inputs[1..], row, order_by.len()),
                0,
            ),
            (Self::TagUnion { .. }, _) => {
                let col = inputs[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    let mut est = 0usize;
                    if let Some(lref) = eval::list_ref_at(col, row) {
                        let n = list_ref_len(lref);
                        for i in 0..n {
                            if let Some(s) = list_ref_elem(lref, i).read_str() {
                                est = est.saturating_add(s.len() + 48);
                            }
                        }
                    }
                    (est, 0)
                }
            }
            _ => (0, 0),
        }
    }

    /// Upper-bound additional `(spillable, unspillable)` bytes that merging `partial_cols[row]` could allocate.
    fn estimate_merge_growth(&self, partial_cols: &[&Column], row: usize) -> (usize, usize) {
        match self {
            Self::CountDistinct { set, .. } => {
                let col = partial_cols[0];
                if col.is_null(row) {
                    (0, 0)
                } else if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    if n == 0 {
                        (0, 0)
                    } else {
                        let table_growth = hashset_growth_slots(set.len(), set.capacity(), n)
                            .saturating_mul(size_of::<KeyAtom>() + 8);
                        (
                            col_row_heap_estimate(col, row).saturating_add(table_growth),
                            0,
                        )
                    }
                } else {
                    (0, 0)
                }
            }
            Self::CountDistinctFixed16 { set } => {
                let col = partial_cols[0];
                if col.is_null(row) {
                    (0, 0)
                } else if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    if n == 0 {
                        (0, 0)
                    } else {
                        let table_growth = hashset_growth_slots(set.len(), set.capacity(), n)
                            .saturating_mul(size_of::<[u8; 16]>() + 8);
                        (table_growth, 0)
                    }
                } else {
                    (0, 0)
                }
            }
            Self::CountDistinctUtf8 { set, .. } => {
                let col = partial_cols[0];
                if col.is_null(row) {
                    (0, 0)
                } else if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    if n == 0 {
                        (0, 0)
                    } else {
                        let mut item_bytes = 0usize;
                        for i in 0..n {
                            if let Some(s) = list_ref_elem(lref, i).read_str() {
                                item_bytes = item_bytes.saturating_add(s.len());
                            }
                        }
                        let table_growth = hashset_growth_slots(set.len(), set.capacity(), n)
                            .saturating_mul(size_of::<String>() + 8);
                        (item_bytes.saturating_add(table_growth), 0)
                    }
                } else {
                    (0, 0)
                }
            }
            Self::Min(_) | Self::Max(_) => {
                let col = partial_cols[0];
                if col.is_null(row) {
                    (0, 0)
                } else {
                    (col_row_heap_estimate(col, row), 0)
                }
            }
            Self::ApproxPercentile(sk) => {
                let col = partial_cols[0];
                let Some(b) = eval::read_bytes(col, row) else {
                    return (0, 0);
                };
                if b.len() < DDSKETCH_HEADER_BYTES {
                    return (0, 0);
                }
                let Ok(pos_bytes) = b[25..29].try_into() else {
                    return (0, 0);
                };
                let Ok(neg_bytes) = b[29..33].try_into() else {
                    return (0, 0);
                };
                let pos_len = u32::from_le_bytes(pos_bytes) as usize;
                let neg_len = u32::from_le_bytes(neg_bytes) as usize;
                let Some(total_buckets) = pos_len.checked_add(neg_len) else {
                    return (0, 0);
                };
                if total_buckets > DDSKETCH_MAX_BUCKETS {
                    return (0, 0);
                }
                let Some(expected_len) = total_buckets
                    .checked_mul(12)
                    .and_then(|n| n.checked_add(DDSKETCH_HEADER_BYTES))
                else {
                    return (0, 0);
                };
                if b.len() != expected_len {
                    return (0, 0);
                }
                let pos_delta =
                    sk.pos
                        .estimate_merge_wire_growth(b, DDSKETCH_HEADER_BYTES, pos_len);
                let neg_delta = sk.neg.estimate_merge_wire_growth(
                    b,
                    DDSKETCH_HEADER_BYTES + pos_len * 12,
                    neg_len,
                );
                (pos_delta.saturating_add(neg_delta), 0)
            }
            Self::Percentile(vals) => {
                let col = partial_cols[0];
                if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    let vec_growth = vec_growth_slots(vals.len(), vals.capacity(), n)
                        .saturating_mul(size_of::<f64>());
                    (0, vec_growth)
                } else {
                    (0, 0)
                }
            }
            Self::ArrayAgg { values, set, .. } => {
                let col = partial_cols[0];
                if col.is_null(row) {
                    (0, 0)
                } else if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    if n == 0 {
                        (0, 0)
                    } else {
                        let item = col_row_heap_estimate(col, row);
                        let item_heap = if set.is_some() {
                            item.saturating_mul(2)
                        } else {
                            item
                        };
                        let vec_growth = vec_growth_slots(values.len(), values.capacity(), n)
                            .saturating_mul(size_of::<KeyAtom>());
                        let set_growth = set.as_ref().map_or(0, |s| {
                            hashset_growth_slots(s.len(), s.capacity(), n)
                                .saturating_mul(size_of::<KeyAtom>() + 8)
                        });
                        (
                            0,
                            item_heap
                                .saturating_add(vec_growth)
                                .saturating_add(set_growth),
                        )
                    }
                } else {
                    (0, 0)
                }
            }
            Self::FirstNonNullByOrder { .. } => {
                let val_col = partial_cols[0];
                if val_col.is_null(row) {
                    (0, 0)
                } else {
                    (
                        estimate_first_by_order_bytes(
                            val_col,
                            &partial_cols[1..],
                            row,
                            partial_cols.len().saturating_sub(1),
                        ),
                        0,
                    )
                }
            }
            Self::FirstByOrder { .. } => {
                if read_bool(partial_cols[0], row) != Some(true) {
                    (0, 0)
                } else {
                    (
                        estimate_first_by_order_bytes(
                            partial_cols[1],
                            &partial_cols[2..],
                            row,
                            partial_cols.len().saturating_sub(2),
                        ),
                        0,
                    )
                }
            }
            Self::TagUnion { .. } => {
                let col = partial_cols[0];
                if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    let mut est = 0usize;
                    for i in 0..n {
                        if let Some(s) = list_ref_elem(lref, i).read_str() {
                            est = est.saturating_add(s.len() + 48);
                        }
                    }
                    (est, 0)
                } else {
                    (0, 0)
                }
            }
            _ => (0, 0),
        }
    }

    /// Conservative upper-bound `(spillable_delta, unspillable_delta)` for merging `other` directly into `self`.
    fn estimate_merge_state_growth(&self, other: &Self) -> (usize, usize) {
        match (self, other) {
            (
                Self::CountDistinct { set, .. },
                Self::CountDistinct {
                    set: other_set,
                    heap_bytes: other_heap,
                },
            ) => {
                if other_set.is_empty() {
                    (0, 0)
                } else {
                    let min_len = set.len().min(other_set.len());
                    let max_cap = set.capacity().max(other_set.capacity());
                    let max_len = set.len().max(other_set.len());
                    let cap_delta = max_cap.saturating_sub(set.capacity())
                        + hashset_growth_slots(max_len, max_cap, min_len);
                    (
                        cap_delta
                            .saturating_mul(size_of::<KeyAtom>() + 8)
                            .saturating_add(*other_heap),
                        0,
                    )
                }
            }
            (Self::CountDistinctFixed16 { set }, Self::CountDistinctFixed16 { set: other_set }) => {
                if other_set.is_empty() {
                    (0, 0)
                } else {
                    let min_len = set.len().min(other_set.len());
                    let max_cap = set.capacity().max(other_set.capacity());
                    let max_len = set.len().max(other_set.len());
                    let cap_delta = max_cap.saturating_sub(set.capacity())
                        + hashset_growth_slots(max_len, max_cap, min_len);
                    (cap_delta.saturating_mul(size_of::<[u8; 16]>() + 8), 0)
                }
            }
            (
                Self::CountDistinctUtf8 { set, .. },
                Self::CountDistinctUtf8 {
                    set: other_set,
                    heap_bytes: other_heap,
                },
            ) => {
                if other_set.is_empty() {
                    (0, 0)
                } else {
                    let min_len = set.len().min(other_set.len());
                    let max_cap = set.capacity().max(other_set.capacity());
                    let max_len = set.len().max(other_set.len());
                    let cap_delta = max_cap.saturating_sub(set.capacity())
                        + hashset_growth_slots(max_len, max_cap, min_len);
                    (
                        cap_delta
                            .saturating_mul(size_of::<String>() + 8)
                            .saturating_add(*other_heap),
                        0,
                    )
                }
            }
            (Self::Min(cur), Self::Min(other_best)) | (Self::Max(cur), Self::Max(other_best)) => {
                match other_best {
                    None => (0, 0),
                    Some(k) => {
                        let cur_b = cur.as_ref().map_or(0, KeyAtom::heap_bytes);
                        (k.heap_bytes().saturating_sub(cur_b), 0)
                    }
                }
            }
            (Self::ApproxPercentile(sk), Self::ApproxPercentile(other_sk)) => {
                if other_sk.total_count == 0 {
                    (0, 0)
                } else if sk.total_count == 0 {
                    (other_sk.heap_bytes(), 0)
                } else {
                    let pos_delta = sk.pos.estimate_merge_store_growth(&other_sk.pos);
                    let neg_delta = sk.neg.estimate_merge_store_growth(&other_sk.neg);
                    (pos_delta.saturating_add(neg_delta), 0)
                }
            }
            (Self::Percentile(vals), Self::Percentile(other_vals)) => {
                if other_vals.is_empty() {
                    (0, 0)
                } else {
                    let min_len = vals.len().min(other_vals.len());
                    let max_cap = vals.capacity().max(other_vals.capacity());
                    let max_len = vals.len().max(other_vals.len());
                    let cap_delta = max_cap.saturating_sub(vals.capacity())
                        + vec_growth_slots(max_len, max_cap, min_len);
                    (0, cap_delta.saturating_mul(size_of::<f64>()))
                }
            }
            (
                Self::ArrayAgg { values, set, .. },
                Self::ArrayAgg {
                    values: other_values,
                    set: other_set,
                    heap_bytes: other_heap,
                    ..
                },
            ) => {
                if other_values.is_empty() {
                    (0, 0)
                } else {
                    match (set, other_set) {
                        (None, None) => {
                            let v_delta = if values.is_empty() {
                                other_values.capacity() * size_of::<KeyAtom>()
                            } else {
                                vec_growth_slots(
                                    values.len(),
                                    values.capacity(),
                                    other_values.len(),
                                )
                                .saturating_mul(size_of::<KeyAtom>())
                            };
                            (0, v_delta.saturating_add(*other_heap))
                        }
                        (Some(s), Some(os)) => {
                            let min_len = values.len().min(other_values.len());
                            let max_v_cap = values.capacity().max(other_values.capacity());
                            let max_v_len = values.len().max(other_values.len());
                            let v_delta = (max_v_cap.saturating_sub(values.capacity())
                                + vec_growth_slots(max_v_len, max_v_cap, min_len))
                            .saturating_mul(size_of::<KeyAtom>());
                            let max_s_cap = s.capacity().max(os.capacity());
                            let max_s_len = s.len().max(os.len());
                            let s_delta = (max_s_cap.saturating_sub(s.capacity())
                                + hashset_growth_slots(
                                    max_s_len,
                                    max_s_cap,
                                    s.len().min(os.len()),
                                ))
                            .saturating_mul(size_of::<KeyAtom>() + 8);
                            (
                                0,
                                v_delta.saturating_add(s_delta).saturating_add(*other_heap),
                            )
                        }
                        _ => (0, 0),
                    }
                }
            }
            (
                Self::FirstNonNullByOrder { .. },
                Self::FirstNonNullByOrder {
                    best: other_best,
                    heap_bytes: other_heap,
                },
            )
            | (
                Self::FirstByOrder { .. },
                Self::FirstByOrder {
                    best: other_best,
                    heap_bytes: other_heap,
                },
            ) => match other_best {
                None => (0, 0),
                Some((_, other_ks)) => {
                    let other_total = other_ks
                        .capacity()
                        .saturating_mul(size_of::<KeyAtom>())
                        .saturating_add(*other_heap);
                    (other_total.saturating_sub(self.spillable_heap_bytes()), 0)
                }
            },
            (
                Self::TagUnion { .. },
                Self::TagUnion {
                    tags: other_tags,
                    heap_bytes: other_heap,
                },
            ) => {
                if other_tags.is_empty() {
                    (0, 0)
                } else {
                    (*other_heap, 0)
                }
            }
            _ => (0, 0),
        }
    }

    fn fold_row(
        &mut self,
        kind: &AccKind,
        inputs: &[&Column],
        row: usize,
    ) -> Result<(), QueryError> {
        match (self, kind) {
            (Self::Count(cnt), AccKind::CountStar) => {
                *cnt = cnt
                    .checked_add(1)
                    .ok_or_else(|| QueryError::failed("count overflow"))?;
            }
            (Self::Count(cnt), AccKind::Count) => {
                if !inputs[0].is_null(row) {
                    *cnt = cnt
                        .checked_add(1)
                        .ok_or_else(|| QueryError::failed("count overflow"))?;
                }
            }
            (Self::CountDistinct { set, heap_bytes }, AccKind::CountDistinct(_)) => {
                let col = inputs[0];
                if !col.is_null(row) {
                    let atom = read_key_atom(col, row);
                    let b = atom.heap_bytes();
                    if set.insert(atom) {
                        *heap_bytes += b;
                    }
                }
            }
            (Self::CountDistinctFixed16 { set }, AccKind::CountDistinct(_)) => {
                let col = inputs[0];
                if let Column::Flat(fc) = col {
                    if !fc.is_null(row) {
                        let v = if let FlatData::FixedBytes16(vals) = fc.data() {
                            vals[row]
                        } else {
                            let bytes = eval::read_bytes(col, row).ok_or_else(|| {
                                QueryError::internal("expected FixedBytes16 value")
                            })?;
                            <[u8; 16]>::try_from(bytes).map_err(|_| {
                                QueryError::internal("expected 16-byte FixedBytes16")
                            })?
                        };
                        set.insert(v);
                    }
                } else if !col.is_null(row) {
                    let bytes = eval::read_bytes(col, row)
                        .ok_or_else(|| QueryError::internal("expected FixedBytes16 value"))?;
                    let v = <[u8; 16]>::try_from(bytes)
                        .map_err(|_| QueryError::internal("expected 16-byte FixedBytes16"))?;
                    set.insert(v);
                }
            }
            (Self::CountDistinctUtf8 { set, heap_bytes }, AccKind::CountDistinct(_)) => {
                if let Some(s) = read_str(inputs[0], row)
                    && !set.contains(s)
                {
                    *heap_bytes += s.len();
                    set.insert(s.to_owned());
                }
            }
            (Self::SumI64(acc), AccKind::SumI64) => {
                if let Some(v) = read_i64(inputs[0], row) {
                    *acc = Some(match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("integer sum overflow"))?,
                        None => v,
                    });
                }
            }
            (Self::SumF64(acc), AccKind::SumF64) => {
                if let Some(v) = read_f64(inputs[0], row) {
                    *acc = Some(match *acc {
                        Some(cur) => cur + v,
                        None => v,
                    });
                }
            }
            (Self::SumDecimal(acc), AccKind::SumDecimal { .. }) => {
                if let Some(v) = read_decimal(inputs[0], row) {
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("decimal sum overflow"))?,
                        None => v,
                    };
                    *acc = Some(check_decimal_bounds(next, 38)?);
                }
            }
            (Self::SumCostDecimal(acc), AccKind::SumCostDecimal(in_dt)) => {
                let col = inputs[0];
                if !col.is_null(row) {
                    let scaled = read_cost_decimal_value(col, row, in_dt)?;
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(scaled)
                            .ok_or_else(|| QueryError::failed("cost decimal sum overflow"))?,
                        None => scaled,
                    };
                    *acc = Some(check_decimal_bounds(next, COST_DECIMAL_PRECISION)?);
                }
            }
            (Self::AvgFloat { sum, count }, AccKind::AvgFloat(in_dt)) => {
                if let Some(v) = read_numeric_as_f64(inputs[0], row, in_dt) {
                    *sum += v;
                    *count += 1;
                }
            }
            (Self::AvgDecimal { sum, count }, AccKind::AvgDecimal { .. }) => {
                if let Some(v) = read_decimal(inputs[0], row) {
                    let next = sum
                        .checked_add(v)
                        .ok_or_else(|| QueryError::failed("decimal avg sum overflow"))?;
                    *sum = check_decimal_bounds(next, 38)?;
                    *count += 1;
                }
            }
            (Self::Min(best), AccKind::Min(dt)) => {
                let col = inputs[0];
                if !col.is_null(row) {
                    let cand = read_key_atom(col, row);
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Less,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::Max(best), AccKind::Max(dt)) => {
                let col = inputs[0];
                if !col.is_null(row) {
                    let cand = read_key_atom(col, row);
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Greater,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::BoolOr(acc), AccKind::BoolOr) => {
                if let Some(b) = read_bool(inputs[0], row) {
                    *acc = Some(acc.unwrap_or(false) || b);
                }
            }
            (Self::BoolAnd(acc), AccKind::BoolAnd) => {
                if let Some(b) = read_bool(inputs[0], row) {
                    *acc = Some(acc.unwrap_or(true) && b);
                }
            }
            (Self::ApproxPercentile(sketch), AccKind::ApproxPercentile { input_type, .. }) => {
                if let Some(v) = read_numeric_as_f64(inputs[0], row, input_type) {
                    sketch.add(v);
                }
            }
            (Self::Percentile(values), AccKind::Percentile { input_type, .. }) => {
                if let Some(v) = read_numeric_as_f64(inputs[0], row, input_type) {
                    values.push(v);
                }
            }
            (
                Self::ArrayAgg {
                    seen_any,
                    values,
                    set,
                    heap_bytes,
                },
                AccKind::ArrayAgg { .. },
            ) => {
                *seen_any = true;
                let atom = read_key_atom(inputs[0], row);
                if let Some(distinct_set) = set {
                    if distinct_set.insert(atom.clone()) {
                        *heap_bytes += atom.heap_bytes() * 2;
                        values.push(atom);
                    }
                } else {
                    *heap_bytes += atom.heap_bytes();
                    values.push(atom);
                }
            }
            (
                Self::FirstNonNullByOrder { best, heap_bytes },
                AccKind::FirstNonNullByOrder { order_by, .. },
            ) => {
                let val_col = inputs[0];
                if !val_col.is_null(row) {
                    update_first_by_order(best, heap_bytes, val_col, &inputs[1..], row, order_by)?;
                }
            }
            (Self::FirstByOrder { best, heap_bytes }, AccKind::FirstByOrder { order_by, .. }) => {
                update_first_by_order(best, heap_bytes, inputs[0], &inputs[1..], row, order_by)?;
            }
            (Self::TagUnion { tags, heap_bytes }, AccKind::TagUnion) => {
                let col = inputs[0];
                if let Some(lref) = eval::list_ref_at(col, row) {
                    let n = list_ref_len(lref);
                    for i in 0..n {
                        if let Some(s) = list_ref_elem(lref, i).read_str()
                            && !tags.contains(s)
                        {
                            *heap_bytes += s.len() + 32;
                            tags.insert(s.to_owned());
                        }
                    }
                }
            }
            _ => return Err(QueryError::internal("accumulator kind mismatch")),
        }
        Ok(())
    }

    fn merge_row(
        &mut self,
        kind: &AccKind,
        partial_cols: &[&Column],
        row: usize,
    ) -> Result<(), QueryError> {
        match (self, kind) {
            (Self::Count(cnt), AccKind::CountStar | AccKind::Count) => {
                let add = read_i64(partial_cols[0], row).unwrap_or(0);
                *cnt = cnt
                    .checked_add(add)
                    .ok_or_else(|| QueryError::failed("count overflow"))?;
            }
            (Self::CountDistinct { set, heap_bytes }, AccKind::CountDistinct(_)) => {
                if let Some(lref) = eval::list_ref_at(partial_cols[0], row) {
                    let n = list_ref_len(lref);
                    for i in 0..n {
                        let elem = list_ref_elem(lref, i);
                        if !elem.is_null() {
                            let atom = elem_ref_to_key_atom(elem);
                            let b = atom.heap_bytes();
                            if set.insert(atom) {
                                *heap_bytes += b;
                            }
                        }
                    }
                }
            }
            (Self::CountDistinctFixed16 { set }, AccKind::CountDistinct(_)) => {
                if let Some(lref) = eval::list_ref_at(partial_cols[0], row) {
                    let n = list_ref_len(lref);
                    for i in 0..n {
                        let elem = list_ref_elem(lref, i);
                        if !elem.is_null() {
                            let bytes = elem.read_bytes().ok_or_else(|| {
                                QueryError::internal("expected FixedBytes16 element")
                            })?;
                            let v = <[u8; 16]>::try_from(bytes).map_err(|_| {
                                QueryError::internal("expected 16-byte FixedBytes16 element")
                            })?;
                            set.insert(v);
                        }
                    }
                }
            }
            (Self::CountDistinctUtf8 { set, heap_bytes }, AccKind::CountDistinct(_)) => {
                if let Some(lref) = eval::list_ref_at(partial_cols[0], row) {
                    let n = list_ref_len(lref);
                    for i in 0..n {
                        let elem = list_ref_elem(lref, i);
                        if let Some(s) = elem.read_str()
                            && !set.contains(s)
                        {
                            *heap_bytes += s.len();
                            set.insert(s.to_owned());
                        }
                    }
                }
            }
            (Self::SumI64(acc), AccKind::SumI64) => {
                if let Some(v) = read_i64(partial_cols[0], row) {
                    *acc = Some(match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("integer sum overflow"))?,
                        None => v,
                    });
                }
            }
            (Self::SumF64(acc), AccKind::SumF64) => {
                if let Some(v) = read_f64(partial_cols[0], row) {
                    *acc = Some(match *acc {
                        Some(cur) => cur + v,
                        None => v,
                    });
                }
            }
            (Self::SumDecimal(acc), AccKind::SumDecimal { .. }) => {
                if let Some(v) = read_decimal(partial_cols[0], row) {
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("decimal sum overflow"))?,
                        None => v,
                    };
                    *acc = Some(check_decimal_bounds(next, 38)?);
                }
            }
            (Self::SumCostDecimal(acc), AccKind::SumCostDecimal(_)) => {
                if let Some(v) = read_decimal(partial_cols[0], row) {
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("cost decimal sum overflow"))?,
                        None => v,
                    };
                    *acc = Some(check_decimal_bounds(next, COST_DECIMAL_PRECISION)?);
                }
            }
            (Self::AvgFloat { sum, count }, AccKind::AvgFloat(_)) => {
                let c = read_i64(partial_cols[1], row).unwrap_or(0);
                if c > 0 {
                    let s = read_f64(partial_cols[0], row).unwrap_or(0.0);
                    *sum += s;
                    *count += c;
                }
            }
            (Self::AvgDecimal { sum, count }, AccKind::AvgDecimal { .. }) => {
                let c = read_i64(partial_cols[1], row).unwrap_or(0);
                if c > 0 {
                    let s = read_decimal(partial_cols[0], row).unwrap_or(0);
                    let next = sum
                        .checked_add(s)
                        .ok_or_else(|| QueryError::failed("decimal avg sum overflow"))?;
                    *sum = check_decimal_bounds(next, 38)?;
                    *count += c;
                }
            }
            (Self::Min(best), AccKind::Min(dt)) => {
                let col = partial_cols[0];
                if !col.is_null(row) {
                    let cand = read_key_atom(col, row);
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Less,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::Max(best), AccKind::Max(dt)) => {
                let col = partial_cols[0];
                if !col.is_null(row) {
                    let cand = read_key_atom(col, row);
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Greater,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::BoolOr(acc), AccKind::BoolOr) => {
                if let Some(b) = read_bool(partial_cols[0], row) {
                    *acc = Some(acc.unwrap_or(false) || b);
                }
            }
            (Self::BoolAnd(acc), AccKind::BoolAnd) => {
                if let Some(b) = read_bool(partial_cols[0], row) {
                    *acc = Some(acc.unwrap_or(true) && b);
                }
            }
            (Self::ApproxPercentile(sketch), AccKind::ApproxPercentile { .. }) => {
                let bytes = eval::read_bytes(partial_cols[0], row)
                    .ok_or_else(|| QueryError::internal("missing DDSketch partial bytes"))?;
                let other = DdSketch::from_bytes(bytes)?;
                sketch.merge(&other);
            }
            (Self::Percentile(values), AccKind::Percentile { .. }) => {
                if let Some(lref) = eval::list_ref_at(partial_cols[0], row) {
                    let n = list_ref_len(lref);
                    values.reserve(n);
                    for i in 0..n {
                        if let Some(v) = list_ref_elem(lref, i).read_f64() {
                            values.push(v);
                        }
                    }
                }
            }
            (
                Self::ArrayAgg {
                    seen_any,
                    values,
                    set,
                    heap_bytes,
                },
                AccKind::ArrayAgg { .. },
            ) => {
                let col = partial_cols[0];
                if !col.is_null(row) {
                    *seen_any = true;
                    if let Some(lref) = eval::list_ref_at(col, row) {
                        let n = list_ref_len(lref);
                        for i in 0..n {
                            let atom = elem_ref_to_key_atom(list_ref_elem(lref, i));
                            if let Some(distinct_set) = set {
                                if distinct_set.insert(atom.clone()) {
                                    *heap_bytes += atom.heap_bytes() * 2;
                                    values.push(atom);
                                }
                            } else {
                                *heap_bytes += atom.heap_bytes();
                                values.push(atom);
                            }
                        }
                    }
                }
            }
            (
                Self::FirstNonNullByOrder { best, heap_bytes },
                AccKind::FirstNonNullByOrder { order_by, .. },
            ) => {
                let val_col = partial_cols[0];
                if !val_col.is_null(row) {
                    update_first_by_order(
                        best,
                        heap_bytes,
                        val_col,
                        &partial_cols[1..],
                        row,
                        order_by,
                    )?;
                }
            }
            (Self::FirstByOrder { best, heap_bytes }, AccKind::FirstByOrder { order_by, .. }) => {
                if read_bool(partial_cols[0], row) == Some(true) {
                    update_first_by_order(
                        best,
                        heap_bytes,
                        partial_cols[1],
                        &partial_cols[2..],
                        row,
                        order_by,
                    )?;
                }
            }
            (Self::TagUnion { tags, heap_bytes }, AccKind::TagUnion) => {
                if let Some(lref) = eval::list_ref_at(partial_cols[0], row) {
                    let n = list_ref_len(lref);
                    for i in 0..n {
                        if let Some(s) = list_ref_elem(lref, i).read_str()
                            && !tags.contains(s)
                        {
                            *heap_bytes += s.len() + 32;
                            tags.insert(s.to_owned());
                        }
                    }
                }
            }
            _ => return Err(QueryError::internal("partial state kind mismatch")),
        }
        Ok(())
    }

    fn merge_state(&mut self, kind: &AccKind, other: Self) -> Result<(), QueryError> {
        match (self, other, kind) {
            (Self::Count(cnt), Self::Count(add), AccKind::CountStar | AccKind::Count) => {
                *cnt = cnt
                    .checked_add(add)
                    .ok_or_else(|| QueryError::failed("count overflow"))?;
            }
            (
                Self::CountDistinct { set, heap_bytes },
                Self::CountDistinct {
                    set: mut other_set,
                    heap_bytes: mut other_heap,
                },
                AccKind::CountDistinct(_),
            ) => {
                if other_set.len() > set.len() {
                    std::mem::swap(set, &mut other_set);
                    std::mem::swap(heap_bytes, &mut other_heap);
                }
                for atom in other_set {
                    let b = atom.heap_bytes();
                    if set.insert(atom) {
                        *heap_bytes += b;
                    }
                }
            }
            (
                Self::CountDistinctFixed16 { set },
                Self::CountDistinctFixed16 { set: mut other_set },
                AccKind::CountDistinct(_),
            ) => {
                if other_set.len() > set.len() {
                    std::mem::swap(set, &mut other_set);
                }
                set.extend(other_set);
            }
            (
                Self::CountDistinctUtf8 { set, heap_bytes },
                Self::CountDistinctUtf8 {
                    set: mut other_set,
                    heap_bytes: mut other_heap,
                },
                AccKind::CountDistinct(_),
            ) => {
                if other_set.len() > set.len() {
                    std::mem::swap(set, &mut other_set);
                    std::mem::swap(heap_bytes, &mut other_heap);
                }
                for s in other_set {
                    let b = s.len();
                    if set.insert(s) {
                        *heap_bytes += b;
                    }
                }
            }
            (Self::SumI64(acc), Self::SumI64(other_acc), AccKind::SumI64) => {
                if let Some(v) = other_acc {
                    *acc = Some(match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("integer sum overflow"))?,
                        None => v,
                    });
                }
            }
            (Self::SumF64(acc), Self::SumF64(other_acc), AccKind::SumF64) => {
                if let Some(v) = other_acc {
                    *acc = Some(match *acc {
                        Some(cur) => cur + v,
                        None => v,
                    });
                }
            }
            (Self::SumDecimal(acc), Self::SumDecimal(other_acc), AccKind::SumDecimal { .. }) => {
                if let Some(v) = other_acc {
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("decimal sum overflow"))?,
                        None => v,
                    };
                    *acc = Some(check_decimal_bounds(next, 38)?);
                }
            }
            (
                Self::SumCostDecimal(acc),
                Self::SumCostDecimal(other_acc),
                AccKind::SumCostDecimal(_),
            ) => {
                if let Some(v) = other_acc {
                    let next = match *acc {
                        Some(cur) => cur
                            .checked_add(v)
                            .ok_or_else(|| QueryError::failed("cost decimal sum overflow"))?,
                        None => v,
                    };
                    *acc = Some(check_decimal_bounds(next, COST_DECIMAL_PRECISION)?);
                }
            }
            (
                Self::AvgFloat { sum, count },
                Self::AvgFloat {
                    sum: other_sum,
                    count: other_count,
                },
                AccKind::AvgFloat(_),
            ) => {
                if other_count > 0 {
                    *sum += other_sum;
                    *count = count
                        .checked_add(other_count)
                        .ok_or_else(|| QueryError::failed("count overflow"))?;
                }
            }
            (
                Self::AvgDecimal { sum, count },
                Self::AvgDecimal {
                    sum: other_sum,
                    count: other_count,
                },
                AccKind::AvgDecimal { .. },
            ) => {
                if other_count > 0 {
                    let next = sum
                        .checked_add(other_sum)
                        .ok_or_else(|| QueryError::failed("decimal avg sum overflow"))?;
                    *sum = check_decimal_bounds(next, 38)?;
                    *count = count
                        .checked_add(other_count)
                        .ok_or_else(|| QueryError::failed("count overflow"))?;
                }
            }
            (Self::Min(best), Self::Min(other_best), AccKind::Min(dt)) => {
                if let Some(cand) = other_best {
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Less,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::Max(best), Self::Max(other_best), AccKind::Max(dt)) => {
                if let Some(cand) = other_best {
                    let replace = match best {
                        None => true,
                        Some(cur) => compare_non_null_atoms(&cand, cur, dt)? == Ordering::Greater,
                    };
                    if replace {
                        *best = Some(cand);
                    }
                }
            }
            (Self::BoolOr(acc), Self::BoolOr(other_acc), AccKind::BoolOr) => {
                if let Some(b) = other_acc {
                    *acc = Some(acc.unwrap_or(false) || b);
                }
            }
            (Self::BoolAnd(acc), Self::BoolAnd(other_acc), AccKind::BoolAnd) => {
                if let Some(b) = other_acc {
                    *acc = Some(acc.unwrap_or(true) && b);
                }
            }
            (
                Self::FirstNonNullByOrder { best, heap_bytes },
                Self::FirstNonNullByOrder {
                    best: other_best,
                    heap_bytes: other_heap_bytes,
                },
                AccKind::FirstNonNullByOrder { order_by, .. },
            )
            | (
                Self::FirstByOrder { best, heap_bytes },
                Self::FirstByOrder {
                    best: other_best,
                    heap_bytes: other_heap_bytes,
                },
                AccKind::FirstByOrder { order_by, .. },
            ) => {
                let Some((other_val, other_keys)) = other_best else {
                    return Ok(());
                };
                let replace = match best {
                    None => true,
                    Some((_, cur_keys)) => {
                        compare_order_key_atoms(&other_keys, cur_keys, order_by)? == Ordering::Less
                    }
                };
                if replace {
                    *best = Some((other_val, other_keys));
                    *heap_bytes = other_heap_bytes;
                }
            }
            (
                Self::ApproxPercentile(sk),
                Self::ApproxPercentile(other_sk),
                AccKind::ApproxPercentile { .. },
            ) => {
                if sk.total_count == 0 {
                    *sk = other_sk;
                } else {
                    sk.merge(&other_sk);
                }
            }
            (
                Self::Percentile(vals),
                Self::Percentile(mut other_vals),
                AccKind::Percentile { .. },
            ) => {
                if other_vals.len() > vals.len() {
                    std::mem::swap(vals, &mut other_vals);
                }
                vals.extend(other_vals);
            }
            (
                Self::ArrayAgg {
                    seen_any,
                    values,
                    set,
                    heap_bytes,
                },
                Self::ArrayAgg {
                    seen_any: other_seen_any,
                    values: mut other_values,
                    set: other_set,
                    heap_bytes: mut other_heap_bytes,
                },
                AccKind::ArrayAgg { .. },
            ) => {
                *seen_any |= other_seen_any;
                match (set, other_set) {
                    (None, None) => {
                        if values.is_empty() {
                            *values = other_values;
                            *heap_bytes = other_heap_bytes;
                        } else {
                            values.extend(other_values);
                            *heap_bytes += other_heap_bytes;
                        }
                    }
                    (Some(s), Some(mut os)) => {
                        if other_values.len() > values.len() {
                            std::mem::swap(values, &mut other_values);
                            std::mem::swap(s, &mut os);
                            std::mem::swap(heap_bytes, &mut other_heap_bytes);
                        }
                        drop(os);
                        for atom in other_values {
                            if s.insert(atom.clone()) {
                                *heap_bytes += atom.heap_bytes() * 2;
                                values.push(atom);
                            }
                        }
                    }
                    _ => return Err(QueryError::internal("partial state kind mismatch")),
                }
            }
            (
                Self::TagUnion { tags, heap_bytes },
                Self::TagUnion {
                    tags: mut other_tags,
                    heap_bytes: mut other_heap_bytes,
                },
                AccKind::TagUnion,
            ) => {
                if other_tags.len() > tags.len() {
                    std::mem::swap(tags, &mut other_tags);
                    std::mem::swap(heap_bytes, &mut other_heap_bytes);
                }
                for s in other_tags {
                    let b = s.len() + 32;
                    if tags.insert(s) {
                        *heap_bytes += b;
                    }
                }
            }
            _ => return Err(QueryError::internal("partial state kind mismatch")),
        }
        Ok(())
    }

    fn finalize_scalar(&self, kind: &AccKind) -> Result<ScalarValue, QueryError> {
        match (self, kind) {
            (Self::Count(c), AccKind::CountStar | AccKind::Count) => Ok(ScalarValue::I64(*c)),
            (Self::CountDistinct { set, .. }, AccKind::CountDistinct(_)) => {
                let len = i64::try_from(set.len())
                    .map_err(|_| QueryError::failed("count distinct overflow"))?;
                Ok(ScalarValue::I64(len))
            }
            (Self::CountDistinctUtf8 { set, .. }, AccKind::CountDistinct(_)) => {
                let len = i64::try_from(set.len())
                    .map_err(|_| QueryError::failed("count distinct overflow"))?;
                Ok(ScalarValue::I64(len))
            }
            (Self::CountDistinctFixed16 { set }, AccKind::CountDistinct(_)) => {
                let len = i64::try_from(set.len())
                    .map_err(|_| QueryError::failed("count distinct overflow"))?;
                Ok(ScalarValue::I64(len))
            }
            (Self::CountDistinctFinal(cnt), AccKind::CountDistinct(_)) => {
                Ok(ScalarValue::I64(*cnt))
            }
            (Self::SumI64(v), AccKind::SumI64) => {
                Ok(v.map_or(ScalarValue::Null(DataType::I64), ScalarValue::I64))
            }
            (Self::SumF64(v), AccKind::SumF64) => {
                Ok(v.map_or(ScalarValue::Null(DataType::F64), ScalarValue::F64))
            }
            (Self::SumDecimal(v), AccKind::SumDecimal { scale }) => Ok(match v {
                Some(val) => ScalarValue::Decimal128 {
                    value: *val,
                    precision: 38,
                    scale: *scale,
                },
                None => ScalarValue::Null(DataType::Decimal128 {
                    precision: 38,
                    scale: *scale,
                }),
            }),
            (Self::SumCostDecimal(v), AccKind::SumCostDecimal(_)) => Ok(match v {
                Some(val) => ScalarValue::Decimal128 {
                    value: *val,
                    precision: COST_DECIMAL_PRECISION,
                    scale: COST_DECIMAL_SCALE,
                },
                None => ScalarValue::Null(DataType::cost_decimal()),
            }),
            (Self::AvgFloat { sum, count }, AccKind::AvgFloat(_)) => {
                if *count == 0 {
                    Ok(ScalarValue::Null(DataType::F64))
                } else {
                    Ok(ScalarValue::F64(*sum / (*count as f64)))
                }
            }
            (
                Self::AvgDecimal { sum, count },
                AccKind::AvgDecimal {
                    in_scale,
                    out_precision,
                    out_scale,
                },
            ) => {
                if *count == 0 {
                    Ok(ScalarValue::Null(DataType::Decimal128 {
                        precision: *out_precision,
                        scale: *out_scale,
                    }))
                } else {
                    let avg =
                        decimal_avg_finalize(*sum, *in_scale, *out_precision, *out_scale, *count)?;
                    Ok(ScalarValue::Decimal128 {
                        value: avg,
                        precision: *out_precision,
                        scale: *out_scale,
                    })
                }
            }
            (Self::Min(v) | Self::Max(v), AccKind::Min(dt) | AccKind::Max(dt)) => Ok(match v {
                Some(atom) => atom.to_scalar(dt),
                None => ScalarValue::Null(dt.clone()),
            }),
            (Self::BoolOr(v) | Self::BoolAnd(v), AccKind::BoolOr | AccKind::BoolAnd) => {
                Ok(v.map_or(ScalarValue::Null(DataType::Bool), ScalarValue::Bool))
            }
            (Self::ApproxPercentile(sk), AccKind::ApproxPercentile { quantile, .. }) => Ok(sk
                .quantile(*quantile)?
                .map_or(ScalarValue::Null(DataType::F64), ScalarValue::F64)),
            (Self::Percentile(vals), AccKind::Percentile { quantile, .. }) => {
                if vals.is_empty() {
                    Ok(ScalarValue::Null(DataType::F64))
                } else {
                    let mut sorted = vals.clone();
                    sorted.sort_by(|a, b| f64_cmp(*a, *b));
                    let res = exact_percentile_sorted(&sorted, *quantile)?;
                    Ok(ScalarValue::F64(res))
                }
            }
            (
                Self::ArrayAgg {
                    seen_any, values, ..
                },
                AccKind::ArrayAgg { input_type, .. },
            ) => {
                if !*seen_any {
                    Ok(ScalarValue::Null(DataType::List(Box::new(
                        input_type.clone(),
                    ))))
                } else {
                    let items = values.iter().map(|a| a.to_scalar(input_type)).collect();
                    Ok(ScalarValue::List {
                        item_type: input_type.clone(),
                        values: items,
                    })
                }
            }
            (
                Self::FirstNonNullByOrder { best, .. },
                AccKind::FirstNonNullByOrder { value_type, .. },
            )
            | (Self::FirstByOrder { best, .. }, AccKind::FirstByOrder { value_type, .. }) => {
                Ok(match best {
                    Some((val, _)) => val.to_scalar(value_type),
                    None => ScalarValue::Null(value_type.clone()),
                })
            }
            (Self::TagUnion { tags, .. }, AccKind::TagUnion) => {
                let items = tags.iter().cloned().map(ScalarValue::Utf8).collect();
                Ok(ScalarValue::List {
                    item_type: DataType::Utf8,
                    values: items,
                })
            }
            _ => Err(QueryError::internal("accumulator finalize mismatch")),
        }
    }

    fn encode_partial_scalars(&self, kind: &AccKind, out: &mut Vec<ScalarValue>) {
        match (self, kind) {
            (Self::Count(c), AccKind::CountStar | AccKind::Count) => {
                out.push(ScalarValue::I64(*c));
            }
            (Self::CountDistinct { set, .. }, AccKind::CountDistinct(dt)) => {
                let items = set.iter().map(|a| a.to_scalar(dt)).collect();
                out.push(ScalarValue::List {
                    item_type: dt.clone(),
                    values: items,
                });
            }
            (Self::CountDistinctFixed16 { set }, AccKind::CountDistinct(dt)) => {
                let items = set.iter().map(|v| ScalarValue::FixedBytes16(*v)).collect();
                out.push(ScalarValue::List {
                    item_type: dt.clone(),
                    values: items,
                });
            }
            (Self::CountDistinctUtf8 { set, .. }, AccKind::CountDistinct(dt)) => {
                let items = set.iter().map(|s| ScalarValue::Utf8(s.clone())).collect();
                out.push(ScalarValue::List {
                    item_type: dt.clone(),
                    values: items,
                });
            }
            (Self::CountDistinctFinal(_), AccKind::CountDistinct(dt)) => {
                out.push(ScalarValue::List {
                    item_type: dt.clone(),
                    values: Vec::new(),
                });
            }
            (Self::SumI64(v), AccKind::SumI64) => {
                out.push(v.map_or(ScalarValue::Null(DataType::I64), ScalarValue::I64));
            }
            (Self::SumF64(v), AccKind::SumF64) => {
                out.push(v.map_or(ScalarValue::Null(DataType::F64), ScalarValue::F64));
            }
            (Self::SumDecimal(v), AccKind::SumDecimal { scale }) => {
                out.push(match v {
                    Some(val) => ScalarValue::Decimal128 {
                        value: *val,
                        precision: 38,
                        scale: *scale,
                    },
                    None => ScalarValue::Null(DataType::Decimal128 {
                        precision: 38,
                        scale: *scale,
                    }),
                });
            }
            (Self::SumCostDecimal(v), AccKind::SumCostDecimal(_)) => {
                out.push(match v {
                    Some(val) => ScalarValue::Decimal128 {
                        value: *val,
                        precision: COST_DECIMAL_PRECISION,
                        scale: COST_DECIMAL_SCALE,
                    },
                    None => ScalarValue::Null(DataType::cost_decimal()),
                });
            }
            (Self::AvgFloat { sum, count }, AccKind::AvgFloat(_)) => {
                out.push(if *count == 0 {
                    ScalarValue::Null(DataType::F64)
                } else {
                    ScalarValue::F64(*sum)
                });
                out.push(ScalarValue::I64(*count));
            }
            (Self::AvgDecimal { sum, count }, AccKind::AvgDecimal { in_scale, .. }) => {
                out.push(if *count == 0 {
                    ScalarValue::Null(DataType::Decimal128 {
                        precision: 38,
                        scale: *in_scale,
                    })
                } else {
                    ScalarValue::Decimal128 {
                        value: *sum,
                        precision: 38,
                        scale: *in_scale,
                    }
                });
                out.push(ScalarValue::I64(*count));
            }
            (Self::Min(v) | Self::Max(v), AccKind::Min(dt) | AccKind::Max(dt)) => {
                out.push(match v {
                    Some(atom) => atom.to_scalar(dt),
                    None => ScalarValue::Null(dt.clone()),
                });
            }
            (Self::BoolOr(v) | Self::BoolAnd(v), AccKind::BoolOr | AccKind::BoolAnd) => {
                out.push(v.map_or(ScalarValue::Null(DataType::Bool), ScalarValue::Bool));
            }
            (Self::ApproxPercentile(sk), AccKind::ApproxPercentile { .. }) => {
                out.push(ScalarValue::Binary(sk.to_bytes()));
            }
            (Self::Percentile(vals), AccKind::Percentile { .. }) => {
                let items = vals.iter().copied().map(ScalarValue::F64).collect();
                out.push(ScalarValue::List {
                    item_type: DataType::F64,
                    values: items,
                });
            }
            (
                Self::ArrayAgg {
                    seen_any, values, ..
                },
                AccKind::ArrayAgg { input_type, .. },
            ) => {
                if !*seen_any {
                    out.push(ScalarValue::Null(DataType::List(Box::new(
                        input_type.clone(),
                    ))));
                } else {
                    let items = values.iter().map(|a| a.to_scalar(input_type)).collect();
                    out.push(ScalarValue::List {
                        item_type: input_type.clone(),
                        values: items,
                    });
                }
            }
            (
                Self::FirstNonNullByOrder { best, .. },
                AccKind::FirstNonNullByOrder {
                    value_type,
                    order_by,
                },
            ) => match best {
                Some((val, keys)) => {
                    out.push(val.to_scalar(value_type));
                    for (k_atom, key_spec) in keys.iter().zip(order_by) {
                        out.push(k_atom.to_scalar(&key_spec.expr.data_type()));
                    }
                }
                None => {
                    out.push(ScalarValue::Null(value_type.clone()));
                    for key_spec in order_by {
                        out.push(ScalarValue::Null(key_spec.expr.data_type()));
                    }
                }
            },
            (
                Self::FirstByOrder { best, .. },
                AccKind::FirstByOrder {
                    value_type,
                    order_by,
                },
            ) => match best {
                Some((val, keys)) => {
                    out.push(ScalarValue::Bool(true));
                    out.push(val.to_scalar(value_type));
                    for (k_atom, key_spec) in keys.iter().zip(order_by) {
                        out.push(k_atom.to_scalar(&key_spec.expr.data_type()));
                    }
                }
                None => {
                    out.push(ScalarValue::Bool(false));
                    out.push(ScalarValue::Null(value_type.clone()));
                    for key_spec in order_by {
                        out.push(ScalarValue::Null(key_spec.expr.data_type()));
                    }
                }
            },
            (Self::TagUnion { tags, .. }, AccKind::TagUnion) => {
                let items = tags.iter().cloned().map(ScalarValue::Utf8).collect();
                out.push(ScalarValue::List {
                    item_type: DataType::Utf8,
                    values: items,
                });
            }
            _ => {}
        }
    }
}

fn estimate_first_by_order_bytes(
    val_col: &Column,
    order_cols: &[&Column],
    row: usize,
    key_count: usize,
) -> usize {
    let mut est = key_count * size_of::<KeyAtom>();
    if !val_col.is_null(row) {
        est += col_row_heap_estimate(val_col, row);
    }
    for col in order_cols {
        if !col.is_null(row) {
            est += col_row_heap_estimate(col, row);
        }
    }
    est
}

fn update_first_by_order(
    best: &mut Option<(KeyAtom, Vec<KeyAtom>)>,
    heap_bytes: &mut usize,
    val_col: &Column,
    order_cols: &[&Column],
    row: usize,
    order_by: &[SortKey],
) -> Result<(), QueryError> {
    let replace = match best {
        None => true,
        Some((_, cur_keys)) => {
            compare_order_keys(order_cols, row, cur_keys, order_by)? == Ordering::Less
        }
    };
    if replace {
        let new_val = read_key_atom(val_col, row);
        let mut new_keys = Vec::with_capacity(order_cols.len());
        let mut new_bytes = new_val.heap_bytes();
        for oc in order_cols {
            let ka = read_key_atom(oc, row);
            new_bytes += ka.heap_bytes();
            new_keys.push(ka);
        }
        *best = Some((new_val, new_keys));
        *heap_bytes = new_bytes;
    }
    Ok(())
}

fn exact_percentile_sorted(sorted: &[f64], quantile: f64) -> Result<f64, QueryError> {
    if !quantile.is_finite() || !(0.0..=1.0).contains(&quantile) {
        return Err(QueryError::failed(
            "percentile quantile must be between 0.0 and 1.0",
        ));
    }
    let n = sorted.len();
    if n == 0 {
        return Err(QueryError::internal("empty slice in percentile_cont"));
    }
    if n == 1 {
        return Ok(sorted[0]);
    }
    let pos = quantile * (n - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    if lo == hi || frac == 0.0 || sorted[lo] == sorted[hi] {
        Ok(sorted[lo])
    } else {
        Ok(sorted[lo] + frac * (sorted[hi] - sorted[lo]))
    }
}

fn elem_ref_to_key_atom(elem: ElemRef<'_>) -> KeyAtom {
    if elem.is_null() {
        return KeyAtom::Null;
    }
    match elem {
        ElemRef::Null => KeyAtom::Null,
        ElemRef::Col(col, row) => read_key_atom(col, row),
        ElemRef::Scalar(sv) => match sv {
            ScalarValue::Null(_) => KeyAtom::Null,
            ScalarValue::Bool(b) => KeyAtom::Bool(*b),
            ScalarValue::I64(v) => KeyAtom::I64(*v),
            ScalarValue::F64(v) => KeyAtom::F64(f64_canonical_bits(*v)),
            ScalarValue::Decimal128 { value, .. } => KeyAtom::Decimal128(*value),
            ScalarValue::TimestampNs { value, .. } => KeyAtom::TimestampNs(*value),
            ScalarValue::Date(d) => KeyAtom::Date(*d),
            ScalarValue::Interval(iv) => KeyAtom::Interval(*iv),
            ScalarValue::Utf8(s) => KeyAtom::Utf8(s.clone()),
            ScalarValue::Binary(b) => KeyAtom::Binary(b.clone()),
            ScalarValue::FixedBytes8(b) => KeyAtom::FixedBytes8(*b),
            ScalarValue::FixedBytes16(b) => KeyAtom::FixedBytes16(*b),
            other => KeyAtom::Scalar(other.clone()),
        },
    }
}

fn vec_growth_slots(len: usize, cap: usize, add: usize) -> usize {
    let needed = len.saturating_add(add);
    if needed <= cap {
        return 0;
    }
    let next_pow2 = needed.checked_next_power_of_two().unwrap_or(usize::MAX);
    let new_cap = cap.saturating_mul(2).max(next_pow2).max(4);
    new_cap.saturating_sub(cap)
}

fn hashset_growth_slots(len: usize, cap: usize, add: usize) -> usize {
    let needed = len.saturating_add(add);
    if needed <= cap {
        return 0;
    }
    let next_pow2 = needed.checked_next_power_of_two().unwrap_or(usize::MAX);
    let new_cap = cap
        .saturating_mul(2)
        .max(next_pow2.saturating_mul(2))
        .max(8);
    new_cap.saturating_sub(cap)
}

fn col_row_heap_estimate(col: &Column, row: usize) -> usize {
    match col.data_type() {
        DataType::Utf8 => read_str(col, row).map_or(0, str::len),
        DataType::Binary => eval::read_bytes(col, row).map_or(0, <[u8]>::len),
        DataType::List(_) | DataType::MapUtf8 | DataType::Events | DataType::Links => {
            read_scalar(col, row).heap_bytes()
        }
        _ => 0,
    }
}

fn read_numeric_as_f64(col: &Column, row: usize, dt: &DataType) -> Option<f64> {
    if col.is_null(row) {
        return None;
    }
    match dt {
        DataType::I64 => read_i64(col, row).map(|v| v as f64),
        DataType::F64 => read_f64(col, row),
        DataType::Decimal128 { scale, .. } => {
            read_decimal(col, row).map(|v| (v as f64) / 10f64.powi(i32::from(*scale)))
        }
        _ => None,
    }
}

fn read_cost_decimal_value(col: &Column, row: usize, dt: &DataType) -> Result<i128, QueryError> {
    match dt {
        DataType::F64 => {
            let v = read_f64(col, row)
                .ok_or_else(|| QueryError::internal("expected f64 value for SumCostDecimal"))?;
            eval::f64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)
        }
        DataType::I64 => {
            let v = read_i64(col, row)
                .ok_or_else(|| QueryError::internal("expected i64 value for SumCostDecimal"))?;
            i64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)
        }
        DataType::Decimal128 { scale, .. } => {
            let v = read_decimal(col, row)
                .ok_or_else(|| QueryError::internal("expected decimal value for SumCostDecimal"))?;
            rescale_decimal(v, *scale, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)
        }
        _ => Err(QueryError::failed(
            "unsupported input type for SumCostDecimal",
        )),
    }
}

// ---------------------------------------------------------------------------
// In-memory open-addressing hash table for grouped aggregation
// ---------------------------------------------------------------------------

struct GroupTable {
    slots: Vec<u32>,
    hashes: Vec<u64>,
    keys: Vec<Vec<KeyAtom>>,
    states: Vec<Vec<AccState>>,
    acc_kinds: Vec<AccKind>,
    spillable_bytes: usize,
    unspillable_bytes: usize,
}

impl GroupTable {
    fn new(acc_kinds: Vec<AccKind>) -> Self {
        Self {
            slots: Vec::new(),
            hashes: Vec::new(),
            keys: Vec::new(),
            states: Vec::new(),
            acc_kinds,
            spillable_bytes: 0,
            unspillable_bytes: 0,
        }
    }

    fn num_groups(&self) -> usize {
        self.keys.len()
    }

    fn lookup_by_cols(&self, hash: u64, group_cols: &[&Column], row: usize) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            let gi = slot as usize;
            if self.hashes[gi] == hash && keys_eq_cols(&self.keys[gi], group_cols, row) {
                return Some(gi);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn lookup_by_atoms(&self, hash: u64, key: &[KeyAtom]) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            let gi = slot as usize;
            if self.hashes[gi] == hash && self.keys[gi].as_slice() == key {
                return Some(gi);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn lookup_single_utf8(&self, hash: u64, s: &str) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            let gi = slot as usize;
            if self.hashes[gi] == hash
                && matches!(self.keys[gi].as_slice(), [KeyAtom::Utf8(k)] if k == s)
            {
                return Some(gi);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn new_group_overhead(&self, extra_key_heap: usize) -> usize {
        let mut bytes = 8
            + size_of::<Vec<KeyAtom>>()
            + size_of::<Vec<AccState>>()
            + self.acc_kinds.len() * size_of::<AccState>()
            + extra_key_heap;
        if self.slots.is_empty() {
            bytes += 16 * size_of::<u32>();
        } else if (self.keys.len() + 1) * 10 >= self.slots.len() * 7 {
            bytes += self.slots.len() * size_of::<u32>();
        }
        bytes
    }

    fn insert_group(&mut self, hash: u64, key: Vec<KeyAtom>) -> usize {
        let states: Vec<AccState> = self.acc_kinds.iter().map(AccKind::make_state).collect();
        self.insert_group_with_states(hash, key, states)
    }

    fn insert_group_with_states(
        &mut self,
        hash: u64,
        key: Vec<KeyAtom>,
        states: Vec<AccState>,
    ) -> usize {
        if self.slots.is_empty() {
            self.slots = vec![EMPTY_SLOT; 16];
            self.spillable_bytes = self
                .spillable_bytes
                .saturating_add(self.slots.capacity() * size_of::<u32>());
        } else if (self.keys.len() + 1) * 10 >= self.slots.len() * 7 {
            self.rehash(self.slots.len() * 2);
        }

        let gi = self.keys.len();
        let key_heap: usize = key.capacity() * size_of::<KeyAtom>()
            + key.iter().map(KeyAtom::heap_bytes).sum::<usize>();
        let states_heap: usize = states.capacity() * size_of::<AccState>()
            + states
                .iter()
                .map(AccState::spillable_heap_bytes)
                .sum::<usize>();
        let states_unsp: usize = states.iter().map(AccState::unspillable_heap_bytes).sum();

        let old_outer = self.hashes.capacity() * size_of::<u64>()
            + self.keys.capacity() * size_of::<Vec<KeyAtom>>()
            + self.states.capacity() * size_of::<Vec<AccState>>();

        self.hashes.push(hash);
        self.keys.push(key);
        self.states.push(states);

        let new_outer = self.hashes.capacity() * size_of::<u64>()
            + self.keys.capacity() * size_of::<Vec<KeyAtom>>()
            + self.states.capacity() * size_of::<Vec<AccState>>();

        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx] != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = gi as u32;

        self.spillable_bytes = self
            .spillable_bytes
            .saturating_sub(old_outer)
            .saturating_add(new_outer)
            .saturating_add(key_heap)
            .saturating_add(states_heap);
        self.unspillable_bytes = self.unspillable_bytes.saturating_add(states_unsp);
        gi
    }

    #[cfg(test)]
    fn compute_spillable_bytes(&self) -> usize {
        let mut total = self.slots.capacity() * size_of::<u32>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.keys.capacity() * size_of::<Vec<KeyAtom>>()
            + self.states.capacity() * size_of::<Vec<AccState>>();
        for key in &self.keys {
            total += key.capacity() * size_of::<KeyAtom>();
            for atom in key {
                total += atom.heap_bytes();
            }
        }
        for row_states in &self.states {
            total += row_states.capacity() * size_of::<AccState>();
            for st in row_states {
                total += st.spillable_heap_bytes();
            }
        }
        total
    }

    fn rehash(&mut self, new_cap: usize) {
        let old_slots_bytes = self.slots.capacity() * size_of::<u32>();
        self.slots = vec![EMPTY_SLOT; new_cap];
        let new_slots_bytes = self.slots.capacity() * size_of::<u32>();
        self.spillable_bytes = self
            .spillable_bytes
            .saturating_sub(old_slots_bytes)
            .saturating_add(new_slots_bytes);
        let mask = new_cap - 1;
        for (gi, &h) in self.hashes.iter().enumerate() {
            let mut idx = (h as usize) & mask;
            while self.slots[idx] != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            self.slots[idx] = gi as u32;
        }
    }

    fn clear_and_free(&mut self, res: &mut Reservation, unspillable_res: &mut Reservation) {
        self.slots = Vec::new();
        self.hashes = Vec::new();
        self.keys = Vec::new();
        self.states = Vec::new();
        self.spillable_bytes = 0;
        self.unspillable_bytes = 0;
        res.free();
        unspillable_res.free();
    }
}

fn keys_eq_cols(key: &[KeyAtom], cols: &[&Column], row: usize) -> bool {
    key.iter()
        .zip(cols)
        .all(|(atom, col)| col_row_eq_atom(col, row, atom))
}

// ---------------------------------------------------------------------------
// Schema & expression validation helpers
// ---------------------------------------------------------------------------

fn validate_expr_against_schema(expr: &Expr, schema: &Schema) -> Result<(), QueryError> {
    match expr {
        Expr::Column {
            index, data_type, ..
        } => {
            let field = schema
                .fields()
                .get(*index)
                .ok_or_else(|| InvalidQuery::new("expression column index out of bounds", None))?;
            if field.data_type != *data_type {
                return Err(InvalidQuery::new("expression column type mismatch", None).into());
            }
            Ok(())
        }
        Expr::Literal(_) => Ok(()),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
            validate_expr_against_schema(expr, schema)
        }
        Expr::Binary { left, right, .. } => {
            validate_expr_against_schema(left, schema)?;
            validate_expr_against_schema(right, schema)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_expr_against_schema(expr, schema)?;
            validate_expr_against_schema(low, schema)?;
            validate_expr_against_schema(high, schema)
        }
        Expr::InList { expr, list, .. } => {
            validate_expr_against_schema(expr, schema)?;
            for item in list {
                validate_expr_against_schema(item, schema)?;
            }
            Ok(())
        }
        Expr::Like { expr, pattern, .. } => {
            validate_expr_against_schema(expr, schema)?;
            validate_expr_against_schema(pattern, schema)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
            ..
        } => {
            if let Some(op) = operand {
                validate_expr_against_schema(op, schema)?;
            }
            for (w, t) in when_then {
                validate_expr_against_schema(w, schema)?;
                validate_expr_against_schema(t, schema)?;
            }
            if let Some(el) = else_expr {
                validate_expr_against_schema(el, schema)?;
            }
            Ok(())
        }
        Expr::MapIndex { map, key } => {
            validate_expr_against_schema(map, schema)?;
            validate_expr_against_schema(key, schema)
        }
        Expr::MakeArray { elems, .. } => {
            for e in elems {
                validate_expr_against_schema(e, schema)?;
            }
            Ok(())
        }
        Expr::Call { args, .. } => {
            for a in args {
                validate_expr_against_schema(a, schema)?;
            }
            Ok(())
        }
    }
}

fn is_sortable_type(dt: &DataType) -> bool {
    match dt {
        DataType::MapUtf8 | DataType::Events | DataType::Links => false,
        DataType::List(inner) => is_sortable_type(inner),
        _ => true,
    }
}

fn resolve_acc_kind(agg: &AggExpr, schema: &Schema) -> Result<AccKind, QueryError> {
    if agg.output_name.is_empty() {
        return Err(InvalidQuery::new("aggregate output_name cannot be empty", None).into());
    }
    if let Some(filter) = &agg.filter {
        validate_expr_against_schema(filter, schema)?;
        if !matches!(filter.data_type(), DataType::Bool | DataType::Null) {
            return Err(
                InvalidQuery::new("aggregate FILTER predicate must be boolean", None).into(),
            );
        }
    }

    match &agg.func {
        AggFunc::CountStar => Ok(AccKind::CountStar),
        AggFunc::Count(expr) => {
            validate_expr_against_schema(expr, schema)?;
            Ok(AccKind::Count)
        }
        AggFunc::CountDistinct(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            DataType::List(Box::new(dt.clone())).validate(MAX_NESTING_DEPTH)?;
            Ok(AccKind::CountDistinct(dt))
        }
        AggFunc::Sum(expr) => {
            validate_expr_against_schema(expr, schema)?;
            match expr.data_type() {
                DataType::I64 => Ok(AccKind::SumI64),
                DataType::F64 => Ok(AccKind::SumF64),
                DataType::Decimal128 { scale, .. } => Ok(AccKind::SumDecimal { scale }),
                _ => Err(InvalidQuery::new("SUM requires numeric input", None).into()),
            }
        }
        AggFunc::SumCostDecimal(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            if !matches!(
                dt,
                DataType::F64 | DataType::I64 | DataType::Decimal128 { .. }
            ) {
                return Err(
                    InvalidQuery::new("SumCostDecimal requires numeric input", None).into(),
                );
            }
            Ok(AccKind::SumCostDecimal(dt))
        }
        AggFunc::Avg(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            match dt {
                DataType::I64 | DataType::F64 => Ok(AccKind::AvgFloat(dt)),
                DataType::Decimal128 { precision, scale } => {
                    let out_precision = precision.saturating_add(4).min(38);
                    let out_scale = (i16::from(scale) + 4).min(i16::from(out_precision)) as i8;
                    Ok(AccKind::AvgDecimal {
                        in_scale: scale,
                        out_precision,
                        out_scale,
                    })
                }
                _ => Err(InvalidQuery::new("AVG requires numeric input", None).into()),
            }
        }
        AggFunc::Min(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            if !is_sortable_type(&dt) {
                return Err(InvalidQuery::new("MIN input type is not orderable", None).into());
            }
            Ok(AccKind::Min(dt))
        }
        AggFunc::Max(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            if !is_sortable_type(&dt) {
                return Err(InvalidQuery::new("MAX input type is not orderable", None).into());
            }
            Ok(AccKind::Max(dt))
        }
        AggFunc::BoolOr(expr) => {
            validate_expr_against_schema(expr, schema)?;
            if expr.data_type() != DataType::Bool {
                return Err(InvalidQuery::new("BOOL_OR requires boolean input", None).into());
            }
            Ok(AccKind::BoolOr)
        }
        AggFunc::BoolAnd(expr) => {
            validate_expr_against_schema(expr, schema)?;
            if expr.data_type() != DataType::Bool {
                return Err(InvalidQuery::new("BOOL_AND requires boolean input", None).into());
            }
            Ok(AccKind::BoolAnd)
        }
        AggFunc::ApproxPercentileCont { expr, quantile } => {
            validate_expr_against_schema(expr, schema)?;
            if !quantile.is_finite() || !(0.0..=1.0).contains(quantile) {
                return Err(QueryError::failed(
                    "approx_percentile_cont quantile must be between 0.0 and 1.0",
                ));
            }
            let dt = expr.data_type();
            if !matches!(
                dt,
                DataType::I64 | DataType::F64 | DataType::Decimal128 { .. }
            ) {
                return Err(InvalidQuery::new(
                    "approx_percentile_cont requires numeric input",
                    None,
                )
                .into());
            }
            Ok(AccKind::ApproxPercentile {
                input_type: dt,
                quantile: *quantile,
            })
        }
        AggFunc::PercentileCont { expr, quantile } => {
            validate_expr_against_schema(expr, schema)?;
            if !quantile.is_finite() || !(0.0..=1.0).contains(quantile) {
                return Err(QueryError::failed(
                    "percentile_cont quantile must be between 0.0 and 1.0",
                ));
            }
            let dt = expr.data_type();
            if !matches!(
                dt,
                DataType::I64 | DataType::F64 | DataType::Decimal128 { .. }
            ) {
                return Err(
                    InvalidQuery::new("percentile_cont requires numeric input", None).into(),
                );
            }
            Ok(AccKind::Percentile {
                input_type: dt,
                quantile: *quantile,
            })
        }
        AggFunc::ArrayAgg { expr, distinct } => {
            validate_expr_against_schema(expr, schema)?;
            let dt = expr.data_type();
            DataType::List(Box::new(dt.clone())).validate(MAX_NESTING_DEPTH)?;
            Ok(AccKind::ArrayAgg {
                input_type: dt,
                distinct: *distinct,
            })
        }
        AggFunc::FirstNonNullByOrder { value, order_by } => {
            validate_expr_against_schema(value, schema)?;
            for key in order_by {
                validate_expr_against_schema(&key.expr, schema)?;
                if !is_sortable_type(&key.expr.data_type()) {
                    return Err(InvalidQuery::new(
                        "FirstNonNullByOrder sort key is not orderable",
                        None,
                    )
                    .into());
                }
            }
            Ok(AccKind::FirstNonNullByOrder {
                value_type: value.data_type(),
                order_by: order_by.clone(),
            })
        }
        AggFunc::FirstByOrder { value, order_by } => {
            validate_expr_against_schema(value, schema)?;
            for key in order_by {
                validate_expr_against_schema(&key.expr, schema)?;
                if !is_sortable_type(&key.expr.data_type()) {
                    return Err(
                        InvalidQuery::new("FirstByOrder sort key is not orderable", None).into(),
                    );
                }
            }
            Ok(AccKind::FirstByOrder {
                value_type: value.data_type(),
                order_by: order_by.clone(),
            })
        }
        AggFunc::TagUnion(expr) => {
            validate_expr_against_schema(expr, schema)?;
            let DataType::List(inner) = expr.data_type() else {
                return Err(InvalidQuery::new("TagUnion requires List(Utf8) input", None).into());
            };
            if *inner != DataType::Utf8 {
                return Err(InvalidQuery::new("TagUnion requires List(Utf8) input", None).into());
            }
            Ok(AccKind::TagUnion)
        }
    }
}

// ---------------------------------------------------------------------------
// HashAgg operator (`PushSink` + spill + combine)
// ---------------------------------------------------------------------------

struct DistinctSlotSpill {
    agg_idx: usize,
    distinct_type: DataType,
    row_schema: Arc<Schema>,
    spilled: bool,
    appender: SpillAppender,
    files: Vec<SpillFile>,
}

impl DistinctSlotSpill {
    fn new(
        agg_idx: usize,
        group_types: &[DataType],
        distinct_type: DataType,
        ctx: &ExecContext,
    ) -> Result<Self, QueryError> {
        let mut fields = Vec::with_capacity(group_types.len() + 1);
        for (i, dt) in group_types.iter().enumerate() {
            fields.push(Field::new(format!("g_{i}"), dt.clone(), true));
        }
        fields.push(Field::new("d_val", distinct_type.clone(), true));
        let row_schema = Arc::new(Schema::try_new(fields)?);
        Ok(Self {
            agg_idx,
            distinct_type,
            row_schema,
            spilled: false,
            appender: ctx.spill.create_appender(),
            files: Vec::new(),
        })
    }

    fn has_spilled(&self) -> bool {
        self.spilled || self.appender.byte_len() > 0 || !self.files.is_empty()
    }

    fn finish_into_files(&mut self, ctx: &ExecContext) {
        let appender = std::mem::replace(&mut self.appender, ctx.spill.create_appender());
        if let Some(f) = appender.finish() {
            self.spilled = true;
            self.files.push(f);
        }
    }
}

fn new_distinct_spills(
    acc_kinds: &[AccKind],
    group_types: &[DataType],
    ctx: &ExecContext,
) -> Result<Vec<Option<DistinctSlotSpill>>, QueryError> {
    let mut out = Vec::with_capacity(acc_kinds.len());
    for (agg_idx, kind) in acc_kinds.iter().enumerate() {
        if let AccKind::CountDistinct(dt) = kind {
            out.push(Some(DistinctSlotSpill::new(
                agg_idx,
                group_types,
                dt.clone(),
                ctx,
            )?));
        } else {
            out.push(None);
        }
    }
    Ok(out)
}

/// Partitioned spillable hash aggregation sink supporting Shape B SQL and `sessions` aggregates.
pub struct HashAgg {
    spec: HashAggSpec,
    acc_kinds: Vec<AccKind>,
    group_types: Vec<DataType>,
    input_schema: Arc<Schema>,
    output_schema: Arc<Schema>,
    partial_schema: Arc<Schema>,
    ctx: ExecContext,
    global_states: Option<Vec<AccState>>,
    table: GroupTable,
    spilled: bool,
    partition_writers: Vec<Option<SpillAppender>>,
    distinct_spills: Vec<Option<DistinctSlotSpill>>,
    max_batch_bytes: usize,
    res: Reservation,
    unspillable_res: Reservation,
    scratch_rows: Vec<usize>,
    scratch_group_ids: Vec<u32>,
    scratch_dict_to_gi: Vec<u32>,
}

impl fmt::Debug for HashAgg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashAgg")
            .field("group_by_cols", &self.spec.group_by.len())
            .field("aggs", &self.spec.aggs.len())
            .field("buffered_groups", &self.table.num_groups())
            .field("spilled", &self.spilled)
            .field("reserved_bytes", &self.res.size())
            .field("unspillable_bytes", &self.unspillable_res.size())
            .finish()
    }
}

impl HashAgg {
    /// Creates a new [`HashAgg`] sink validated against `input_schema`.
    pub fn new(
        spec: HashAggSpec,
        input_schema: Arc<Schema>,
        ctx: ExecContext,
    ) -> Result<Self, QueryError> {
        let mut group_types = Vec::with_capacity(spec.group_by.len());
        let mut out_fields = Vec::with_capacity(spec.group_by.len() + spec.aggs.len());
        let mut partial_fields = Vec::with_capacity(spec.group_by.len() + spec.aggs.len() * 2);

        for (i, (name, expr)) in spec.group_by.iter().enumerate() {
            if name.is_empty() {
                return Err(InvalidQuery::new("group_by output name cannot be empty", None).into());
            }
            validate_expr_against_schema(expr, &input_schema)?;
            let dt = expr.data_type();
            let nullable = match expr {
                Expr::Column { index, .. } => {
                    input_schema.fields().get(*index).is_none_or(|f| f.nullable)
                }
                _ => true,
            };
            group_types.push(dt.clone());
            out_fields.push(Field::new(name.clone(), dt.clone(), nullable));
            partial_fields.push(Field::new(format!("g_{i}"), dt, true));
        }

        let mut acc_kinds = Vec::with_capacity(spec.aggs.len());
        for (agg_idx, agg) in spec.aggs.iter().enumerate() {
            let kind = resolve_acc_kind(agg, &input_schema)?;
            out_fields.push(kind.output_field(&agg.output_name));
            partial_fields.extend(kind.partial_fields(agg_idx));
            acc_kinds.push(kind);
        }

        let output_schema = Arc::new(Schema::try_new(out_fields)?);
        let partial_schema = Arc::new(Schema::try_new(partial_fields)?);

        let is_grouped = !spec.group_by.is_empty();
        let has_count_distinct = acc_kinds
            .iter()
            .any(|k| matches!(k, AccKind::CountDistinct(_)));
        let can_spill = is_grouped || has_count_distinct;
        let global_states = if is_grouped {
            None
        } else {
            Some(acc_kinds.iter().map(AccKind::make_state).collect())
        };

        let table = GroupTable::new(acc_kinds.clone());
        let distinct_spills = new_distinct_spills(&acc_kinds, &group_types, &ctx)?;
        let res = ctx.pool.register("hash_agg", can_spill);
        let unspillable_res = ctx.pool.register("hash_agg_unspillable", false);

        Ok(Self {
            spec,
            acc_kinds,
            group_types,
            input_schema,
            output_schema,
            partial_schema,
            ctx,
            global_states,
            table,
            spilled: false,
            partition_writers: Vec::new(),
            distinct_spills,
            max_batch_bytes: 0,
            res,
            unspillable_res,
            scratch_rows: Vec::new(),
            scratch_group_ids: Vec::new(),
            scratch_dict_to_gi: Vec::new(),
        })
    }

    /// Combines multiple per-worker [`HashAgg`] sinks into finalized output [`Batch`]es.
    ///
    /// When `sinks` is empty and `spec.group_by.is_empty()`, emits the 1-row default global-agg batch.
    pub fn merge_sinks(
        sinks: Vec<Self>,
        spec: &HashAggSpec,
        input_schema: &Schema,
        ctx: &ExecContext,
    ) -> Result<Vec<Batch>, QueryError> {
        let combined = Self::combine_sinks_into(sinks, spec, input_schema, ctx)?;
        combined.into_batches()
    }

    /// Combines multiple per-worker [`HashAgg`] sinks into a streaming [`PartitionStream`] of
    /// finalized output [`Batch`]es (one spill partition at a time without materializing all groups).
    pub fn combine_sinks_to_stream(
        sinks: Vec<Self>,
        spec: &HashAggSpec,
        input_schema: &Schema,
        ctx: &ExecContext,
    ) -> Result<Box<dyn PartitionStream>, QueryError> {
        let combined = Self::combine_sinks_into(sinks, spec, input_schema, ctx)?;
        combined.into_stream()
    }

    fn combine_sinks_into(
        mut sinks: Vec<Self>,
        spec: &HashAggSpec,
        input_schema: &Schema,
        ctx: &ExecContext,
    ) -> Result<Self, QueryError> {
        for sink in &sinks {
            if sink.input_schema.as_ref() != input_schema {
                return Err(ColumnError::InvalidBatch {
                    reason: "HashAgg sink input schema does not match",
                }
                .into());
            }
            if sink.spec != *spec {
                return Err(InvalidQuery::new("HashAgg sink spec does not match", None).into());
            }
        }
        if sinks.is_empty() {
            return Self::new(spec.clone(), Arc::new(input_schema.clone()), ctx.clone());
        }
        if sinks.len() == 1 {
            return sinks
                .pop()
                .ok_or_else(|| QueryError::internal("missing HashAgg sink"));
        }

        let mut in_mem = Vec::with_capacity(sinks.len());
        let mut spilled_sinks = Vec::new();
        for s in sinks {
            if s.spilled {
                spilled_sinks.push(s);
            } else {
                in_mem.push(s);
            }
        }

        while in_mem.len() >= 4 && ctx.workers.num_workers() > 1 {
            let mut iter = in_mem.into_iter();
            let mut pairs = Vec::new();
            let mut tail = None;
            while let Some(a) = iter.next() {
                if let Some(b) = iter.next() {
                    pairs.push((a, b));
                } else {
                    tail = Some(a);
                }
            }
            let tasks: Vec<_> = pairs
                .into_iter()
                .map(|(mut a, b)| {
                    move |_worker_idx: usize| -> Result<Self, QueryError> {
                        b.drain_in_memory_into(&mut a)?;
                        Ok(a)
                    }
                })
                .collect();
            let merged_pairs = ctx.workers.run_scoped(&ctx.eval.cancel, tasks)?;
            in_mem = Vec::with_capacity(merged_pairs.len() + usize::from(tail.is_some()));
            for a in merged_pairs {
                if a.spilled {
                    spilled_sinks.push(a);
                } else {
                    in_mem.push(a);
                }
            }
            if let Some(t) = tail {
                in_mem.push(t);
            }
        }

        let mut combined = if let Some(c) = in_mem.pop() {
            c
        } else if let Some(c) = spilled_sinks.pop() {
            c
        } else {
            return Self::new(spec.clone(), Arc::new(input_schema.clone()), ctx.clone());
        };
        let mut remaining = Vec::with_capacity(in_mem.len() + spilled_sinks.len());
        remaining.extend(in_mem);
        remaining.extend(spilled_sinks);
        if remaining.is_empty() {
            return Ok(combined);
        }

        // Collect all workers' CountDistinct spills and flush in-memory sets for any slot that spilled.
        let mut spilled_distinct_slots = vec![false; combined.acc_kinds.len()];
        for (i, slot) in combined.distinct_spills.iter().enumerate() {
            if slot.as_ref().is_some_and(DistinctSlotSpill::has_spilled) {
                spilled_distinct_slots[i] = true;
            }
        }
        for s in &remaining {
            for (i, slot) in s.distinct_spills.iter().enumerate() {
                if slot.as_ref().is_some_and(DistinctSlotSpill::has_spilled) {
                    spilled_distinct_slots[i] = true;
                }
            }
        }
        for (i, &is_spilled) in spilled_distinct_slots.iter().enumerate() {
            if is_spilled {
                combined.flush_distinct_slot_idx(i)?;
                combined.finish_distinct_slot_idx(i);
            }
        }

        let partial_schema = combined.partial_schema();
        for mut sink in remaining {
            merge_distinct_spills_into(&mut sink, &mut combined)?;
            if !sink.spilled {
                sink.drain_in_memory_into(&mut combined)?;
            } else {
                let spill_files = sink.finish_into_spill_files()?;
                let mut reader_res = ctx.pool.register("hash_agg_combine_read", false);
                let mut max_frame_bytes = target_spill_frame_bytes(ctx);
                for file in spill_files {
                    let mut reader = file.open_reader(Arc::clone(&partial_schema))?;
                    loop {
                        if combined.table.num_groups() > 0 {
                            if let Err(ColumnError::MemoryLimit { .. }) =
                                reader_res.try_grow(max_frame_bytes)
                            {
                                reader_res.free();
                                combined.drain_table_to_writers(0)?;
                            } else {
                                reader_res.shrink(max_frame_bytes);
                            }
                        }
                        let Some(b) = reader.next_batch(Some(&mut reader_res))? else {
                            break;
                        };
                        max_frame_bytes = max_frame_bytes.max(b.memory_bytes());
                        combined.consume_partial_batch(&b)?;
                        drop(b);
                        reader_res.free();
                    }
                }
            }
        }
        // If `combined` itself spilled additional CountDistinct slots during combine, absorb all remaining
        // in-memory values for those slots from `combined`.
        for i in 0..combined.distinct_spills.len() {
            if combined.distinct_spills[i]
                .as_ref()
                .is_some_and(DistinctSlotSpill::has_spilled)
            {
                combined.flush_distinct_slot_idx(i)?;
                combined.finish_distinct_slot_idx(i);
            }
        }
        Ok(combined)
    }

    fn any_distinct_spilled(&self) -> bool {
        self.distinct_spills
            .iter()
            .any(|s| s.as_ref().is_some_and(DistinctSlotSpill::has_spilled))
    }

    fn flush_distinct_slot_idx(&mut self, agg_idx: usize) -> Result<bool, QueryError> {
        let Some(slot) = self.distinct_spills[agg_idx].as_mut() else {
            return Ok(false);
        };
        if let Some(states) = self.global_states.as_mut() {
            let other_sp: usize = states
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != agg_idx)
                .map(|(_, s)| s.spillable_heap_bytes())
                .sum();
            return flush_distinct_slot_global(
                slot,
                &mut states[agg_idx],
                &mut self.res,
                other_sp,
                &self.ctx,
            );
        }
        flush_distinct_slot_grouped(
            slot,
            &mut self.table,
            &self.group_types,
            &mut self.res,
            &self.ctx,
        )
    }

    fn finish_distinct_slot_idx(&mut self, agg_idx: usize) {
        if let Some(slot) = self.distinct_spills[agg_idx].as_mut() {
            slot.finish_into_files(&self.ctx);
        }
    }

    fn finalize_spilled_global_distinct(&mut self) -> Result<(), QueryError> {
        let Some(states) = self.global_states.as_mut() else {
            return Ok(());
        };
        for (agg_idx, slot_opt) in self.distinct_spills.iter_mut().enumerate() {
            let Some(slot) = slot_opt.as_mut() else {
                continue;
            };
            if !slot.has_spilled() {
                continue;
            }
            let other_sp: usize = states
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != agg_idx)
                .map(|(_, s)| s.spillable_heap_bytes())
                .sum();
            flush_distinct_slot_global(
                slot,
                &mut states[agg_idx],
                &mut self.res,
                other_sp,
                &self.ctx,
            )?;
            slot.finish_into_files(&self.ctx);
            let files = std::mem::take(&mut slot.files);
            let count = count_distinct_global_from_files(
                files,
                &slot.row_schema,
                &slot.distinct_type,
                &self.ctx,
            )?;
            states[agg_idx] = AccState::CountDistinctFinal(count);
        }
        let cur_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
        self.res.resize(cur_sp)?;
        Ok(())
    }

    /// Consumes this [`HashAgg`] sink and streams finalized groups as a [`PartitionStream`].
    pub fn into_stream(mut self) -> Result<Box<dyn PartitionStream>, QueryError> {
        let batch_size = self.ctx.batch_size.max(1);
        if self.global_states.is_some() {
            if self.any_distinct_spilled() {
                self.finalize_spilled_global_distinct()?;
            }
            let states = self
                .global_states
                .take()
                .ok_or_else(|| QueryError::internal("missing global states"))?;
            return Ok(Box::new(HashAggStream {
                group_types: self.group_types,
                acc_kinds: self.acc_kinds,
                partial_schema: self.partial_schema,
                output_schema: self.output_schema,
                ctx: self.ctx,
                batch_size,
                active: Some(HashAggInMemoryRows {
                    keys: Vec::new(),
                    states: vec![Some(states)],
                    pos: 0,
                    res: self.res,
                    unspillable_res: self.unspillable_res,
                }),
                active_stream: None,
                tasks: VecDeque::new(),
                done: false,
            }));
        }

        if self.any_distinct_spilled() {
            return self.finalize_grouped_spilled_distinct_to_stream();
        }

        if !self.spilled {
            self.table.slots = Vec::new();
            self.table.hashes = Vec::new();
            let keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut self.table.keys)
                .into_iter()
                .map(Some)
                .collect();
            let states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut self.table.states)
                .into_iter()
                .map(Some)
                .collect();
            self.table.spillable_bytes = 0;
            self.table.unspillable_bytes = 0;
            let active = if states.is_empty() {
                self.res.free();
                self.unspillable_res.free();
                None
            } else {
                shrink_res_to_remaining(&keys, &states, &mut self.res, &mut self.unspillable_res);
                Some(HashAggInMemoryRows {
                    keys,
                    states,
                    pos: 0,
                    res: self.res,
                    unspillable_res: self.unspillable_res,
                })
            };
            return Ok(Box::new(HashAggStream {
                group_types: self.group_types,
                acc_kinds: self.acc_kinds,
                partial_schema: self.partial_schema,
                output_schema: self.output_schema,
                ctx: self.ctx,
                batch_size,
                active,
                active_stream: None,
                tasks: VecDeque::new(),
                done: false,
            }));
        }

        if self.table.num_groups() > 0 {
            self.drain_table_to_writers(0)?;
        }
        let writers = std::mem::take(&mut self.partition_writers);
        let mut tasks = VecDeque::new();
        for w in writers.into_iter().flatten() {
            if let Some(f) = w.finish() {
                tasks.push_back(HashAggSpillTask { file: f, depth: 0 });
            }
        }
        self.res.free();
        self.unspillable_res.free();

        Ok(Box::new(HashAggStream {
            group_types: self.group_types,
            acc_kinds: self.acc_kinds,
            partial_schema: self.partial_schema,
            output_schema: self.output_schema,
            ctx: self.ctx,
            batch_size,
            active: None,
            active_stream: None,
            tasks,
            done: false,
        }))
    }

    fn finalize_grouped_spilled_distinct_to_stream(
        mut self,
    ) -> Result<Box<dyn PartitionStream>, QueryError> {
        // Ensure ALL CountDistinct slots (even those with small remaining in-memory sets)
        // flush uniformly into distinct_spills before feeding the left-outer groups stream.
        for i in 0..self.distinct_spills.len() {
            if self.distinct_spills[i].is_some() {
                self.flush_distinct_slot_idx(i)?;
                self.finish_distinct_slot_idx(i);
            }
        }

        let group_sort_keys: Vec<SortKey> = self
            .group_types
            .iter()
            .enumerate()
            .map(|(i, dt)| SortKey {
                expr: Expr::Column {
                    index: i,
                    name: format!("g_{i}"),
                    data_type: dt.clone(),
                },
                descending: false,
                nulls_first: false,
            })
            .collect();

        let mut left_sort = ExternalSort::new(
            Arc::clone(&self.output_schema),
            group_sort_keys.clone(),
            None,
            self.ctx.clone(),
        );
        let mut left_in_res = self.ctx.pool.register("hash_agg_left_in", false);

        if !self.spilled {
            self.table.slots = Vec::new();
            self.table.hashes = Vec::new();
            let mut keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut self.table.keys)
                .into_iter()
                .map(Some)
                .collect();
            let mut states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut self.table.states)
                .into_iter()
                .map(Some)
                .collect();
            self.table.spillable_bytes = 0;
            self.table.unspillable_bytes = 0;
            shrink_res_to_remaining(&keys, &states, &mut self.res, &mut self.unspillable_res);

            let batch_size = self.ctx.batch_size.max(1);
            let mut pos = 0usize;
            while pos < states.len() {
                let end = (pos + batch_size).min(states.len());
                let mut chunk_keys = Vec::with_capacity(end - pos);
                let mut chunk_states = Vec::with_capacity(end - pos);
                for gi in pos..end {
                    if let (Some(k), Some(s)) = (keys[gi].take(), states[gi].take()) {
                        chunk_keys.push(k);
                        chunk_states.push(s);
                    }
                }
                let (c_sp, c_unsp) = chunk_owned_bytes(&chunk_keys, &chunk_states);
                self.res.shrink(c_sp);
                self.unspillable_res.shrink(c_unsp);
                let b = build_output_batch(
                    Arc::clone(&self.output_schema),
                    &self.group_types,
                    &self.acc_kinds,
                    &chunk_keys,
                    &chunk_states,
                    &self.ctx.eval,
                    &mut left_in_res,
                )?;
                drop(chunk_keys);
                drop(chunk_states);
                left_sort.consume(b, &mut left_in_res)?;
                left_in_res.free();
                pos = end;
            }
            drop(keys);
            drop(states);
            self.res.free();
            self.unspillable_res.free();
        } else {
            if self.table.num_groups() > 0 {
                self.drain_table_to_writers(0)?;
            }
            let writers = std::mem::take(&mut self.partition_writers);
            let mut tasks = VecDeque::new();
            for w in writers.into_iter().flatten() {
                if let Some(f) = w.finish() {
                    tasks.push_back(HashAggSpillTask { file: f, depth: 0 });
                }
            }
            self.res.free();
            self.unspillable_res.free();

            let mut part_distinct =
                new_distinct_spills(&self.acc_kinds, &self.group_types, &self.ctx)?;
            for slot in part_distinct.iter_mut().flatten() {
                slot.spilled = true;
            }
            let layout = AggLayout {
                group_types: &self.group_types,
                acc_kinds: &self.acc_kinds,
                partial_schema: &self.partial_schema,
                output_schema: &self.output_schema,
            };
            while let Some(task) = tasks.pop_front() {
                match fold_spill_partition_or_repartition(
                    &layout,
                    &self.ctx,
                    &self.ctx.eval.cancel,
                    task.file,
                    task.depth,
                    Some(&mut part_distinct),
                )? {
                    FoldPartitionResult::Empty => {}
                    FoldPartitionResult::Ready(mut mem) => {
                        let batch_size = self.ctx.batch_size.max(1);
                        while mem.pos < mem.states.len() {
                            let end = (mem.pos + batch_size).min(mem.states.len());
                            let mut chunk_keys = Vec::with_capacity(end - mem.pos);
                            let mut chunk_states = Vec::with_capacity(end - mem.pos);
                            for gi in mem.pos..end {
                                if let (Some(k), Some(s)) =
                                    (mem.keys[gi].take(), mem.states[gi].take())
                                {
                                    chunk_keys.push(k);
                                    chunk_states.push(s);
                                }
                            }
                            mem.pos = end;
                            let (c_sp, c_unsp) = chunk_owned_bytes(&chunk_keys, &chunk_states);
                            mem.res.shrink(c_sp);
                            mem.unspillable_res.shrink(c_unsp);
                            let b = build_output_batch(
                                Arc::clone(&self.output_schema),
                                &self.group_types,
                                &self.acc_kinds,
                                &chunk_keys,
                                &chunk_states,
                                &self.ctx.eval,
                                &mut left_in_res,
                            )?;
                            drop(chunk_keys);
                            drop(chunk_states);
                            left_sort.consume(b, &mut left_in_res)?;
                            left_in_res.free();
                        }
                        mem.res.free();
                        mem.unspillable_res.free();
                    }
                    FoldPartitionResult::Repartitioned(sub_tasks) => {
                        for st in sub_tasks.into_iter().rev() {
                            tasks.push_front(st);
                        }
                    }
                    FoldPartitionResult::Stream(mut stream) => {
                        while let Some(b) =
                            stream.next_batch(&self.ctx.eval.cancel, Some(&mut left_in_res))?
                        {
                            left_sort.consume(b, &mut left_in_res)?;
                            left_in_res.free();
                        }
                    }
                }
            }
            // Merge any CountDistinct entries extracted from pre-spill partial partition files
            // into `self.distinct_spills`.
            for (i, slot_opt) in part_distinct.into_iter().enumerate() {
                if let (Some(mut src), Some(dst)) = (slot_opt, self.distinct_spills[i].as_mut()) {
                    src.finish_into_files(&self.ctx);
                    if !src.files.is_empty() {
                        dst.spilled = true;
                        dst.files.append(&mut src.files);
                    }
                }
            }
        }
        drop(left_in_res);

        let left_stream = left_sort.into_stream()?;
        let mut right_streams: Vec<(usize, Box<dyn PartitionStream>)> = Vec::new();

        for (agg_idx, slot_opt) in self.distinct_spills.iter_mut().enumerate() {
            let Some(slot) = slot_opt.as_mut() else {
                continue;
            };
            if !slot.has_spilled() {
                continue;
            }
            slot.finish_into_files(&self.ctx);
            let files = std::mem::take(&mut slot.files);
            if files.is_empty() {
                continue;
            }

            let mut val_sort_keys = group_sort_keys.clone();
            val_sort_keys.push(SortKey {
                expr: Expr::Column {
                    index: self.group_types.len(),
                    name: "d_val".to_owned(),
                    data_type: slot.distinct_type.clone(),
                },
                descending: false,
                nulls_first: false,
            });
            let mut d_sort = ExternalSort::new(
                Arc::clone(&slot.row_schema),
                val_sort_keys,
                None,
                self.ctx.clone(),
            );
            let mut d_res = self.ctx.pool.register("distinct_sort_in", false);
            for file in files {
                let mut reader = file.open_reader(Arc::clone(&slot.row_schema))?;
                while let Some(b) = reader.next_batch(Some(&mut d_res))? {
                    d_sort.consume(b, &mut d_res)?;
                    d_res.free();
                }
            }
            drop(d_res);

            let sorted_d = d_sort.into_stream()?;
            let count_stream = DistinctCountPerGroupStream::new(
                sorted_d,
                &slot.row_schema,
                self.group_types.clone(),
                &self.ctx,
            )?;
            right_streams.push((agg_idx, Box::new(count_stream)));
        }

        Ok(Box::new(DistinctLeftOuterJoinStream::new(
            self.output_schema,
            self.group_types,
            group_sort_keys,
            left_stream,
            right_streams,
            self.ctx,
        )))
    }

    /// Output schema of finalized batches produced by [`HashAgg::into_batches`].
    pub fn output_schema(&self) -> Arc<Schema> {
        Arc::clone(&self.output_schema)
    }

    /// Partial-state batch schema used for spilling and multi-worker combine.
    pub fn partial_schema(&self) -> Arc<Schema> {
        Arc::clone(&self.partial_schema)
    }

    /// Finalizes all buffered or spilled groups and emits output [`Batch`]es.
    ///
    /// For global aggregation (`group_by.is_empty()`), always emits 1 row even on 0 input rows.
    /// For spilled grouped aggregation, merges one partition at a time with salted re-partitioning
    /// up to depth 4 (`QueryError::TooLarge` on exceeding depth 4).
    pub fn into_batches(mut self) -> Result<Vec<Batch>, QueryError> {
        if self.global_states.is_some() {
            if self.any_distinct_spilled() {
                self.finalize_spilled_global_distinct()?;
            }
            let states = self
                .global_states
                .take()
                .ok_or_else(|| QueryError::internal("missing global states"))?;
            let batch = build_output_batch(
                Arc::clone(&self.output_schema),
                &self.group_types,
                &self.acc_kinds,
                &[],
                &[states],
                &self.ctx.eval,
                &mut self.res,
            )?;
            self.res.free();
            self.unspillable_res.free();
            return Ok(vec![batch]);
        }

        if self.any_distinct_spilled() {
            let cancel = self.ctx.eval.cancel.clone();
            let mut stream = self.into_stream()?;
            let mut out = Vec::new();
            while let Some(b) = stream.next_batch(&cancel, None)? {
                out.push(b);
            }
            return Ok(out);
        }

        if !self.spilled {
            let keys = std::mem::take(&mut self.table.keys);
            let states = std::mem::take(&mut self.table.states);
            self.table
                .clear_and_free(&mut self.res, &mut self.unspillable_res);
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let layout = AggLayout {
                group_types: &self.group_types,
                acc_kinds: &self.acc_kinds,
                partial_schema: &self.partial_schema,
                output_schema: &self.output_schema,
            };
            return emit_chunked_output_batches(
                &layout,
                &keys,
                &states,
                self.ctx.batch_size.max(1),
                &self.ctx.eval,
                &mut self.res,
            );
        }

        // Spilled path: flush any leftover in-memory rows, close writers, and merge each partition.
        if self.table.num_groups() > 0 {
            self.drain_table_to_writers(0)?;
        }
        let writers = std::mem::take(&mut self.partition_writers);
        let mut files: Vec<SpillFile> = Vec::with_capacity(writers.len());
        for w in writers.into_iter().flatten() {
            if let Some(f) = w.finish() {
                files.push(f);
            }
        }
        self.res.free();
        self.unspillable_res.free();

        let mut out = Vec::new();
        for file in files {
            self.merge_spill_partition(file, 0, &mut out)?;
        }
        Ok(out)
    }

    fn merge_spill_partition(
        &mut self,
        file: SpillFile,
        depth: usize,
        out: &mut Vec<Batch>,
    ) -> Result<(), QueryError> {
        let layout = AggLayout {
            group_types: &self.group_types,
            acc_kinds: &self.acc_kinds,
            partial_schema: &self.partial_schema,
            output_schema: &self.output_schema,
        };
        match fold_spill_partition_or_repartition(
            &layout,
            &self.ctx,
            &self.ctx.eval.cancel,
            file,
            depth,
            None,
        )? {
            FoldPartitionResult::Empty => Ok(()),
            FoldPartitionResult::Ready(mut mem) => {
                let keys: Vec<Vec<KeyAtom>> = mem.keys.into_iter().flatten().collect();
                let states: Vec<Vec<AccState>> = mem.states.into_iter().flatten().collect();
                mem.unspillable_res.free();
                mem.res.free();
                let batches = emit_chunked_output_batches(
                    &layout,
                    &keys,
                    &states,
                    self.ctx.batch_size.max(1),
                    &self.ctx.eval,
                    &mut mem.res,
                )?;
                out.extend(batches);
                Ok(())
            }
            FoldPartitionResult::Repartitioned(sub_tasks) => {
                for task in sub_tasks {
                    self.merge_spill_partition(task.file, task.depth, out)?;
                }
                Ok(())
            }
            FoldPartitionResult::Stream(mut stream) => {
                while let Some(b) = stream.next_batch(&self.ctx.eval.cancel, None)? {
                    out.push(b);
                }
                Ok(())
            }
        }
    }

    fn ensure_partition_writers(&mut self) {
        if self.partition_writers.is_empty() {
            self.partition_writers = (0..NUM_SPILL_PARTITIONS).map(|_| None).collect();
        }
    }

    fn drain_table_to_writers(&mut self, mix_round: u64) -> Result<(), QueryError> {
        flush_distinct_slots_grouped(
            &mut self.distinct_spills,
            true,
            &mut self.table,
            &self.group_types,
            &mut self.res,
            &self.ctx,
        )?;
        self.ensure_partition_writers();
        let frame_cap = target_spill_frame_bytes(&self.ctx);
        let layout = AggLayout {
            group_types: &self.group_types,
            acc_kinds: &self.acc_kinds,
            partial_schema: &self.partial_schema,
            output_schema: &self.output_schema,
        };
        let mut group_state = GroupTableState {
            table: &mut self.table,
            res: &mut self.res,
            unspillable_res: &mut self.unspillable_res,
        };
        drain_group_table_to_writers(
            &layout,
            &mut group_state,
            mix_round,
            frame_cap,
            &self.ctx,
            &mut self.partition_writers,
        )?;
        self.spilled = true;
        Ok(())
    }

    fn consume_partial_batch(&mut self, batch: &Batch) -> Result<(), QueryError> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(states) = self.global_states.as_mut() {
            let cols: Vec<&Column> = batch.columns().iter().map(Arc::as_ref).collect();
            let num_rows = batch.num_rows();
            for row in 0..num_rows {
                let mut offset = 0usize;
                for agg_idx in 0..states.len() {
                    let kind = &self.acc_kinds[agg_idx];
                    let width = kind.partial_col_count();
                    let slice = &cols[offset..offset + width];
                    if matches!(kind, AccKind::CountDistinct(_))
                        && self.distinct_spills[agg_idx]
                            .as_ref()
                            .is_some_and(DistinctSlotSpill::has_spilled)
                    {
                        if let Some(slot) = self.distinct_spills[agg_idx].as_mut() {
                            spill_global_distinct_partial_list(slot, slice[0], row, &self.ctx)?;
                        }
                        offset += width;
                        continue;
                    }
                    let (d_sp, d_unsp) = states[agg_idx].estimate_merge_growth(slice, row);
                    if d_sp > 0
                        && let Err(err) = self.res.try_grow(d_sp)
                    {
                        if matches!(err, ColumnError::MemoryLimit { .. }) {
                            if matches!(kind, AccKind::CountDistinct(_)) {
                                let other_sp: usize = states
                                    .iter()
                                    .enumerate()
                                    .filter(|&(i, _)| i != agg_idx)
                                    .map(|(_, s)| s.spillable_heap_bytes())
                                    .sum();
                                if let Some(slot) = self.distinct_spills[agg_idx].as_mut() {
                                    flush_distinct_slot_global(
                                        slot,
                                        &mut states[agg_idx],
                                        &mut self.res,
                                        other_sp,
                                        &self.ctx,
                                    )?;
                                    slot.spilled = true;
                                    spill_global_distinct_partial_list(
                                        slot, slice[0], row, &self.ctx,
                                    )?;
                                }
                                offset += width;
                                continue;
                            }
                            if flush_global_distinct_sets_inner(
                                states,
                                &mut self.distinct_spills,
                                &mut self.res,
                                &self.ctx,
                            )? {
                                self.res.try_grow(d_sp)?;
                            } else {
                                return Err(err.into());
                            }
                        } else {
                            return Err(err.into());
                        }
                    }
                    if d_unsp > 0
                        && let Err(err) = self.unspillable_res.try_grow(d_unsp)
                    {
                        if matches!(err, ColumnError::MemoryLimit { .. })
                            && flush_global_distinct_sets_inner(
                                states,
                                &mut self.distinct_spills,
                                &mut self.res,
                                &self.ctx,
                            )?
                        {
                            self.unspillable_res.try_grow(d_unsp)?;
                        } else {
                            return Err(err.into());
                        }
                    }
                    states[agg_idx].merge_row(kind, slice, row)?;
                    offset += width;
                }
            }
            let target_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
            let target_unsp: usize = states.iter().map(AccState::unspillable_heap_bytes).sum();
            if let Err(err) = self.res.resize(target_sp) {
                if matches!(err, ColumnError::MemoryLimit { .. })
                    && flush_global_distinct_sets_inner(
                        states,
                        &mut self.distinct_spills,
                        &mut self.res,
                        &self.ctx,
                    )?
                {
                    let target_sp2: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
                    self.res.resize(target_sp2)?;
                } else {
                    return Err(err.into());
                }
            }
            if let Err(err) = self.unspillable_res.resize(target_unsp) {
                if matches!(err, ColumnError::MemoryLimit { .. })
                    && flush_global_distinct_sets_inner(
                        states,
                        &mut self.distinct_spills,
                        &mut self.res,
                        &self.ctx,
                    )?
                {
                    self.unspillable_res.resize(target_unsp)?;
                } else {
                    return Err(err.into());
                }
            }
            return Ok(());
        }

        let mut start_row = 0usize;
        if !self.spilled {
            let layout = AggLayout {
                group_types: &self.group_types,
                acc_kinds: &self.acc_kinds,
                partial_schema: &self.partial_schema,
                output_schema: &self.output_schema,
            };
            loop {
                let mut group_state = GroupTableState {
                    table: &mut self.table,
                    res: &mut self.res,
                    unspillable_res: &mut self.unspillable_res,
                };
                match fold_partial_batch_into_table(
                    batch,
                    start_row,
                    &layout,
                    &mut group_state,
                    0,
                    0,
                    &self.ctx.eval,
                )? {
                    None => return Ok(()),
                    Some(failed_row) => {
                        if flush_distinct_slots_grouped(
                            &mut self.distinct_spills,
                            false,
                            &mut self.table,
                            &self.group_types,
                            &mut self.res,
                            &self.ctx,
                        )? {
                            start_row = failed_row;
                            continue;
                        }
                        self.drain_table_to_writers(0)?;
                        start_row = failed_row;
                        break;
                    }
                }
            }
        }

        // Already spilled: flush any CountDistinct lists for spilled slots before routing,
        // then route remaining unfolded rows directly into the 32 partial spill writers.
        self.ensure_partition_writers();
        let frame_cap = target_spill_frame_bytes(&self.ctx);
        route_partial_batch_to_writers(
            batch,
            start_row,
            self.group_types.len(),
            0,
            frame_cap,
            &self.ctx,
            &mut self.partition_writers,
        )
    }

    fn drain_in_memory_into(mut self, combined: &mut HashAgg) -> Result<(), QueryError> {
        merge_distinct_spills_into(&mut self, combined)?;

        if let Some(mut other_states) = self.global_states.take() {
            if combined.global_states.is_none() {
                return Err(QueryError::internal("missing combined global states"));
            }
            for agg_idx in 0..other_states.len() {
                let mut other_state =
                    std::mem::replace(&mut other_states[agg_idx], AccState::Count(0));
                let remaining_sp: usize = other_states[agg_idx + 1..]
                    .iter()
                    .map(AccState::spillable_heap_bytes)
                    .sum();
                let remaining_unsp: usize = other_states[agg_idx + 1..]
                    .iter()
                    .map(AccState::unspillable_heap_bytes)
                    .sum();

                if combined.distinct_spills[agg_idx]
                    .as_ref()
                    .is_some_and(DistinctSlotSpill::has_spilled)
                {
                    if let Some(slot) = combined.distinct_spills[agg_idx].as_mut() {
                        flush_distinct_slot_global(
                            slot,
                            &mut other_state,
                            &mut self.res,
                            remaining_sp,
                            &self.ctx,
                        )?;
                    }
                    if self.res.size() > remaining_sp {
                        self.res.shrink(self.res.size() - remaining_sp);
                    }
                    if self.unspillable_res.size() > remaining_unsp {
                        self.unspillable_res
                            .shrink(self.unspillable_res.size() - remaining_unsp);
                    }
                    continue;
                }

                for attempt in 0..2 {
                    let (need_sp, need_unsp, cur_sp, cur_unsp) = {
                        let Some(c_states) = combined.global_states.as_ref() else {
                            return Err(QueryError::internal("missing combined global states"));
                        };
                        let (ns, nu) = c_states[agg_idx].estimate_merge_state_growth(&other_state);
                        let cs: usize = c_states.iter().map(AccState::spillable_heap_bytes).sum();
                        let cu: usize = c_states.iter().map(AccState::unspillable_heap_bytes).sum();
                        (ns, nu, cs, cu)
                    };
                    let target_sp = cur_sp.saturating_add(need_sp);
                    let target_unsp = cur_unsp.saturating_add(need_unsp);
                    let sp_res = if target_sp > combined.res.size() {
                        let delta = target_sp - combined.res.size();
                        if attempt == 0 {
                            try_grow_chunked(&mut combined.res, delta, &self.ctx.pool)
                        } else {
                            combined.res.try_grow(delta)
                        }
                    } else {
                        Ok(())
                    };
                    let unsp_res =
                        if sp_res.is_ok() && target_unsp > combined.unspillable_res.size() {
                            combined
                                .unspillable_res
                                .try_grow(target_unsp - combined.unspillable_res.size())
                        } else {
                            Ok(())
                        };
                    match sp_res.and(unsp_res) {
                        Ok(()) => {
                            let Some(c_states) = combined.global_states.as_mut() else {
                                return Err(QueryError::internal("missing combined global states"));
                            };
                            c_states[agg_idx].merge_state(&self.acc_kinds[agg_idx], other_state)?;
                            if self.res.size() > remaining_sp {
                                self.res.shrink(self.res.size() - remaining_sp);
                            }
                            if self.unspillable_res.size() > remaining_unsp {
                                self.unspillable_res
                                    .shrink(self.unspillable_res.size() - remaining_unsp);
                            }
                            break;
                        }
                        Err(ColumnError::MemoryLimit { .. }) => {
                            let dst_moves_unsp =
                                combined.global_states.as_ref().is_some_and(|cs| {
                                    match &cs[agg_idx] {
                                        AccState::Percentile(v) => v.is_empty(),
                                        AccState::ArrayAgg { values, .. } => values.is_empty(),
                                        _ => false,
                                    }
                                });
                            let self_keep_sp =
                                remaining_sp.saturating_add(other_state.spillable_heap_bytes());
                            let self_keep_unsp = if dst_moves_unsp {
                                remaining_unsp
                            } else {
                                remaining_unsp.saturating_add(other_state.unspillable_heap_bytes())
                            };
                            if self.res.size() > self_keep_sp {
                                self.res.shrink(self.res.size() - self_keep_sp);
                            }
                            if self.unspillable_res.size() > self_keep_unsp {
                                self.unspillable_res
                                    .shrink(self.unspillable_res.size() - self_keep_unsp);
                            }
                            if combined.res.size() > cur_sp {
                                combined.res.shrink(combined.res.size() - cur_sp);
                            }
                            if combined.unspillable_res.size() > cur_unsp {
                                combined
                                    .unspillable_res
                                    .shrink(combined.unspillable_res.size() - cur_unsp);
                            }
                            if let Some(c_states) = combined.global_states.as_mut() {
                                let _ = flush_global_distinct_sets_inner(
                                    c_states,
                                    &mut combined.distinct_spills,
                                    &mut combined.res,
                                    &self.ctx,
                                )?;
                            }
                            if matches!(self.acc_kinds[agg_idx], AccKind::CountDistinct(_)) {
                                if let Some(slot) = combined.distinct_spills[agg_idx].as_mut() {
                                    flush_distinct_slot_global(
                                        slot,
                                        &mut other_state,
                                        &mut self.res,
                                        remaining_sp,
                                        &self.ctx,
                                    )?;
                                    slot.spilled = true;
                                }
                                if self.res.size() > remaining_sp {
                                    self.res.shrink(self.res.size() - remaining_sp);
                                }
                                if self.unspillable_res.size() > remaining_unsp {
                                    self.unspillable_res
                                        .shrink(self.unspillable_res.size() - remaining_unsp);
                                }
                                break;
                            }
                            if attempt == 0 {
                                continue;
                            }
                            return Err(QueryError::TooLarge);
                        }
                        Err(other_err) => return Err(other_err.into()),
                    }
                }
            }
            self.res.free();
            self.unspillable_res.free();
            if let Some(c_states) = combined.global_states.as_mut() {
                let target_sp: usize = c_states.iter().map(AccState::spillable_heap_bytes).sum();
                let target_unsp: usize =
                    c_states.iter().map(AccState::unspillable_heap_bytes).sum();
                if let Err(err) = combined.res.resize(target_sp) {
                    if matches!(err, ColumnError::MemoryLimit { .. })
                        && flush_global_distinct_sets_inner(
                            c_states,
                            &mut combined.distinct_spills,
                            &mut combined.res,
                            &self.ctx,
                        )?
                    {
                        let target_sp2: usize =
                            c_states.iter().map(AccState::spillable_heap_bytes).sum();
                        combined.res.resize(target_sp2)?;
                    } else {
                        return Err(err.into());
                    }
                }
                if let Err(err) = combined.unspillable_res.resize(target_unsp) {
                    if matches!(err, ColumnError::MemoryLimit { .. })
                        && flush_global_distinct_sets_inner(
                            c_states,
                            &mut combined.distinct_spills,
                            &mut combined.res,
                            &self.ctx,
                        )?
                    {
                        combined.unspillable_res.resize(target_unsp)?;
                    } else {
                        return Err(err.into());
                    }
                }
            }
            return Ok(());
        }

        if combined.spilled {
            if self.table.num_groups() == 0 {
                self.table
                    .clear_and_free(&mut self.res, &mut self.unspillable_res);
                return Ok(());
            }
            self.table.slots = Vec::new();
            let hashes = std::mem::take(&mut self.table.hashes);
            let mut keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut self.table.keys)
                .into_iter()
                .map(Some)
                .collect();
            let mut states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut self.table.states)
                .into_iter()
                .map(Some)
                .collect();
            self.table.spillable_bytes = 0;
            self.table.unspillable_bytes = 0;
            shrink_res_to_remaining(&keys, &states, &mut self.res, &mut self.unspillable_res);

            combined.ensure_partition_writers();
            let layout = AggLayout {
                group_types: &self.group_types,
                acc_kinds: &self.acc_kinds,
                partial_schema: &self.partial_schema,
                output_schema: &self.output_schema,
            };
            drain_remaining_groups_to_writers(
                &layout,
                &hashes,
                &mut keys,
                &mut states,
                0,
                &mut self.res,
                &mut self.unspillable_res,
                &self.ctx,
                &mut combined.partition_writers,
                &mut combined.distinct_spills,
            )?;
            self.res.free();
            self.unspillable_res.free();
            return Ok(());
        }

        if self.table.num_groups() == 0 {
            self.table
                .clear_and_free(&mut self.res, &mut self.unspillable_res);
            return Ok(());
        }

        if combined.table.num_groups() == 0 {
            std::mem::swap(&mut combined.table, &mut self.table);
            std::mem::swap(&mut combined.res, &mut self.res);
            std::mem::swap(&mut combined.unspillable_res, &mut self.unspillable_res);
            self.res.free();
            self.unspillable_res.free();
            return Ok(());
        }

        self.table.slots = Vec::new();
        let hashes = std::mem::take(&mut self.table.hashes);
        let mut keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut self.table.keys)
            .into_iter()
            .map(Some)
            .collect();
        let mut states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut self.table.states)
            .into_iter()
            .map(Some)
            .collect();
        self.table.spillable_bytes = 0;
        self.table.unspillable_bytes = 0;
        let (mut self_sp_rem, mut self_unsp_rem) = remaining_owned_bytes(&keys, &states);
        if self.res.size() > self_sp_rem {
            self.res.shrink(self.res.size() - self_sp_rem);
        }
        if self.unspillable_res.size() > self_unsp_rem {
            self.unspillable_res
                .shrink(self.unspillable_res.size() - self_unsp_rem);
        }

        let frame_cap = target_spill_frame_bytes(&self.ctx);
        let quantum = RESERVATION_QUANTUM.min(self.ctx.pool.spill_share() / 8);
        let mut distinct_scratch = self.ctx.pool.register("distinct_merge_spill", false);
        let len = keys.len();
        let mut any_distinct_spilled = combined.any_distinct_spilled();

        for gi in 0..len {
            if (gi & CANCEL_CHECK_MASK) == 0 && self.ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            if any_distinct_spilled
                && let (Some(k), Some(row_states)) = (keys[gi].as_ref(), states[gi].as_mut())
            {
                for (agg_idx, slot_opt) in combined.distinct_spills.iter_mut().enumerate() {
                    if let Some(slot) = slot_opt.as_mut()
                        && slot.has_spilled()
                    {
                        let before_sp = row_states[agg_idx].spillable_heap_bytes();
                        if let Some(ds) = DrainedDistinctSet::take_from(&mut row_states[agg_idx]) {
                            self_sp_rem = self_sp_rem.saturating_sub(before_sp);
                            if self.res.size() > self_sp_rem {
                                self.res.shrink(self.res.size() - self_sp_rem);
                            }
                            write_grouped_drained_set(
                                slot,
                                &self.group_types,
                                k.as_slice(),
                                ds,
                                frame_cap,
                                &self.ctx,
                                &mut distinct_scratch,
                            )?;
                        }
                    }
                }
            }

            let mut existing = None;
            let mut drained_to_writers = false;
            for attempt in 0..3 {
                let (found_gi, need_sp, need_unsp) = {
                    let Some(k) = keys[gi].as_ref() else {
                        return Err(QueryError::internal("missing group key"));
                    };
                    let Some(row_states) = states[gi].as_ref() else {
                        return Err(QueryError::internal("missing group states"));
                    };
                    let found_gi = combined.table.lookup_by_atoms(hashes[gi], k);
                    let mut n_sp = 0usize;
                    let mut n_unsp = 0usize;
                    if let Some(dst_gi) = found_gi {
                        for (agg_idx, other_st) in row_states.iter().enumerate() {
                            let (ds, du) = combined.table.states[dst_gi][agg_idx]
                                .estimate_merge_state_growth(other_st);
                            n_sp = n_sp.saturating_add(ds);
                            n_unsp = n_unsp.saturating_add(du);
                        }
                    } else {
                        let key_sp = k.capacity() * size_of::<KeyAtom>()
                            + k.iter().map(KeyAtom::heap_bytes).sum::<usize>();
                        let states_sp: usize =
                            row_states.iter().map(AccState::spillable_heap_bytes).sum();
                        let extra_states_vec = row_states
                            .capacity()
                            .saturating_sub(combined.table.acc_kinds.len())
                            .saturating_mul(size_of::<AccState>());
                        let outer_growth = vec_growth_slots(
                            combined.table.keys.len(),
                            combined.table.keys.capacity(),
                            1,
                        )
                        .saturating_mul(
                            size_of::<u64>()
                                + size_of::<Vec<KeyAtom>>()
                                + size_of::<Vec<AccState>>(),
                        );
                        n_sp = combined
                            .table
                            .new_group_overhead(key_sp.saturating_add(extra_states_vec))
                            .saturating_add(states_sp)
                            .saturating_add(outer_growth);
                        n_unsp = row_states
                            .iter()
                            .map(AccState::unspillable_heap_bytes)
                            .sum();
                    }
                    (found_gi, n_sp, n_unsp)
                };
                existing = found_gi;

                let sp_needed_total = combined.table.spillable_bytes.saturating_add(need_sp);
                let unsp_needed_total = combined.table.unspillable_bytes.saturating_add(need_unsp);
                let sp_res = if sp_needed_total > combined.res.size() {
                    let delta = sp_needed_total - combined.res.size();
                    if attempt == 0 {
                        try_grow_chunked(&mut combined.res, delta, &self.ctx.pool)
                    } else {
                        combined.res.try_grow(delta)
                    }
                } else {
                    Ok(())
                };
                let unsp_res =
                    if sp_res.is_ok() && unsp_needed_total > combined.unspillable_res.size() {
                        combined
                            .unspillable_res
                            .try_grow(unsp_needed_total - combined.unspillable_res.size())
                    } else {
                        Ok(())
                    };

                match sp_res.and(unsp_res) {
                    Ok(()) => break,
                    Err(ColumnError::MemoryLimit { .. }) => {
                        let (self_sp_target, self_unsp_target) = if existing.is_none() {
                            if let (Some(k), Some(row_states)) =
                                (keys[gi].as_ref(), states[gi].as_ref())
                            {
                                let (gi_sp, gi_unsp) = group_owned_bytes(
                                    k.capacity(),
                                    k,
                                    row_states.capacity(),
                                    row_states,
                                );
                                (
                                    self_sp_rem.saturating_sub(gi_sp),
                                    self_unsp_rem.saturating_sub(gi_unsp),
                                )
                            } else {
                                (self_sp_rem, self_unsp_rem)
                            }
                        } else {
                            (self_sp_rem, self_unsp_rem)
                        };
                        if self.res.size() > self_sp_target {
                            self.res.shrink(self.res.size() - self_sp_target);
                        }
                        if self.unspillable_res.size() > self_unsp_target {
                            self.unspillable_res
                                .shrink(self.unspillable_res.size() - self_unsp_target);
                        }
                        if combined.res.size() > combined.table.spillable_bytes {
                            combined
                                .res
                                .shrink(combined.res.size() - combined.table.spillable_bytes);
                        }
                        if combined.unspillable_res.size() > combined.table.unspillable_bytes {
                            combined.unspillable_res.shrink(
                                combined.unspillable_res.size() - combined.table.unspillable_bytes,
                            );
                        }
                        if attempt == 0 {
                            continue;
                        }
                        if attempt == 1 {
                            let flushed_dst = flush_distinct_slots_grouped(
                                &mut combined.distinct_spills,
                                false,
                                &mut combined.table,
                                &self.group_types,
                                &mut combined.res,
                                &self.ctx,
                            )?;
                            if flushed_dst {
                                any_distinct_spilled = true;
                            }
                            let mut flushed_src = false;
                            for (agg_idx, slot_opt) in
                                combined.distinct_spills.iter_mut().enumerate()
                            {
                                let Some(slot) = slot_opt.as_mut() else {
                                    continue;
                                };
                                for idx in gi..len {
                                    if let (Some(k), Some(row_states)) =
                                        (keys[idx].as_ref(), states[idx].as_mut())
                                    {
                                        let before_row_sp =
                                            row_states[agg_idx].spillable_heap_bytes();
                                        if row_states[agg_idx].has_non_empty_distinct()
                                            && let Some(ds) = DrainedDistinctSet::take_from(
                                                &mut row_states[agg_idx],
                                            )
                                        {
                                            self_sp_rem = self_sp_rem.saturating_sub(before_row_sp);
                                            if self.res.size() > self_sp_rem {
                                                self.res.shrink(self.res.size() - self_sp_rem);
                                            }
                                            write_grouped_drained_set(
                                                slot,
                                                &self.group_types,
                                                k.as_slice(),
                                                ds,
                                                frame_cap,
                                                &self.ctx,
                                                &mut distinct_scratch,
                                            )?;
                                            slot.spilled = true;
                                            flushed_src = true;
                                            any_distinct_spilled = true;
                                        }
                                    }
                                }
                            }
                            if flushed_dst || flushed_src {
                                continue;
                            }
                        }
                        if combined.table.num_groups() > 0 {
                            combined.drain_table_to_writers(0)?;
                            let layout = AggLayout {
                                group_types: &self.group_types,
                                acc_kinds: &self.acc_kinds,
                                partial_schema: &self.partial_schema,
                                output_schema: &self.output_schema,
                            };
                            drain_remaining_groups_to_writers(
                                &layout,
                                &hashes,
                                &mut keys,
                                &mut states,
                                gi,
                                &mut self.res,
                                &mut self.unspillable_res,
                                &self.ctx,
                                &mut combined.partition_writers,
                                &mut combined.distinct_spills,
                            )?;
                            self.res.free();
                            self.unspillable_res.free();
                            drained_to_writers = true;
                            break;
                        }
                        return Err(QueryError::TooLarge);
                    }
                    Err(other_err) => return Err(other_err.into()),
                }
            }
            if drained_to_writers {
                return Ok(());
            }

            let taken_key = keys[gi]
                .take()
                .ok_or_else(|| QueryError::internal("missing group key"))?;
            let taken_states = states[gi]
                .take()
                .ok_or_else(|| QueryError::internal("missing group states"))?;
            let (gi_sp, gi_unsp) = group_owned_bytes(
                taken_key.capacity(),
                &taken_key,
                taken_states.capacity(),
                &taken_states,
            );

            if let Some(dst_gi) = existing {
                for (agg_idx, other_st) in taken_states.into_iter().enumerate() {
                    let kind = &self.acc_kinds[agg_idx];
                    let st = &mut combined.table.states[dst_gi][agg_idx];
                    let sp_before = st.spillable_heap_bytes();
                    let unsp_before = st.unspillable_heap_bytes();
                    st.merge_state(kind, other_st)?;
                    combined.table.spillable_bytes = combined
                        .table
                        .spillable_bytes
                        .saturating_sub(sp_before)
                        .saturating_add(st.spillable_heap_bytes());
                    combined.table.unspillable_bytes = combined
                        .table
                        .unspillable_bytes
                        .saturating_sub(unsp_before)
                        .saturating_add(st.unspillable_heap_bytes());
                }
            } else {
                combined
                    .table
                    .insert_group_with_states(hashes[gi], taken_key, taken_states);
            }

            self_sp_rem = self_sp_rem.saturating_sub(gi_sp);
            self_unsp_rem = self_unsp_rem.saturating_sub(gi_unsp);
            if self.res.size().saturating_sub(self_sp_rem) > quantum || (gi & 63) == 63 {
                if self.res.size() > self_sp_rem {
                    self.res.shrink(self.res.size() - self_sp_rem);
                }
                if self.unspillable_res.size() > self_unsp_rem {
                    self.unspillable_res
                        .shrink(self.unspillable_res.size() - self_unsp_rem);
                }
            }
        }

        drop(distinct_scratch);
        drop(keys);
        drop(states);
        self.res.free();
        self.unspillable_res.free();

        if let Err(err) = combined.res.resize(combined.table.spillable_bytes) {
            if matches!(err, ColumnError::MemoryLimit { .. }) && combined.table.num_groups() > 0 {
                let flushed = flush_distinct_slots_grouped(
                    &mut combined.distinct_spills,
                    false,
                    &mut combined.table,
                    &self.group_types,
                    &mut combined.res,
                    &self.ctx,
                )?;
                if !flushed {
                    combined.drain_table_to_writers(0)?;
                } else if let Err(err2) = combined.res.resize(combined.table.spillable_bytes) {
                    if matches!(err2, ColumnError::MemoryLimit { .. })
                        && combined.table.num_groups() > 0
                    {
                        combined.drain_table_to_writers(0)?;
                    } else {
                        return Err(err2.into());
                    }
                }
            } else {
                return Err(err.into());
            }
        }
        if !combined.spilled
            && let Err(err) = combined
                .unspillable_res
                .resize(combined.table.unspillable_bytes)
        {
            if matches!(err, ColumnError::MemoryLimit { .. }) && combined.table.num_groups() > 0 {
                let flushed = flush_distinct_slots_grouped(
                    &mut combined.distinct_spills,
                    false,
                    &mut combined.table,
                    &self.group_types,
                    &mut combined.res,
                    &self.ctx,
                )?;
                if !flushed {
                    combined.drain_table_to_writers(0)?;
                } else if let Err(err2) = combined
                    .unspillable_res
                    .resize(combined.table.unspillable_bytes)
                {
                    if matches!(err2, ColumnError::MemoryLimit { .. })
                        && combined.table.num_groups() > 0
                    {
                        combined.drain_table_to_writers(0)?;
                    } else {
                        return Err(err2.into());
                    }
                }
            } else {
                return Err(err.into());
            }
        }
        Ok(())
    }

    fn finish_into_spill_files(mut self) -> Result<Vec<SpillFile>, QueryError> {
        if self.table.num_groups() > 0 {
            self.drain_table_to_writers(0)?;
        }
        let writers = std::mem::take(&mut self.partition_writers);
        self.res.free();
        self.unspillable_res.free();
        let mut files = Vec::new();
        for w in writers.into_iter().flatten() {
            if let Some(f) = w.finish() {
                files.push(f);
            }
        }
        Ok(files)
    }

    /// Leaves enough pool headroom after a batch or finished partition so sibling workers'
    /// unspillable `scan_res` / `eval_res` reservations cannot starve on `QueryCap`, including
    /// when `partitions.len() > workers.num_workers()` and completed sinks await combine.
    fn enforce_post_batch_headroom(&mut self, in_finish: bool) -> Result<(), QueryError> {
        let min_res = if in_finish { 1 } else { 4096 };
        if self.res.size() < min_res || self.max_batch_bytes == 0 {
            return Ok(());
        }
        let workers = self
            .ctx
            .workers
            .num_workers()
            .min(self.ctx.target_partitions.max(1))
            .max(1);
        if in_finish && workers == 1 && self.ctx.target_partitions <= 1 {
            return Ok(());
        }
        let cap = self.ctx.pool.cap();
        let mult = if workers == 1 {
            1
        } else {
            workers.saturating_add(1)
        };
        let headroom = self.max_batch_bytes.saturating_mul(mult).min(cap / 2);
        if self.ctx.pool.reserved().saturating_add(headroom) <= cap {
            return Ok(());
        }
        if let Some(states) = self.global_states.as_ref() {
            let actual_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
            if self.res.size() > actual_sp {
                self.res.shrink(self.res.size() - actual_sp);
            }
        } else if !self.spilled {
            let actual_sp = self.table.spillable_bytes;
            if self.res.size() > actual_sp {
                self.res.shrink(self.res.size() - actual_sp);
            }
        }
        if self.res.size() < min_res || self.ctx.pool.reserved().saturating_add(headroom) <= cap {
            return Ok(());
        }
        if let Some(states) = self.global_states.as_mut() {
            let _ = flush_global_distinct_sets_inner(
                states,
                &mut self.distinct_spills,
                &mut self.res,
                &self.ctx,
            )?;
            return Ok(());
        }
        if self.table.num_groups() > 0 {
            let _ = flush_distinct_slots_grouped(
                &mut self.distinct_spills,
                false,
                &mut self.table,
                &self.group_types,
                &mut self.res,
                &self.ctx,
            )?;
            if self.res.size() >= min_res
                && self.table.num_groups() > 0
                && self.ctx.pool.reserved().saturating_add(headroom) > cap
            {
                self.drain_table_to_writers(0)?;
            }
        }
        Ok(())
    }
}

impl PushSink for HashAgg {
    fn consume(
        &mut self,
        batch: Batch,
        batch_res: &mut Reservation,
    ) -> Result<ControlFlow, QueryError> {
        if self.ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        if batch.schema().as_ref() != self.input_schema.as_ref() {
            return Err(ColumnError::InvalidBatch {
                reason: "batch schema does not match HashAgg input schema",
            }
            .into());
        }
        if batch.is_empty() {
            return Ok(ControlFlow::Continue);
        }
        self.max_batch_bytes = self.max_batch_bytes.max(batch.memory_bytes());

        // Compact sparse batches upfront per Cross-cutting invariant #7.
        let batch = if batch.num_rows().saturating_mul(4) < batch.raw_len() {
            let mut compact_res = self.ctx.pool.register("hash_agg_compact", false);
            match batch.compact(Some(&mut compact_res)) {
                Ok(compacted) => {
                    drop(batch);
                    let c_bytes = compacted.memory_bytes();
                    batch_res.free();
                    transfer_or_grow(&mut compact_res, batch_res, c_bytes)?;
                    compact_res.free();
                    compacted
                }
                Err(ColumnError::MemoryLimit { .. }) if self.table.num_groups() > 0 => {
                    compact_res.free();
                    if !flush_distinct_slots_grouped(
                        &mut self.distinct_spills,
                        false,
                        &mut self.table,
                        &self.group_types,
                        &mut self.res,
                        &self.ctx,
                    )? {
                        self.drain_table_to_writers(0)?;
                    }
                    batch
                }
                Err(ColumnError::MemoryLimit { .. }) => {
                    compact_res.free();
                    if let Some(states) = self.global_states.as_mut() {
                        flush_global_distinct_sets_inner(
                            states,
                            &mut self.distinct_spills,
                            &mut self.res,
                            &self.ctx,
                        )?;
                    }
                    batch
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            batch
        };

        let mut eval_res = self.ctx.pool.register("hash_agg_eval", false);
        let evaled = match evaluate_batch_inputs(&batch, &self.spec, &self.ctx.eval, &mut eval_res)
        {
            Ok(ev) => ev,
            Err(QueryError::TooLarge) if self.global_states.is_some() => {
                eval_res.free();
                let flushed = if let Some(states) = self.global_states.as_mut() {
                    flush_global_distinct_sets_inner(
                        states,
                        &mut self.distinct_spills,
                        &mut self.res,
                        &self.ctx,
                    )?
                } else {
                    false
                };
                if !flushed {
                    return Err(QueryError::TooLarge);
                }
                evaluate_batch_inputs(&batch, &self.spec, &self.ctx.eval, &mut eval_res)?
            }
            Err(QueryError::TooLarge)
                if !self.spec.group_by.is_empty() && self.table.num_groups() > 0 =>
            {
                eval_res.free();
                let flushed = flush_distinct_slots_grouped(
                    &mut self.distinct_spills,
                    false,
                    &mut self.table,
                    &self.group_types,
                    &mut self.res,
                    &self.ctx,
                )?;
                if !flushed {
                    self.drain_table_to_writers(0)?;
                    evaluate_batch_inputs(&batch, &self.spec, &self.ctx.eval, &mut eval_res)?
                } else {
                    match evaluate_batch_inputs(&batch, &self.spec, &self.ctx.eval, &mut eval_res) {
                        Ok(ev) => ev,
                        Err(QueryError::TooLarge) if self.table.num_groups() > 0 => {
                            eval_res.free();
                            self.drain_table_to_writers(0)?;
                            evaluate_batch_inputs(
                                &batch,
                                &self.spec,
                                &self.ctx.eval,
                                &mut eval_res,
                            )?
                        }
                        Err(err) => {
                            eval_res.free();
                            return Err(err);
                        }
                    }
                }
            }
            Err(err) => {
                eval_res.free();
                return Err(err);
            }
        };

        let active_rows = fill_active_rows(&batch, &mut self.scratch_rows);
        let group_cols: Vec<&Column> = evaled
            .group_cols
            .iter()
            .map(|c| resolve_eval_col(&batch, c))
            .collect();
        let agg_inputs: Vec<Vec<&Column>> = evaled
            .agg_inputs
            .iter()
            .map(|cols| cols.iter().map(|c| resolve_eval_col(&batch, c)).collect())
            .collect();
        let filter_masks = &evaled.filter_masks;
        let fast_eligible = can_use_batch_fast_path(
            self.spilled,
            self.global_states.is_some(),
            &group_cols,
            &self.acc_kinds,
            filter_masks,
        );

        if let Some(states) = self.global_states.as_mut() {
            let workers = self
                .ctx
                .workers
                .num_workers()
                .min(self.ctx.target_partitions.max(1))
                .max(1);
            let mut used_fast = false;
            if fast_eligible {
                if self.ctx.eval.cancel.is_cancelled() {
                    eval_res.free();
                    return Err(QueryError::Cancelled);
                }
                let mut can_fold_fast = true;
                if self
                    .acc_kinds
                    .iter()
                    .any(|k| matches!(k, AccKind::ApproxPercentile { .. }))
                {
                    let cur_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
                    let max_sketch_headroom: usize = states
                        .iter()
                        .map(|st| match st {
                            AccState::ApproxPercentile(sk) => {
                                MAX_DDSKETCH_HEAP_BYTES.saturating_sub(sk.heap_bytes())
                            }
                            _ => 0,
                        })
                        .sum();
                    let target_sp = cur_sp.saturating_add(max_sketch_headroom);
                    let mut sp_ok = if target_sp > self.res.size() {
                        self.res.try_grow(target_sp - self.res.size())
                    } else {
                        Ok(())
                    };
                    let other_workers_headroom = if workers > 1 && self.res.size() >= 4096 {
                        self.max_batch_bytes
                            .saturating_mul(workers - 1)
                            .saturating_add(4096)
                            .min(self.ctx.pool.cap() / 2)
                    } else {
                        0
                    };
                    if sp_ok.is_ok()
                        && other_workers_headroom > 0
                        && self
                            .ctx
                            .pool
                            .reserved()
                            .saturating_add(other_workers_headroom)
                            > self.ctx.pool.cap()
                    {
                        let keep = target_sp.max(cur_sp);
                        if self.res.size() > keep {
                            self.res.shrink(self.res.size() - keep);
                        }
                        if self
                            .ctx
                            .pool
                            .reserved()
                            .saturating_add(other_workers_headroom)
                            > self.ctx.pool.cap()
                        {
                            sp_ok = Err(ColumnError::MemoryLimit {
                                kind: cetra_column::MemoryLimitKind::QueryCap,
                                requested: self
                                    .ctx
                                    .pool
                                    .reserved()
                                    .saturating_add(other_workers_headroom),
                                limit: self.ctx.pool.cap(),
                            });
                        }
                    }
                    match sp_ok {
                        Ok(()) => {}
                        Err(ColumnError::MemoryLimit { .. }) => {
                            let _ = self.res.resize(cur_sp);
                            can_fold_fast = false;
                        }
                        Err(other) => {
                            eval_res.free();
                            return Err(other.into());
                        }
                    }
                }
                if can_fold_fast {
                    if let Err(err) =
                        fold_batch_aggs_global(active_rows, &self.acc_kinds, &agg_inputs, states)
                    {
                        eval_res.free();
                        return Err(err);
                    }
                    used_fast = true;
                }
            }
            if !used_fast {
                for idx in 0..active_rows.len() {
                    let row = active_rows.get(idx);
                    if (idx & CANCEL_CHECK_MASK) == 0 && self.ctx.eval.cancel.is_cancelled() {
                        eval_res.free();
                        return Err(QueryError::Cancelled);
                    }
                    // Pre-reserve worst-case growth for this row across all aggregates.
                    let mut need_sp = 0usize;
                    let mut need_unsp = 0usize;
                    for (agg_idx, kind) in self.acc_kinds.iter().enumerate() {
                        if let Some(mask) = &filter_masks[agg_idx]
                            && !mask.get(row)
                        {
                            continue;
                        }
                        let (ds, du) =
                            states[agg_idx].estimate_fold_growth(kind, &agg_inputs[agg_idx], row);
                        need_sp = need_sp.saturating_add(ds);
                        need_unsp = need_unsp.saturating_add(du);
                    }
                    let cur_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
                    let cur_unsp: usize = states.iter().map(AccState::unspillable_heap_bytes).sum();
                    let target_sp = cur_sp.saturating_add(need_sp);
                    let grow_res = if target_sp > self.res.size() {
                        let delta = target_sp - self.res.size();
                        try_grow_chunked(&mut self.res, delta, &self.ctx.pool)
                    } else {
                        Ok(())
                    };
                    let check_headroom = need_sp > 0 || (idx & HEADROOM_CHECK_STRIDE_MASK) == 0;
                    let headroom_exceeded = if check_headroom && grow_res.is_ok() && workers > 1 {
                        let other_workers_headroom = if self.res.size() >= 4096 {
                            self.max_batch_bytes
                                .saturating_mul(workers - 1)
                                .saturating_add(4096)
                                .min(self.ctx.pool.cap() / 2)
                        } else {
                            0
                        };
                        other_workers_headroom > 0
                            && self
                                .ctx
                                .pool
                                .reserved()
                                .saturating_add(other_workers_headroom)
                                > self.ctx.pool.cap()
                    } else {
                        false
                    };
                    if grow_res.is_err() || headroom_exceeded {
                        let soft_only = grow_res.is_ok();
                        let err = grow_res.err();
                        let can_flush =
                            soft_only || matches!(err, Some(ColumnError::MemoryLimit { .. }));
                        if can_flush
                            && flush_global_distinct_sets_inner(
                                states,
                                &mut self.distinct_spills,
                                &mut self.res,
                                &self.ctx,
                            )?
                        {
                            let cur_sp2: usize =
                                states.iter().map(AccState::spillable_heap_bytes).sum();
                            let mut need_sp2 = 0usize;
                            for (agg_idx, kind) in self.acc_kinds.iter().enumerate() {
                                if let Some(mask) = &filter_masks[agg_idx]
                                    && !mask.get(row)
                                {
                                    continue;
                                }
                                let (ds, _) = states[agg_idx].estimate_fold_growth(
                                    kind,
                                    &agg_inputs[agg_idx],
                                    row,
                                );
                                need_sp2 = need_sp2.saturating_add(ds);
                            }
                            if cur_sp2.saturating_add(need_sp2) > self.res.size() {
                                let add2 = cur_sp2.saturating_add(need_sp2) - self.res.size();
                                if let Err(err2) = self.res.try_grow(add2) {
                                    eval_res.free();
                                    return Err(err2.into());
                                }
                            }
                        } else if let Some(err) = err {
                            eval_res.free();
                            return Err(err.into());
                        }
                    }
                    if cur_unsp.saturating_add(need_unsp) > self.unspillable_res.size() {
                        let add = cur_unsp.saturating_add(need_unsp) - self.unspillable_res.size();
                        if let Err(err) = self.unspillable_res.try_grow(add) {
                            if matches!(err, ColumnError::MemoryLimit { .. })
                                && flush_global_distinct_sets_inner(
                                    states,
                                    &mut self.distinct_spills,
                                    &mut self.res,
                                    &self.ctx,
                                )?
                            {
                                if let Err(err2) = self.unspillable_res.try_grow(add) {
                                    eval_res.free();
                                    return Err(err2.into());
                                }
                            } else {
                                eval_res.free();
                                return Err(err.into());
                            }
                        }
                    }

                    for (agg_idx, kind) in self.acc_kinds.iter().enumerate() {
                        if let Some(mask) = &filter_masks[agg_idx]
                            && !mask.get(row)
                        {
                            continue;
                        }
                        if let Err(err) = states[agg_idx].fold_row(kind, &agg_inputs[agg_idx], row)
                        {
                            eval_res.free();
                            return Err(err);
                        }
                    }
                }
            }
            let cur_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
            let cur_unsp: usize = states.iter().map(AccState::unspillable_heap_bytes).sum();
            let quantum = RESERVATION_QUANTUM.min(self.ctx.pool.spill_share() / 8);
            let target_res_sp = if self.res.size() > cur_sp.saturating_add(quantum) {
                cur_sp
            } else {
                self.res.size().max(cur_sp)
            };
            if target_res_sp != self.res.size()
                && let Err(err) = self.res.resize(target_res_sp)
            {
                if matches!(err, ColumnError::MemoryLimit { .. })
                    && flush_global_distinct_sets_inner(
                        states,
                        &mut self.distinct_spills,
                        &mut self.res,
                        &self.ctx,
                    )?
                {
                    let cur_sp2: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
                    if let Err(err2) = self.res.resize(cur_sp2) {
                        eval_res.free();
                        return Err(err2.into());
                    }
                } else {
                    eval_res.free();
                    return Err(err.into());
                }
            }
            if let Err(err) = self.unspillable_res.resize(cur_unsp) {
                if matches!(err, ColumnError::MemoryLimit { .. })
                    && flush_global_distinct_sets_inner(
                        states,
                        &mut self.distinct_spills,
                        &mut self.res,
                        &self.ctx,
                    )?
                {
                    if let Err(err2) = self.unspillable_res.resize(cur_unsp) {
                        eval_res.free();
                        return Err(err2.into());
                    }
                } else {
                    eval_res.free();
                    return Err(err.into());
                }
            }
            drop(group_cols);
            drop(agg_inputs);
            drop(evaled);
            drop(batch);
            eval_res.free();
            batch_res.free();
            self.enforce_post_batch_headroom(false)?;
            return Ok(ControlFlow::Continue);
        }

        // Grouped aggregation: fold rows into `self.table`, spilling on MemoryLimit when `buffered_rows > 0`.
        let layout = AggLayout {
            group_types: &self.group_types,
            acc_kinds: &self.acc_kinds,
            partial_schema: &self.partial_schema,
            output_schema: &self.output_schema,
        };
        let inputs = GroupedBatchInputs {
            group_cols: &group_cols,
            agg_inputs: &agg_inputs,
            filter_masks,
        };
        let workers = self
            .ctx
            .workers
            .num_workers()
            .min(self.ctx.target_partitions.max(1))
            .max(1);
        let active_len = active_rows.len();
        let mut fallback_start = 0usize;
        if fast_eligible {
            if self.ctx.eval.cancel.is_cancelled() {
                eval_res.free();
                return Err(QueryError::Cancelled);
            }
            let resolved_len = match resolve_single_group_batch(
                active_rows,
                group_cols[0],
                &mut self.table,
                &mut self.res,
                &mut self.scratch_group_ids,
                &mut self.scratch_dict_to_gi,
                self.max_batch_bytes,
                workers,
                &self.ctx,
            ) {
                Ok(n) => n,
                Err(err) => {
                    eval_res.free();
                    return Err(err);
                }
            };
            if resolved_len > 0 {
                let mut can_fold_fast = true;
                if self
                    .acc_kinds
                    .iter()
                    .any(|k| matches!(k, AccKind::ApproxPercentile { .. }))
                {
                    let mut max_sketch_headroom = 0usize;
                    for row_states in &self.table.states {
                        for st in row_states {
                            if let AccState::ApproxPercentile(sk) = st {
                                max_sketch_headroom = max_sketch_headroom.saturating_add(
                                    MAX_DDSKETCH_HEAP_BYTES.saturating_sub(sk.heap_bytes()),
                                );
                            }
                        }
                    }
                    let target_sp = self
                        .table
                        .spillable_bytes
                        .saturating_add(max_sketch_headroom);
                    match reserve_with_headroom(
                        &self.table,
                        &mut self.res,
                        target_sp,
                        false,
                        self.max_batch_bytes,
                        workers,
                        &self.ctx,
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            can_fold_fast = false;
                        }
                        Err(err) => {
                            eval_res.free();
                            return Err(err);
                        }
                    }
                }
                if can_fold_fast {
                    if let Err(err) = fold_batch_aggs_grouped(
                        active_rows,
                        resolved_len,
                        &self.scratch_group_ids,
                        &self.acc_kinds,
                        &agg_inputs,
                        &mut self.table.states,
                        &mut self.table.spillable_bytes,
                    ) {
                        eval_res.free();
                        return Err(err);
                    }
                    fallback_start = resolved_len;
                }
            }
        }
        for pos in fallback_start..active_len {
            let row = active_rows.get(pos);
            if (pos & CANCEL_CHECK_MASK) == 0 && self.ctx.eval.cancel.is_cancelled() {
                eval_res.free();
                return Err(QueryError::Cancelled);
            }
            let mut group_state = GroupTableState {
                table: &mut self.table,
                res: &mut self.res,
                unspillable_res: &mut self.unspillable_res,
            };
            let mut spill_sink = SpillPartitionSink {
                spilled: &mut self.spilled,
                writers: &mut self.partition_writers,
                distinct_spills: &mut self.distinct_spills,
            };
            let res = fold_grouped_row_with_spill(
                row,
                &inputs,
                &layout,
                &mut group_state,
                &mut spill_sink,
                FoldHeadroom {
                    max_batch_bytes: self.max_batch_bytes,
                    workers,
                    check_soft_headroom: (pos & HEADROOM_CHECK_STRIDE_MASK) == 0,
                },
                &self.ctx,
            );
            if let Err(err) = res {
                eval_res.free();
                return Err(err);
            }
        }

        drop(group_cols);
        drop(agg_inputs);
        drop(evaled);
        drop(batch);
        eval_res.free();
        batch_res.free();

        // Keep reservation synced cleanly, and if already spilled, drain `table` to release 100% of HashMap RAM.
        if self.spilled && self.table.num_groups() > 0 {
            self.drain_table_to_writers(0)?;
        } else {
            let quantum = RESERVATION_QUANTUM.min(self.ctx.pool.spill_share() / 8);
            let actual_sp = self.table.spillable_bytes;
            let target_res_sp = if self.res.size() > actual_sp.saturating_add(quantum) {
                actual_sp
            } else {
                self.res.size().max(actual_sp)
            };
            if target_res_sp != self.res.size()
                && let Err(err) = self.res.resize(target_res_sp)
            {
                if matches!(err, ColumnError::MemoryLimit { .. }) && self.table.num_groups() > 0 {
                    let flushed = flush_distinct_slots_grouped(
                        &mut self.distinct_spills,
                        false,
                        &mut self.table,
                        &self.group_types,
                        &mut self.res,
                        &self.ctx,
                    )?;
                    if !flushed {
                        self.drain_table_to_writers(0)?;
                    } else if let Err(err2) = self.res.resize(self.table.spillable_bytes) {
                        if matches!(err2, ColumnError::MemoryLimit { .. })
                            && self.table.num_groups() > 0
                        {
                            self.drain_table_to_writers(0)?;
                        } else {
                            return Err(err2.into());
                        }
                    }
                } else {
                    return Err(err.into());
                }
            }
            if !self.spilled
                && let Err(err) = self.unspillable_res.resize(self.table.unspillable_bytes)
            {
                if matches!(err, ColumnError::MemoryLimit { .. }) && self.table.num_groups() > 0 {
                    let flushed = flush_distinct_slots_grouped(
                        &mut self.distinct_spills,
                        false,
                        &mut self.table,
                        &self.group_types,
                        &mut self.res,
                        &self.ctx,
                    )?;
                    if !flushed {
                        self.drain_table_to_writers(0)?;
                    } else if let Err(err2) =
                        self.unspillable_res.resize(self.table.unspillable_bytes)
                    {
                        if matches!(err2, ColumnError::MemoryLimit { .. })
                            && self.table.num_groups() > 0
                        {
                            self.drain_table_to_writers(0)?;
                        } else {
                            return Err(err2.into());
                        }
                    }
                } else {
                    return Err(err.into());
                }
            }
            self.enforce_post_batch_headroom(false)?;
        }

        Ok(ControlFlow::Continue)
    }

    fn finish(&mut self) -> Result<(), QueryError> {
        self.scratch_rows = Vec::new();
        self.scratch_group_ids = Vec::new();
        self.scratch_dict_to_gi = Vec::new();
        if self.any_distinct_spilled() {
            for i in 0..self.distinct_spills.len() {
                if self.distinct_spills[i]
                    .as_ref()
                    .is_some_and(DistinctSlotSpill::has_spilled)
                {
                    self.flush_distinct_slot_idx(i)?;
                    self.finish_distinct_slot_idx(i);
                }
            }
        }
        if self.spilled && self.table.num_groups() > 0 {
            self.drain_table_to_writers(0)?;
        }
        if let Some(states) = self.global_states.as_ref() {
            let actual_sp: usize = states.iter().map(AccState::spillable_heap_bytes).sum();
            if self.res.size() > actual_sp {
                self.res.shrink(self.res.size() - actual_sp);
            }
        } else if !self.spilled {
            let actual_sp = self.table.spillable_bytes;
            if self.res.size() > actual_sp {
                self.res.shrink(self.res.size() - actual_sp);
            }
        }
        self.enforce_post_batch_headroom(true)?;
        Ok(())
    }
}

/// Runs `source` across parallel partitions into per-worker [`HashAgg`] sinks and combines
/// their partial states cleanly.
pub fn execute_hash_agg(
    source: &dyn ScanSource,
    scan_spec: &ScanSpec,
    agg_spec: HashAggSpec,
    ctx: &ExecContext,
) -> Result<Vec<Batch>, QueryError> {
    let partitions = source.open_partitions(scan_spec, ctx)?;
    let input_schema = source.projected_schema(scan_spec)?;

    if partitions.is_empty() {
        let agg = HashAgg::new(agg_spec, input_schema, ctx.clone())?;
        return agg.into_batches();
    }

    let sinks = run_pipeline(ctx, partitions, |_| Ok(Vec::new()), {
        let spec_c = agg_spec.clone();
        let schema_c = Arc::clone(&input_schema);
        let ctx_c = ctx.clone();
        move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
    })?;

    HashAgg::merge_sinks(sinks, &agg_spec, &input_schema, ctx)
}

/// Runs arbitrary input `partitions` in parallel into per-worker [`HashAgg`] sinks and returns a
/// streaming [`PartitionStream`] of finalized groups.
pub fn execute_hash_agg_streams(
    partitions: Vec<Box<dyn PartitionStream>>,
    input_schema: Arc<Schema>,
    spec: HashAggSpec,
    ctx: &ExecContext,
) -> Result<Box<dyn PartitionStream>, QueryError> {
    if partitions.is_empty() {
        let agg = HashAgg::new(spec, input_schema, ctx.clone())?;
        return agg.into_stream();
    }

    let sinks = run_pipeline(ctx, partitions, |_| Ok(Vec::new()), {
        let spec_c = spec.clone();
        let schema_c = Arc::clone(&input_schema);
        let ctx_c = ctx.clone();
        move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
    })?;

    HashAgg::combine_sinks_to_stream(sinks, &spec, &input_schema, ctx)
}

// ---------------------------------------------------------------------------
// Input evaluation & active row folding helpers
// ---------------------------------------------------------------------------

enum EvalCol {
    Borrowed(usize),
    Owned(Arc<Column>),
}

struct EvaluatedBatchInputs {
    group_cols: Vec<EvalCol>,
    agg_inputs: Vec<Vec<EvalCol>>,
    filter_masks: Vec<Option<Bitmap>>,
}

fn resolve_eval_col<'a>(batch: &'a Batch, col: &'a EvalCol) -> &'a Column {
    match col {
        EvalCol::Borrowed(idx) => &batch.columns()[*idx],
        EvalCol::Owned(c) => c,
    }
}

fn eval_one_input(
    expr: &Expr,
    batch: &Batch,
    active_mask: Option<&Bitmap>,
    eval_ctx: &EvalContext,
    eval_res: &mut Reservation,
) -> Result<EvalCol, QueryError> {
    if let Expr::Column { index, .. } = expr
        && *index < batch.columns().len()
    {
        return Ok(EvalCol::Borrowed(*index));
    }
    let col = match active_mask {
        Some(m) => eval::eval_expr_masked(expr, batch, Some(m), eval_ctx, Some(eval_res))?,
        None => eval_expr(expr, batch, eval_ctx, Some(eval_res))?,
    };
    Ok(EvalCol::Owned(col))
}

fn evaluate_batch_inputs(
    batch: &Batch,
    spec: &HashAggSpec,
    eval_ctx: &EvalContext,
    eval_res: &mut Reservation,
) -> Result<EvaluatedBatchInputs, QueryError> {
    let mut group_cols = Vec::with_capacity(spec.group_by.len());
    for (_, expr) in &spec.group_by {
        group_cols.push(eval_one_input(expr, batch, None, eval_ctx, eval_res)?);
    }

    let mut filter_masks = Vec::with_capacity(spec.aggs.len());
    let mut agg_inputs = Vec::with_capacity(spec.aggs.len());

    for agg in &spec.aggs {
        let mask = match &agg.filter {
            Some(f) => Some(eval_filter(f, batch, eval_ctx, Some(eval_res))?),
            None => None,
        };
        let active_mask = mask.as_ref().filter(|m| !m.all_ones());

        let mut cols = Vec::new();
        match &agg.func {
            AggFunc::CountStar => {}
            AggFunc::Count(e)
            | AggFunc::CountDistinct(e)
            | AggFunc::Sum(e)
            | AggFunc::SumCostDecimal(e)
            | AggFunc::Avg(e)
            | AggFunc::Min(e)
            | AggFunc::Max(e)
            | AggFunc::BoolOr(e)
            | AggFunc::BoolAnd(e)
            | AggFunc::ApproxPercentileCont { expr: e, .. }
            | AggFunc::PercentileCont { expr: e, .. }
            | AggFunc::ArrayAgg { expr: e, .. }
            | AggFunc::TagUnion(e) => {
                cols.push(eval_one_input(e, batch, active_mask, eval_ctx, eval_res)?);
            }
            AggFunc::FirstNonNullByOrder { value, order_by }
            | AggFunc::FirstByOrder { value, order_by } => {
                cols.push(eval_one_input(
                    value,
                    batch,
                    active_mask,
                    eval_ctx,
                    eval_res,
                )?);
                for k in order_by {
                    cols.push(eval_one_input(
                        &k.expr,
                        batch,
                        active_mask,
                        eval_ctx,
                        eval_res,
                    )?);
                }
            }
        }
        filter_masks.push(mask);
        agg_inputs.push(cols);
    }

    Ok(EvaluatedBatchInputs {
        group_cols,
        agg_inputs,
        filter_masks,
    })
}

#[derive(Clone, Copy)]
enum ActiveRows<'a> {
    All(usize),
    Slice(&'a [usize]),
}

impl<'a> ActiveRows<'a> {
    #[inline]
    fn len(&self) -> usize {
        match *self {
            Self::All(n) => n,
            Self::Slice(s) => s.len(),
        }
    }

    #[inline]
    fn get(&self, pos: usize) -> usize {
        match *self {
            Self::All(_) => pos,
            Self::Slice(s) => s[pos],
        }
    }
}

fn fill_active_rows<'a>(batch: &Batch, scratch_rows: &'a mut Vec<usize>) -> ActiveRows<'a> {
    let raw_len = batch.raw_len();
    match batch.selection() {
        Selection::All => ActiveRows::All(raw_len),
        Selection::Mask(bm) => {
            scratch_rows.clear();
            scratch_rows.extend(bm.iter_ones());
            ActiveRows::Slice(scratch_rows)
        }
        Selection::Indices(idx) => {
            scratch_rows.clear();
            scratch_rows.extend(idx.iter().map(|&i| i as usize));
            ActiveRows::Slice(scratch_rows)
        }
    }
}

struct RleCursor<'a> {
    ends: &'a [u32],
    run_idx: usize,
    prev_row: usize,
}

impl<'a> RleCursor<'a> {
    #[inline]
    fn new(ends: &'a [u32]) -> Self {
        Self {
            ends,
            run_idx: 0,
            prev_row: 0,
        }
    }

    #[inline]
    fn advance_to(&mut self, row: usize) -> Result<usize, QueryError> {
        if row < self.prev_row {
            self.run_idx = self.ends.partition_point(|&e| (e as usize) <= row);
        }
        while self.run_idx < self.ends.len() && row >= self.ends[self.run_idx] as usize {
            self.run_idx += 1;
        }
        self.prev_row = row;
        if self.run_idx >= self.ends.len() {
            return Err(QueryError::internal("rle row index out of bounds"));
        }
        Ok(self.run_idx)
    }
}

fn can_use_batch_fast_path(
    spilled: bool,
    is_global: bool,
    group_cols: &[&Column],
    acc_kinds: &[AccKind],
    filter_masks: &[Option<Bitmap>],
) -> bool {
    if spilled || filter_masks.iter().any(Option::is_some) {
        return false;
    }
    let accs_ok = acc_kinds.iter().all(|k| {
        matches!(
            k,
            AccKind::CountStar
                | AccKind::Count
                | AccKind::SumI64
                | AccKind::SumF64
                | AccKind::SumCostDecimal(DataType::F64 | DataType::I64)
                | AccKind::AvgFloat(DataType::F64 | DataType::I64)
                | AccKind::ApproxPercentile {
                    input_type: DataType::F64 | DataType::I64,
                    ..
                }
        )
    });
    if !accs_ok {
        return false;
    }
    if is_global {
        return true;
    }
    if group_cols.len() != 1 {
        return false;
    }
    match group_cols[0] {
        Column::Dict(d) => {
            matches!(d.values().data(), FlatData::Utf8(_)) && d.values().len() <= MAX_DICT_CACHE_LEN
        }
        Column::Flat(f) => {
            matches!(f.data(), FlatData::TimestampNs { .. } | FlatData::I64(_))
        }
        Column::Rle(r) => {
            matches!(
                r.values().data(),
                FlatData::TimestampNs { .. } | FlatData::I64(_) | FlatData::Utf8(_)
            )
        }
        Column::Const { value, .. } => matches!(
            value.data_type(),
            DataType::TimestampNs { .. } | DataType::I64 | DataType::Utf8 | DataType::Null
        ),
    }
}

fn reserve_with_headroom(
    table: &GroupTable,
    res: &mut Reservation,
    target_sp: usize,
    chunked: bool,
    max_batch_bytes: usize,
    workers: usize,
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let mut sp_ok = if target_sp > res.size() {
        let delta = target_sp - res.size();
        if chunked {
            try_grow_chunked(res, delta, &ctx.pool)
        } else {
            res.try_grow(delta)
        }
    } else {
        Ok(())
    };
    let spill_headroom = if workers > 1 && table.num_groups() >= 16 {
        (ctx.pool.spill_share() / 8).min(4096)
    } else {
        0
    };
    if sp_ok.is_ok() && spill_headroom > 0 {
        if let Err(err) = res.try_grow(spill_headroom) {
            let keep = target_sp.max(table.spillable_bytes);
            if res.size() > keep {
                res.shrink(res.size() - keep);
                sp_ok = match res.try_grow(spill_headroom) {
                    Ok(()) => {
                        res.shrink(spill_headroom);
                        Ok(())
                    }
                    Err(e) => Err(e),
                };
            } else {
                sp_ok = Err(err);
            }
        } else {
            res.shrink(spill_headroom);
        }
    }
    let other_workers_headroom = if workers > 1 && res.size() >= 4096 && table.num_groups() > 0 {
        max_batch_bytes
            .saturating_mul(workers - 1)
            .saturating_add(4096)
            .min(ctx.pool.cap() / 2)
    } else {
        0
    };
    if sp_ok.is_ok()
        && other_workers_headroom > 0
        && ctx.pool.reserved().saturating_add(other_workers_headroom) > ctx.pool.cap()
    {
        let keep = target_sp.max(table.spillable_bytes);
        if res.size() > keep {
            res.shrink(res.size() - keep);
        }
        if ctx.pool.reserved().saturating_add(other_workers_headroom) > ctx.pool.cap() {
            sp_ok = Err(ColumnError::MemoryLimit {
                kind: cetra_column::MemoryLimitKind::QueryCap,
                requested: ctx.pool.reserved().saturating_add(other_workers_headroom),
                limit: ctx.pool.cap(),
            });
        }
    }
    match sp_ok {
        Ok(()) => Ok(true),
        Err(ColumnError::MemoryLimit { .. }) => {
            let _ = res.resize(table.spillable_bytes);
            Ok(false)
        }
        Err(other) => Err(other.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_null_group(
    table: &mut GroupTable,
    res: &mut Reservation,
    null_gi: &mut Option<u32>,
    max_batch_bytes: usize,
    workers: usize,
    ctx: &ExecContext,
) -> Result<Option<u32>, QueryError> {
    if let Some(gi) = *null_gi {
        return Ok(Some(gi));
    }
    let h = hash_single_null();
    let gi = match table.lookup_by_atoms(h, &[KeyAtom::Null]) {
        Some(gi) => gi,
        None => {
            let target_sp = table
                .spillable_bytes
                .saturating_add(table.new_group_overhead(size_of::<KeyAtom>()));
            if !reserve_with_headroom(table, res, target_sp, true, max_batch_bytes, workers, ctx)? {
                return Ok(None);
            }
            table.insert_group(h, vec![KeyAtom::Null])
        }
    };
    let gi_u32 = gi as u32;
    *null_gi = Some(gi_u32);
    Ok(Some(gi_u32))
}

#[allow(clippy::too_many_arguments)]
fn resolve_single_group_batch(
    active_rows: ActiveRows<'_>,
    group_col: &Column,
    table: &mut GroupTable,
    res: &mut Reservation,
    group_ids: &mut Vec<u32>,
    dict_to_gi: &mut Vec<u32>,
    max_batch_bytes: usize,
    workers: usize,
    ctx: &ExecContext,
) -> Result<usize, QueryError> {
    group_ids.clear();
    let active_len = active_rows.len();
    if active_len == 0 {
        return Ok(0);
    }
    group_ids.reserve(active_len);

    match group_col {
        Column::Dict(d) => {
            let values_col = d.values();
            let FlatData::Utf8(u) = values_col.data() else {
                return Ok(0);
            };
            dict_to_gi.clear();
            dict_to_gi.resize(values_col.len(), EMPTY_SLOT);
            let mut null_gi: Option<u32> = None;
            let codes = d.codes();
            let code_nulls = d.nulls();
            let val_nulls = values_col.nulls();
            for pos in 0..active_len {
                let row = active_rows.get(pos);
                if code_nulls.is_some_and(|bm| !bm.get(row)) {
                    let Some(gi) = resolve_null_group(
                        table,
                        res,
                        &mut null_gi,
                        max_batch_bytes,
                        workers,
                        ctx,
                    )?
                    else {
                        return Ok(pos);
                    };
                    group_ids.push(gi);
                    continue;
                }
                let Some(&code_u32) = codes.get(row) else {
                    return Err(QueryError::internal("dict row index out of bounds"));
                };
                let code = code_u32 as usize;
                let Some(&cached) = dict_to_gi.get(code) else {
                    return Err(QueryError::internal("dict code out of bounds"));
                };
                if cached != EMPTY_SLOT {
                    group_ids.push(cached);
                    continue;
                }
                if val_nulls.is_some_and(|bm| !bm.get(code)) {
                    let Some(gi) = resolve_null_group(
                        table,
                        res,
                        &mut null_gi,
                        max_batch_bytes,
                        workers,
                        ctx,
                    )?
                    else {
                        return Ok(pos);
                    };
                    dict_to_gi[code] = gi;
                    group_ids.push(gi);
                    continue;
                }
                let s = u
                    .get(code)
                    .ok_or_else(|| QueryError::internal("dict utf8 code out of bounds"))?;
                let h = hash_single_utf8(s);
                let gi = match table.lookup_single_utf8(h, s) {
                    Some(gi) => gi,
                    None => {
                        let extra_key_heap = size_of::<KeyAtom>() + s.len();
                        let target_sp = table
                            .spillable_bytes
                            .saturating_add(table.new_group_overhead(extra_key_heap));
                        if !reserve_with_headroom(
                            table,
                            res,
                            target_sp,
                            true,
                            max_batch_bytes,
                            workers,
                            ctx,
                        )? {
                            return Ok(pos);
                        }
                        table.insert_group(h, vec![KeyAtom::Utf8(s.to_owned())])
                    }
                };
                let gi_u32 = gi as u32;
                dict_to_gi[code] = gi_u32;
                group_ids.push(gi_u32);
            }
            Ok(active_len)
        }
        Column::Flat(f) => {
            let (values, is_ts) = match f.data() {
                FlatData::TimestampNs { values, .. } => (values.as_slice(), true),
                FlatData::I64(values) => (values.as_slice(), false),
                _ => return Ok(0),
            };
            let nulls = f.nulls();
            let mut null_gi: Option<u32> = None;
            let mut last_val: Option<(i64, u32)> = None;
            for pos in 0..active_len {
                let row = active_rows.get(pos);
                if nulls.is_some_and(|bm| !bm.get(row)) {
                    let Some(gi) = resolve_null_group(
                        table,
                        res,
                        &mut null_gi,
                        max_batch_bytes,
                        workers,
                        ctx,
                    )?
                    else {
                        return Ok(pos);
                    };
                    group_ids.push(gi);
                    continue;
                }
                let Some(&v) = values.get(row) else {
                    return Err(QueryError::internal("flat row index out of bounds"));
                };
                if let Some((lv, lgi)) = last_val
                    && lv == v
                {
                    group_ids.push(lgi);
                    continue;
                }
                let h = hash_single_i64(v);
                let atom = if is_ts {
                    KeyAtom::TimestampNs(v)
                } else {
                    KeyAtom::I64(v)
                };
                let gi = match table.lookup_by_atoms(h, std::slice::from_ref(&atom)) {
                    Some(gi) => gi,
                    None => {
                        let target_sp = table
                            .spillable_bytes
                            .saturating_add(table.new_group_overhead(size_of::<KeyAtom>()));
                        if !reserve_with_headroom(
                            table,
                            res,
                            target_sp,
                            true,
                            max_batch_bytes,
                            workers,
                            ctx,
                        )? {
                            return Ok(pos);
                        }
                        table.insert_group(h, vec![atom])
                    }
                };
                let gi_u32 = gi as u32;
                last_val = Some((v, gi_u32));
                group_ids.push(gi_u32);
            }
            Ok(active_len)
        }
        Column::Rle(r) => {
            let val_col = r.values();
            let val_nulls = val_col.nulls();
            let mut cursor = RleCursor::new(r.run_ends());
            let mut run_gi: Option<(usize, u32)> = None;
            let mut null_gi: Option<u32> = None;
            for pos in 0..active_len {
                let row = active_rows.get(pos);
                let run_idx = cursor.advance_to(row)?;
                if let Some((cached_run, gi)) = run_gi
                    && cached_run == run_idx
                {
                    group_ids.push(gi);
                    continue;
                }
                if val_nulls.is_some_and(|bm| !bm.get(run_idx)) {
                    let Some(gi) = resolve_null_group(
                        table,
                        res,
                        &mut null_gi,
                        max_batch_bytes,
                        workers,
                        ctx,
                    )?
                    else {
                        return Ok(pos);
                    };
                    run_gi = Some((run_idx, gi));
                    group_ids.push(gi);
                    continue;
                }
                let gi = match val_col.data() {
                    FlatData::TimestampNs { values, .. } | FlatData::I64(values) => {
                        let is_ts = matches!(val_col.data(), FlatData::TimestampNs { .. });
                        let Some(&v) = values.get(run_idx) else {
                            return Err(QueryError::internal("rle run index out of bounds"));
                        };
                        let h = hash_single_i64(v);
                        let atom = if is_ts {
                            KeyAtom::TimestampNs(v)
                        } else {
                            KeyAtom::I64(v)
                        };
                        match table.lookup_by_atoms(h, std::slice::from_ref(&atom)) {
                            Some(gi) => gi,
                            None => {
                                let target_sp = table
                                    .spillable_bytes
                                    .saturating_add(table.new_group_overhead(size_of::<KeyAtom>()));
                                if !reserve_with_headroom(
                                    table,
                                    res,
                                    target_sp,
                                    true,
                                    max_batch_bytes,
                                    workers,
                                    ctx,
                                )? {
                                    return Ok(pos);
                                }
                                table.insert_group(h, vec![atom])
                            }
                        }
                    }
                    FlatData::Utf8(u) => {
                        let s = u
                            .get(run_idx)
                            .ok_or_else(|| QueryError::internal("rle utf8 run out of bounds"))?;
                        let h = hash_single_utf8(s);
                        match table.lookup_single_utf8(h, s) {
                            Some(gi) => gi,
                            None => {
                                let extra_key_heap = size_of::<KeyAtom>() + s.len();
                                let target_sp = table
                                    .spillable_bytes
                                    .saturating_add(table.new_group_overhead(extra_key_heap));
                                if !reserve_with_headroom(
                                    table,
                                    res,
                                    target_sp,
                                    true,
                                    max_batch_bytes,
                                    workers,
                                    ctx,
                                )? {
                                    return Ok(pos);
                                }
                                table.insert_group(h, vec![KeyAtom::Utf8(s.to_owned())])
                            }
                        }
                    }
                    _ => return Ok(0),
                };
                let gi_u32 = gi as u32;
                run_gi = Some((run_idx, gi_u32));
                group_ids.push(gi_u32);
            }
            Ok(active_len)
        }
        Column::Const { value, .. } => {
            let gi = match value {
                ScalarValue::Null(_) => {
                    let mut null_gi = None;
                    let Some(gi) = resolve_null_group(
                        table,
                        res,
                        &mut null_gi,
                        max_batch_bytes,
                        workers,
                        ctx,
                    )?
                    else {
                        return Ok(0);
                    };
                    gi
                }
                ScalarValue::I64(v) => {
                    let h = hash_single_i64(*v);
                    let atom = KeyAtom::I64(*v);
                    match table.lookup_by_atoms(h, std::slice::from_ref(&atom)) {
                        Some(gi) => gi as u32,
                        None => {
                            let target_sp = table
                                .spillable_bytes
                                .saturating_add(table.new_group_overhead(size_of::<KeyAtom>()));
                            if !reserve_with_headroom(
                                table,
                                res,
                                target_sp,
                                true,
                                max_batch_bytes,
                                workers,
                                ctx,
                            )? {
                                return Ok(0);
                            }
                            table.insert_group(h, vec![atom]) as u32
                        }
                    }
                }
                ScalarValue::TimestampNs { value: v, .. } => {
                    let h = hash_single_i64(*v);
                    let atom = KeyAtom::TimestampNs(*v);
                    match table.lookup_by_atoms(h, std::slice::from_ref(&atom)) {
                        Some(gi) => gi as u32,
                        None => {
                            let target_sp = table
                                .spillable_bytes
                                .saturating_add(table.new_group_overhead(size_of::<KeyAtom>()));
                            if !reserve_with_headroom(
                                table,
                                res,
                                target_sp,
                                true,
                                max_batch_bytes,
                                workers,
                                ctx,
                            )? {
                                return Ok(0);
                            }
                            table.insert_group(h, vec![atom]) as u32
                        }
                    }
                }
                ScalarValue::Utf8(s) => {
                    let h = hash_single_utf8(s);
                    match table.lookup_single_utf8(h, s) {
                        Some(gi) => gi as u32,
                        None => {
                            let extra_key_heap = size_of::<KeyAtom>() + s.len();
                            let target_sp = table
                                .spillable_bytes
                                .saturating_add(table.new_group_overhead(extra_key_heap));
                            if !reserve_with_headroom(
                                table,
                                res,
                                target_sp,
                                true,
                                max_batch_bytes,
                                workers,
                                ctx,
                            )? {
                                return Ok(0);
                            }
                            table.insert_group(h, vec![KeyAtom::Utf8(s.clone())]) as u32
                        }
                    }
                }
                _ => return Ok(0),
            };
            group_ids.resize(active_len, gi);
            Ok(active_len)
        }
    }
}

#[inline]
fn extract_i64_slice(data: &FlatData) -> Option<&[i64]> {
    match data {
        FlatData::I64(v) => Some(v),
        _ => None,
    }
}

#[inline]
fn extract_i64_scalar(sv: &ScalarValue) -> Option<i64> {
    match sv {
        ScalarValue::I64(v) => Some(*v),
        _ => None,
    }
}

#[inline]
fn extract_f64_slice(data: &FlatData) -> Option<&[f64]> {
    match data {
        FlatData::F64(v) => Some(v),
        _ => None,
    }
}

#[inline]
fn extract_f64_scalar(sv: &ScalarValue) -> Option<f64> {
    match sv {
        ScalarValue::F64(v) => Some(*v),
        _ => None,
    }
}

fn visit_active_non_null(
    col: &Column,
    active_rows: ActiveRows<'_>,
    limit: usize,
    mut on_non_null_pos: impl FnMut(usize) -> Result<(), QueryError>,
) -> Result<bool, QueryError> {
    if limit == 0 {
        return Ok(false);
    }
    match col {
        Column::Flat(f) => {
            if matches!(f.data(), FlatData::Null(_)) {
                return Ok(false);
            }
            match (f.nulls(), active_rows) {
                (None, _) => return Ok(true),
                (Some(bm), ActiveRows::All(_)) => {
                    for pos in 0..limit {
                        if bm.get(pos) {
                            on_non_null_pos(pos)?;
                        }
                    }
                }
                (Some(bm), ActiveRows::Slice(rows)) => {
                    for (pos, &row) in rows[..limit].iter().enumerate() {
                        if bm.get(row) {
                            on_non_null_pos(pos)?;
                        }
                    }
                }
            }
        }
        Column::Const { value, .. } => {
            if !matches!(value, ScalarValue::Null(_)) {
                return Ok(true);
            }
        }
        Column::Dict(d) => {
            if matches!(d.values().data(), FlatData::Null(_)) {
                return Ok(false);
            }
            let code_nulls = d.nulls();
            let val_nulls = d.values().nulls();
            if code_nulls.is_none() && val_nulls.is_none() {
                return Ok(true);
            }
            let codes = d.codes();
            for pos in 0..limit {
                let row = active_rows.get(pos);
                if code_nulls.is_some_and(|bm| !bm.get(row)) {
                    continue;
                }
                if let Some(vbm) = val_nulls {
                    let Some(&code_u32) = codes.get(row) else {
                        return Err(QueryError::internal("dict row index out of bounds"));
                    };
                    if !vbm.get(code_u32 as usize) {
                        continue;
                    }
                }
                on_non_null_pos(pos)?;
            }
        }
        Column::Rle(r) => {
            if matches!(r.values().data(), FlatData::Null(_)) {
                return Ok(false);
            }
            let Some(vbm) = r.values().nulls() else {
                return Ok(true);
            };
            let mut cursor = RleCursor::new(r.run_ends());
            for pos in 0..limit {
                let row = active_rows.get(pos);
                let run_idx = cursor.advance_to(row)?;
                if vbm.get(run_idx) {
                    on_non_null_pos(pos)?;
                }
            }
        }
    }
    Ok(false)
}

fn visit_active_num<T: Copy>(
    col: &Column,
    active_rows: ActiveRows<'_>,
    limit: usize,
    extract_slice: fn(&FlatData) -> Option<&[T]>,
    extract_scalar: fn(&ScalarValue) -> Option<T>,
    mut on_val: impl FnMut(usize, T, Option<usize>) -> Result<(), QueryError>,
) -> Result<bool, QueryError> {
    if limit == 0 {
        return Ok(true);
    }
    match col {
        Column::Flat(f) => {
            if matches!(f.data(), FlatData::Null(_)) {
                return Ok(true);
            }
            let Some(vals) = extract_slice(f.data()) else {
                return Ok(false);
            };
            match (f.nulls(), active_rows) {
                (None, ActiveRows::All(_)) => {
                    let Some(slice) = vals.get(..limit) else {
                        return Err(QueryError::internal("flat column length mismatch"));
                    };
                    for (pos, &v) in slice.iter().enumerate() {
                        on_val(pos, v, None)?;
                    }
                }
                (None, ActiveRows::Slice(rows)) => {
                    for (pos, &row) in rows[..limit].iter().enumerate() {
                        let Some(&v) = vals.get(row) else {
                            return Err(QueryError::internal("flat row index out of bounds"));
                        };
                        on_val(pos, v, None)?;
                    }
                }
                (Some(bm), ActiveRows::All(_)) => {
                    let Some(slice) = vals.get(..limit) else {
                        return Err(QueryError::internal("flat column length mismatch"));
                    };
                    for (pos, &v) in slice.iter().enumerate() {
                        if bm.get(pos) {
                            on_val(pos, v, None)?;
                        }
                    }
                }
                (Some(bm), ActiveRows::Slice(rows)) => {
                    for (pos, &row) in rows[..limit].iter().enumerate() {
                        if bm.get(row) {
                            let Some(&v) = vals.get(row) else {
                                return Err(QueryError::internal("flat row index out of bounds"));
                            };
                            on_val(pos, v, None)?;
                        }
                    }
                }
            }
            Ok(true)
        }
        Column::Const { value, .. } => {
            if matches!(value, ScalarValue::Null(_)) {
                return Ok(true);
            }
            let Some(v) = extract_scalar(value) else {
                return Ok(false);
            };
            for pos in 0..limit {
                on_val(pos, v, Some(0))?;
            }
            Ok(true)
        }
        Column::Dict(d) => {
            if matches!(d.values().data(), FlatData::Null(_)) {
                return Ok(true);
            }
            let Some(vals) = extract_slice(d.values().data()) else {
                return Ok(false);
            };
            let codes = d.codes();
            let code_nulls = d.nulls();
            let val_nulls = d.values().nulls();
            for pos in 0..limit {
                let row = active_rows.get(pos);
                if code_nulls.is_some_and(|bm| !bm.get(row)) {
                    continue;
                }
                let Some(&code_u32) = codes.get(row) else {
                    return Err(QueryError::internal("dict row index out of bounds"));
                };
                let code = code_u32 as usize;
                if val_nulls.is_some_and(|bm| !bm.get(code)) {
                    continue;
                }
                let Some(&v) = vals.get(code) else {
                    return Err(QueryError::internal("dict code out of bounds"));
                };
                on_val(pos, v, None)?;
            }
            Ok(true)
        }
        Column::Rle(r) => {
            if matches!(r.values().data(), FlatData::Null(_)) {
                return Ok(true);
            }
            let Some(vals) = extract_slice(r.values().data()) else {
                return Ok(false);
            };
            let val_nulls = r.values().nulls();
            let mut cursor = RleCursor::new(r.run_ends());
            for pos in 0..limit {
                let row = active_rows.get(pos);
                let run_idx = cursor.advance_to(row)?;
                if val_nulls.is_some_and(|bm| !bm.get(run_idx)) {
                    continue;
                }
                let Some(&v) = vals.get(run_idx) else {
                    return Err(QueryError::internal("rle run index out of bounds"));
                };
                on_val(pos, v, Some(run_idx))?;
            }
            Ok(true)
        }
    }
}

#[inline]
fn increment_grouped_count(
    states: &mut [Vec<AccState>],
    gi: usize,
    agg_idx: usize,
) -> Result<(), QueryError> {
    let AccState::Count(cnt) = &mut states[gi][agg_idx] else {
        return Err(QueryError::internal("accumulator kind mismatch"));
    };
    *cnt = cnt
        .checked_add(1)
        .ok_or_else(|| QueryError::failed("count overflow"))?;
    Ok(())
}

#[inline]
fn add_cost_decimal_acc(acc: &mut Option<i128>, scaled: i128) -> Result<(), QueryError> {
    let next = match *acc {
        Some(cur) => cur
            .checked_add(scaled)
            .ok_or_else(|| QueryError::failed("cost decimal sum overflow"))?,
        None => scaled,
    };
    *acc = Some(check_decimal_bounds(next, COST_DECIMAL_PRECISION)?);
    Ok(())
}

fn fold_batch_aggs_grouped(
    active_rows: ActiveRows<'_>,
    resolved_len: usize,
    group_ids: &[u32],
    acc_kinds: &[AccKind],
    agg_inputs: &[Vec<&Column>],
    states: &mut [Vec<AccState>],
    spillable_bytes: &mut usize,
) -> Result<(), QueryError> {
    for (agg_idx, kind) in acc_kinds.iter().enumerate() {
        let mut handled = true;
        match kind {
            AccKind::CountStar => {
                for &gi in &group_ids[..resolved_len] {
                    increment_grouped_count(states, gi as usize, agg_idx)?;
                }
            }
            AccKind::Count => {
                let col = agg_inputs[agg_idx][0];
                let all_non_null = visit_active_non_null(col, active_rows, resolved_len, |pos| {
                    increment_grouped_count(states, group_ids[pos] as usize, agg_idx)
                })?;
                if all_non_null {
                    for &gi in &group_ids[..resolved_len] {
                        increment_grouped_count(states, gi as usize, agg_idx)?;
                    }
                }
            }
            AccKind::SumI64 => {
                let col = agg_inputs[agg_idx][0];
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::SumI64(acc) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        *acc = Some(match *acc {
                            Some(cur) => cur
                                .checked_add(v)
                                .ok_or_else(|| QueryError::failed("integer sum overflow"))?,
                            None => v,
                        });
                        Ok(())
                    },
                )?;
            }
            AccKind::SumF64 => {
                let col = agg_inputs[agg_idx][0];
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::SumF64(acc) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        *acc = Some(match *acc {
                            Some(cur) => cur + v,
                            None => v,
                        });
                        Ok(())
                    },
                )?;
            }
            AccKind::SumCostDecimal(DataType::F64) => {
                let col = agg_inputs[agg_idx][0];
                let mut last_run: Option<(usize, i128)> = None;
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |pos, v, run_id| {
                        let scaled = if let Some(rid) = run_id {
                            if let Some((cached_rid, cached_val)) = last_run
                                && cached_rid == rid
                            {
                                cached_val
                            } else {
                                let s = eval::f64_to_decimal(
                                    v,
                                    COST_DECIMAL_PRECISION,
                                    COST_DECIMAL_SCALE,
                                )?;
                                last_run = Some((rid, s));
                                s
                            }
                        } else {
                            eval::f64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?
                        };
                        let gi = group_ids[pos] as usize;
                        let AccState::SumCostDecimal(acc) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        add_cost_decimal_acc(acc, scaled)
                    },
                )?;
            }
            AccKind::SumCostDecimal(DataType::I64) => {
                let col = agg_inputs[agg_idx][0];
                let mut last_run: Option<(usize, i128)> = None;
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |pos, v, run_id| {
                        let scaled = if let Some(rid) = run_id {
                            if let Some((cached_rid, cached_val)) = last_run
                                && cached_rid == rid
                            {
                                cached_val
                            } else {
                                let s =
                                    i64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?;
                                last_run = Some((rid, s));
                                s
                            }
                        } else {
                            i64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?
                        };
                        let gi = group_ids[pos] as usize;
                        let AccState::SumCostDecimal(acc) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        add_cost_decimal_acc(acc, scaled)
                    },
                )?;
            }
            AccKind::AvgFloat(DataType::F64) => {
                let col = agg_inputs[agg_idx][0];
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::AvgFloat { sum, count } = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        *sum += v;
                        *count += 1;
                        Ok(())
                    },
                )?;
            }
            AccKind::AvgFloat(DataType::I64) => {
                let col = agg_inputs[agg_idx][0];
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::AvgFloat { sum, count } = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        *sum += v as f64;
                        *count += 1;
                        Ok(())
                    },
                )?;
            }
            AccKind::ApproxPercentile {
                input_type: DataType::F64,
                ..
            } => {
                let col = agg_inputs[agg_idx][0];
                let mut total_delta: isize = 0;
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::ApproxPercentile(sk) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        total_delta += sk.add_returning_delta(v);
                        Ok(())
                    },
                )?;
                *spillable_bytes = spillable_bytes.saturating_add_signed(total_delta);
            }
            AccKind::ApproxPercentile {
                input_type: DataType::I64,
                ..
            } => {
                let col = agg_inputs[agg_idx][0];
                let mut total_delta: isize = 0;
                handled = visit_active_num(
                    col,
                    active_rows,
                    resolved_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |pos, v, _| {
                        let gi = group_ids[pos] as usize;
                        let AccState::ApproxPercentile(sk) = &mut states[gi][agg_idx] else {
                            return Err(QueryError::internal("accumulator kind mismatch"));
                        };
                        total_delta += sk.add_returning_delta(v as f64);
                        Ok(())
                    },
                )?;
                *spillable_bytes = spillable_bytes.saturating_add_signed(total_delta);
            }
            _ => {
                handled = false;
            }
        }
        if !handled {
            for (pos, &gi) in group_ids[..resolved_len].iter().enumerate() {
                let row = active_rows.get(pos);
                let st = &mut states[gi as usize][agg_idx];
                let before = st.spillable_heap_bytes();
                st.fold_row(kind, &agg_inputs[agg_idx], row)?;
                let after = st.spillable_heap_bytes();
                *spillable_bytes = spillable_bytes.saturating_sub(before).saturating_add(after);
            }
        }
    }
    Ok(())
}

fn fold_batch_aggs_global(
    active_rows: ActiveRows<'_>,
    acc_kinds: &[AccKind],
    agg_inputs: &[Vec<&Column>],
    states: &mut [AccState],
) -> Result<(), QueryError> {
    let active_len = active_rows.len();
    for (agg_idx, kind) in acc_kinds.iter().enumerate() {
        let mut handled = true;
        match kind {
            AccKind::CountStar => {
                let AccState::Count(cnt) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let delta =
                    i64::try_from(active_len).map_err(|_| QueryError::failed("count overflow"))?;
                *cnt = cnt
                    .checked_add(delta)
                    .ok_or_else(|| QueryError::failed("count overflow"))?;
            }
            AccKind::Count => {
                let col = agg_inputs[agg_idx][0];
                let mut valid = 0usize;
                let all_non_null = visit_active_non_null(col, active_rows, active_len, |_| {
                    valid += 1;
                    Ok(())
                })?;
                if all_non_null {
                    valid = active_len;
                }
                let AccState::Count(cnt) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let delta =
                    i64::try_from(valid).map_err(|_| QueryError::failed("count overflow"))?;
                *cnt = cnt
                    .checked_add(delta)
                    .ok_or_else(|| QueryError::failed("count overflow"))?;
            }
            AccKind::SumI64 => {
                let col = agg_inputs[agg_idx][0];
                let AccState::SumI64(acc) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let mut cur_acc = *acc;
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |_, v, _| {
                        cur_acc = Some(match cur_acc {
                            Some(cur) => cur
                                .checked_add(v)
                                .ok_or_else(|| QueryError::failed("integer sum overflow"))?,
                            None => v,
                        });
                        Ok(())
                    },
                )?;
                *acc = cur_acc;
            }
            AccKind::SumF64 => {
                let col = agg_inputs[agg_idx][0];
                let AccState::SumF64(acc) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let mut cur_acc = *acc;
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |_, v, _| {
                        cur_acc = Some(match cur_acc {
                            Some(cur) => cur + v,
                            None => v,
                        });
                        Ok(())
                    },
                )?;
                *acc = cur_acc;
            }
            AccKind::SumCostDecimal(DataType::F64) => {
                let col = agg_inputs[agg_idx][0];
                let AccState::SumCostDecimal(acc) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let mut cur_acc = *acc;
                let mut last_run: Option<(usize, i128)> = None;
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |_, v, run_id| {
                        let scaled = if let Some(rid) = run_id {
                            if let Some((cached_rid, cached_val)) = last_run
                                && cached_rid == rid
                            {
                                cached_val
                            } else {
                                let s = eval::f64_to_decimal(
                                    v,
                                    COST_DECIMAL_PRECISION,
                                    COST_DECIMAL_SCALE,
                                )?;
                                last_run = Some((rid, s));
                                s
                            }
                        } else {
                            eval::f64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?
                        };
                        add_cost_decimal_acc(&mut cur_acc, scaled)
                    },
                )?;
                *acc = cur_acc;
            }
            AccKind::SumCostDecimal(DataType::I64) => {
                let col = agg_inputs[agg_idx][0];
                let AccState::SumCostDecimal(acc) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let mut cur_acc = *acc;
                let mut last_run: Option<(usize, i128)> = None;
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |_, v, run_id| {
                        let scaled = if let Some(rid) = run_id {
                            if let Some((cached_rid, cached_val)) = last_run
                                && cached_rid == rid
                            {
                                cached_val
                            } else {
                                let s =
                                    i64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?;
                                last_run = Some((rid, s));
                                s
                            }
                        } else {
                            i64_to_decimal(v, COST_DECIMAL_PRECISION, COST_DECIMAL_SCALE)?
                        };
                        add_cost_decimal_acc(&mut cur_acc, scaled)
                    },
                )?;
                *acc = cur_acc;
            }
            AccKind::AvgFloat(DataType::F64) => {
                let col = agg_inputs[agg_idx][0];
                let AccState::AvgFloat { sum, count } = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let (mut s, mut c) = (*sum, *count);
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |_, v, _| {
                        s += v;
                        c += 1;
                        Ok(())
                    },
                )?;
                *sum = s;
                *count = c;
            }
            AccKind::AvgFloat(DataType::I64) => {
                let col = agg_inputs[agg_idx][0];
                let AccState::AvgFloat { sum, count } = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                let (mut s, mut c) = (*sum, *count);
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |_, v, _| {
                        s += v as f64;
                        c += 1;
                        Ok(())
                    },
                )?;
                *sum = s;
                *count = c;
            }
            AccKind::ApproxPercentile {
                input_type: DataType::F64,
                ..
            } => {
                let col = agg_inputs[agg_idx][0];
                let AccState::ApproxPercentile(sk) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_f64_slice,
                    extract_f64_scalar,
                    |_, v, _| {
                        let _ = sk.add_returning_delta(v);
                        Ok(())
                    },
                )?;
            }
            AccKind::ApproxPercentile {
                input_type: DataType::I64,
                ..
            } => {
                let col = agg_inputs[agg_idx][0];
                let AccState::ApproxPercentile(sk) = &mut states[agg_idx] else {
                    return Err(QueryError::internal("accumulator kind mismatch"));
                };
                handled = visit_active_num(
                    col,
                    active_rows,
                    active_len,
                    extract_i64_slice,
                    extract_i64_scalar,
                    |_, v, _| {
                        let _ = sk.add_returning_delta(v as f64);
                        Ok(())
                    },
                )?;
            }
            _ => {
                handled = false;
            }
        }
        if !handled {
            for pos in 0..active_len {
                let row = active_rows.get(pos);
                states[agg_idx].fold_row(kind, &agg_inputs[agg_idx], row)?;
            }
        }
    }
    Ok(())
}

struct AggLayout<'a> {
    group_types: &'a [DataType],
    acc_kinds: &'a [AccKind],
    partial_schema: &'a Arc<Schema>,
    output_schema: &'a Arc<Schema>,
}

struct GroupTableState<'a> {
    table: &'a mut GroupTable,
    res: &'a mut Reservation,
    unspillable_res: &'a mut Reservation,
}

struct GroupedBatchInputs<'a> {
    group_cols: &'a [&'a Column],
    agg_inputs: &'a [Vec<&'a Column>],
    filter_masks: &'a [Option<Bitmap>],
}

struct SpillPartitionSink<'a> {
    spilled: &'a mut bool,
    writers: &'a mut Vec<Option<SpillAppender>>,
    distinct_spills: &'a mut Vec<Option<DistinctSlotSpill>>,
}

#[derive(Clone, Copy)]
struct FoldHeadroom {
    max_batch_bytes: usize,
    workers: usize,
    check_soft_headroom: bool,
}

fn fold_grouped_row_with_spill(
    row: usize,
    inputs: &GroupedBatchInputs<'_>,
    layout: &AggLayout<'_>,
    state: &mut GroupTableState<'_>,
    spill_sink: &mut SpillPartitionSink<'_>,
    headroom: FoldHeadroom,
    ctx: &ExecContext,
) -> Result<(), QueryError> {
    let hash = hash_cols_row(inputs.group_cols, row, 0);
    let mut distinct_flushed = false;
    let mut table_drained = false;
    for _attempt in 0..3 {
        let existing_gi = state.table.lookup_by_cols(hash, inputs.group_cols, row);
        let mut need_sp = 0usize;
        let mut need_unsp = 0usize;
        if existing_gi.is_none() {
            let key_heap: usize = inputs
                .group_cols
                .iter()
                .map(|c| col_row_heap_estimate(c, row))
                .sum::<usize>()
                + inputs.group_cols.len() * size_of::<KeyAtom>();
            need_sp = need_sp.saturating_add(state.table.new_group_overhead(key_heap));
        }
        for (agg_idx, kind) in layout.acc_kinds.iter().enumerate() {
            if let Some(mask) = &inputs.filter_masks[agg_idx]
                && !mask.get(row)
            {
                continue;
            }
            let (ds, du) = match existing_gi {
                Some(gi) => state.table.states[gi][agg_idx].estimate_fold_growth(
                    kind,
                    &inputs.agg_inputs[agg_idx],
                    row,
                ),
                None => {
                    kind.make_state()
                        .estimate_fold_growth(kind, &inputs.agg_inputs[agg_idx], row)
                }
            };
            need_sp = need_sp.saturating_add(ds);
            need_unsp = need_unsp.saturating_add(du);
        }

        let sp_needed_total = state.table.spillable_bytes.saturating_add(need_sp);
        let unsp_needed_total = state.table.unspillable_bytes.saturating_add(need_unsp);

        // Leave spill-share and pool-wide headroom when multiple workers share a tight pool so
        // sibling workers' unspillable `scan_res` / fresh `GroupTable` allocations cannot starve.
        let actual_growth = sp_needed_total > state.res.size() || existing_gi.is_none();
        let check_soft = actual_growth || headroom.check_soft_headroom;
        let workers = headroom.workers;
        let spill_headroom =
            if check_soft && workers > 1 && state.table.num_groups() >= 16 && !table_drained {
                (ctx.pool.spill_share() / 8).min(4096)
            } else {
                0
            };
        let other_workers_headroom = if check_soft
            && workers > 1
            && state.res.size() >= 4096
            && state.table.num_groups() > 0
            && !table_drained
        {
            headroom
                .max_batch_bytes
                .saturating_mul(workers - 1)
                .saturating_add(4096)
                .min(ctx.pool.cap() / 2)
        } else {
            0
        };
        let mut sp_ok = if sp_needed_total > state.res.size() {
            let delta = sp_needed_total - state.res.size();
            if _attempt == 0 {
                try_grow_chunked(state.res, delta, &ctx.pool)
            } else {
                state.res.try_grow(delta)
            }
        } else {
            Ok(())
        };
        if sp_ok.is_ok() && spill_headroom > 0 {
            if let Err(err) = state.res.try_grow(spill_headroom) {
                let keep = sp_needed_total.max(state.table.spillable_bytes);
                if state.res.size() > keep {
                    state.res.shrink(state.res.size() - keep);
                    sp_ok = match state.res.try_grow(spill_headroom) {
                        Ok(()) => {
                            state.res.shrink(spill_headroom);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    };
                } else {
                    sp_ok = Err(err);
                }
            } else {
                state.res.shrink(spill_headroom);
            }
        }
        if sp_ok.is_ok()
            && other_workers_headroom > 0
            && ctx.pool.reserved().saturating_add(other_workers_headroom) > ctx.pool.cap()
        {
            let keep = sp_needed_total.max(state.table.spillable_bytes);
            if state.res.size() > keep {
                state.res.shrink(state.res.size() - keep);
            }
            if ctx.pool.reserved().saturating_add(other_workers_headroom) > ctx.pool.cap() {
                sp_ok = Err(ColumnError::MemoryLimit {
                    kind: cetra_column::MemoryLimitKind::QueryCap,
                    requested: ctx.pool.reserved().saturating_add(other_workers_headroom),
                    limit: ctx.pool.cap(),
                });
            }
        }
        let sp_failed = sp_ok.is_err();
        let unsp_ok = if sp_ok.is_ok() && unsp_needed_total > state.unspillable_res.size() {
            state
                .unspillable_res
                .try_grow(unsp_needed_total - state.unspillable_res.size())
        } else {
            Ok(())
        };

        let combined_res = sp_ok.and(unsp_ok);
        if let Err(ColumnError::MemoryLimit { .. }) = combined_res {
            let _ = state.res.resize(state.table.spillable_bytes);
            let _ = state.unspillable_res.resize(state.table.unspillable_bytes);
            if sp_failed
                && !distinct_flushed
                && flush_distinct_slots_grouped(
                    spill_sink.distinct_spills,
                    false,
                    state.table,
                    layout.group_types,
                    state.res,
                    ctx,
                )?
            {
                distinct_flushed = true;
                continue;
            }
            if !table_drained && state.table.num_groups() > 0 {
                flush_distinct_slots_grouped(
                    spill_sink.distinct_spills,
                    true,
                    state.table,
                    layout.group_types,
                    state.res,
                    ctx,
                )?;
                if spill_sink.writers.is_empty() {
                    *spill_sink.writers = (0..NUM_SPILL_PARTITIONS).map(|_| None).collect();
                }
                let frame_cap = target_spill_frame_bytes(ctx);
                drain_group_table_to_writers(layout, state, 0, frame_cap, ctx, spill_sink.writers)?;
                *spill_sink.spilled = true;
                table_drained = true;
                continue;
            }
            return Err(QueryError::TooLarge);
        } else if let Err(other) = combined_res {
            return Err(other.into());
        }

        let gi = match existing_gi {
            Some(gi) => gi,
            None => {
                let key: Vec<KeyAtom> = inputs
                    .group_cols
                    .iter()
                    .map(|c| read_key_atom(c, row))
                    .collect();
                state.table.insert_group(hash, key)
            }
        };

        let mut delta_sp_before = 0usize;
        let mut delta_unsp_before = 0usize;
        for (agg_idx, kind) in layout.acc_kinds.iter().enumerate() {
            if let Some(mask) = &inputs.filter_masks[agg_idx]
                && !mask.get(row)
            {
                continue;
            }
            let st = &mut state.table.states[gi][agg_idx];
            delta_sp_before += st.spillable_heap_bytes();
            delta_unsp_before += st.unspillable_heap_bytes();
            st.fold_row(kind, &inputs.agg_inputs[agg_idx], row)?;
            state.table.spillable_bytes = state
                .table
                .spillable_bytes
                .saturating_sub(delta_sp_before)
                .saturating_add(st.spillable_heap_bytes());
            state.table.unspillable_bytes = state
                .table
                .unspillable_bytes
                .saturating_sub(delta_unsp_before)
                .saturating_add(st.unspillable_heap_bytes());
            delta_sp_before = 0;
            delta_unsp_before = 0;
        }
        return Ok(());
    }
    Err(QueryError::TooLarge)
}

fn fold_partial_batch_into_table(
    batch: &Batch,
    start_row: usize,
    layout: &AggLayout<'_>,
    state: &mut GroupTableState<'_>,
    mix_round: u64,
    headroom: usize,
    eval_ctx: &EvalContext,
) -> Result<Option<usize>, QueryError> {
    let num_group_cols = layout.group_types.len();
    let cols: Vec<&Column> = batch.columns().iter().map(Arc::as_ref).collect();
    let group_cols = &cols[..num_group_cols];
    let num_rows = batch.num_rows();

    for row in start_row..num_rows {
        if (row & CANCEL_CHECK_MASK) == 0 && eval_ctx.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let hash = hash_cols_row(group_cols, row, mix_round);
        let existing_gi = state.table.lookup_by_cols(hash, group_cols, row);

        let mut need_sp = 0usize;
        let mut need_unsp = 0usize;
        if existing_gi.is_none() {
            let key_heap: usize = group_cols
                .iter()
                .map(|c| col_row_heap_estimate(c, row))
                .sum::<usize>()
                + group_cols.len() * size_of::<KeyAtom>();
            need_sp = need_sp.saturating_add(state.table.new_group_overhead(key_heap));
        }

        let mut offset = num_group_cols;
        for (agg_idx, kind) in layout.acc_kinds.iter().enumerate() {
            let width = kind.partial_col_count();
            let slice = &cols[offset..offset + width];
            let (ds, du) = match existing_gi {
                Some(gi) => state.table.states[gi][agg_idx].estimate_merge_growth(slice, row),
                None => kind.make_state().estimate_merge_growth(slice, row),
            };
            need_sp = need_sp.saturating_add(ds);
            need_unsp = need_unsp.saturating_add(du);
            offset += width;
        }

        let sp_needed = state.table.spillable_bytes.saturating_add(need_sp);
        let unsp_needed = state.table.unspillable_bytes.saturating_add(need_unsp);
        let before_sp = state.res.size();
        let check_headroom = sp_needed > before_sp
            || existing_gi.is_none()
            || row == start_row
            || (row & HEADROOM_CHECK_STRIDE_MASK) == 0;
        let eff_headroom = if check_headroom && state.table.num_groups() > 0 {
            headroom
        } else {
            0
        };
        let sp_with_headroom = sp_needed.saturating_add(eff_headroom);
        let sp_ok = if sp_with_headroom > before_sp {
            match state.res.try_grow(sp_with_headroom - before_sp) {
                Ok(()) => {
                    let keep = sp_needed.max(before_sp);
                    if state.res.size() > keep {
                        state.res.shrink(state.res.size() - keep);
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            Ok(())
        };
        let unsp_ok = if sp_ok.is_ok() && unsp_needed > state.unspillable_res.size() {
            state
                .unspillable_res
                .try_grow(unsp_needed - state.unspillable_res.size())
        } else {
            Ok(())
        };
        let combined = sp_ok.and(unsp_ok);
        if let Err(ColumnError::MemoryLimit { .. }) = combined {
            let _ = state.res.resize(state.table.spillable_bytes);
            let _ = state.unspillable_res.resize(state.table.unspillable_bytes);
            if state.table.num_groups() > 0 {
                return Ok(Some(row));
            }
            return Err(QueryError::TooLarge);
        } else if let Err(other) = combined {
            return Err(other.into());
        }

        let gi = match existing_gi {
            Some(gi) => gi,
            None => {
                let key: Vec<KeyAtom> = group_cols.iter().map(|c| read_key_atom(c, row)).collect();
                state.table.insert_group(hash, key)
            }
        };

        let mut offset = num_group_cols;
        for (agg_idx, kind) in layout.acc_kinds.iter().enumerate() {
            let width = kind.partial_col_count();
            let st = &mut state.table.states[gi][agg_idx];
            let sp_before = st.spillable_heap_bytes();
            let unsp_before = st.unspillable_heap_bytes();
            st.merge_row(kind, &cols[offset..offset + width], row)?;
            state.table.spillable_bytes = state
                .table
                .spillable_bytes
                .saturating_sub(sp_before)
                .saturating_add(st.spillable_heap_bytes());
            state.table.unspillable_bytes = state
                .table
                .unspillable_bytes
                .saturating_sub(unsp_before)
                .saturating_add(st.unspillable_heap_bytes());
            offset += width;
        }
    }

    match state.res.resize(state.table.spillable_bytes) {
        Ok(()) => {}
        Err(ColumnError::MemoryLimit { .. }) if state.table.num_groups() > 0 => {
            return Ok(Some(num_rows));
        }
        Err(err) => return Err(err.into()),
    }
    if headroom > 0 && state.table.num_groups() > 0 {
        match state.res.try_grow(headroom) {
            Ok(()) => state.res.shrink(headroom),
            Err(ColumnError::MemoryLimit { .. }) => return Ok(Some(num_rows)),
            Err(err) => return Err(err.into()),
        }
    }
    match state.unspillable_res.resize(state.table.unspillable_bytes) {
        Ok(()) => Ok(None),
        Err(ColumnError::MemoryLimit { .. }) if state.table.num_groups() > 0 => Ok(Some(num_rows)),
        Err(err) => Err(err.into()),
    }
}

// ---------------------------------------------------------------------------
// Spill partitioning & partial/output batch construction
// ---------------------------------------------------------------------------

fn target_spill_frame_bytes(ctx: &ExecContext) -> usize {
    (ctx.pool.spill_share() / 4).max(MIN_SPILL_FRAME_BYTES)
}

fn chunk_owned_bytes(keys: &[Vec<KeyAtom>], states: &[Vec<AccState>]) -> (usize, usize) {
    let mut sp = 0usize;
    let mut unsp = 0usize;
    for k in keys {
        sp = sp
            .saturating_add(k.capacity() * size_of::<KeyAtom>())
            .saturating_add(k.iter().map(KeyAtom::heap_bytes).sum::<usize>());
    }
    for s in states {
        sp = sp
            .saturating_add(s.capacity() * size_of::<AccState>())
            .saturating_add(s.iter().map(AccState::spillable_heap_bytes).sum::<usize>());
        unsp = unsp.saturating_add(
            s.iter()
                .map(AccState::unspillable_heap_bytes)
                .sum::<usize>(),
        );
    }
    (sp, unsp)
}

fn group_owned_bytes(
    key_cap: usize,
    key: &[KeyAtom],
    states_cap: usize,
    states: &[AccState],
) -> (usize, usize) {
    let sp = key_cap
        .saturating_mul(size_of::<KeyAtom>())
        .saturating_add(key.iter().map(KeyAtom::heap_bytes).sum::<usize>())
        .saturating_add(states_cap.saturating_mul(size_of::<AccState>()))
        .saturating_add(
            states
                .iter()
                .map(AccState::spillable_heap_bytes)
                .sum::<usize>(),
        );
    let unsp = states
        .iter()
        .map(AccState::unspillable_heap_bytes)
        .sum::<usize>();
    (sp, unsp)
}

fn remaining_owned_bytes(
    keys: &[Option<Vec<KeyAtom>>],
    states: &[Option<Vec<AccState>>],
) -> (usize, usize) {
    let mut rem_sp = keys.len().saturating_mul(size_of::<Option<Vec<KeyAtom>>>())
        + states
            .len()
            .saturating_mul(size_of::<Option<Vec<AccState>>>());
    let mut rem_unsp = 0usize;
    for k in keys.iter().flatten() {
        rem_sp = rem_sp
            .saturating_add(k.capacity() * size_of::<KeyAtom>())
            .saturating_add(k.iter().map(KeyAtom::heap_bytes).sum::<usize>());
    }
    for s in states.iter().flatten() {
        rem_sp = rem_sp
            .saturating_add(s.capacity() * size_of::<AccState>())
            .saturating_add(s.iter().map(AccState::spillable_heap_bytes).sum::<usize>());
        rem_unsp = rem_unsp.saturating_add(
            s.iter()
                .map(AccState::unspillable_heap_bytes)
                .sum::<usize>(),
        );
    }
    (rem_sp, rem_unsp)
}

fn shrink_res_to_remaining(
    keys: &[Option<Vec<KeyAtom>>],
    states: &[Option<Vec<AccState>>],
    res: &mut Reservation,
    unspillable_res: &mut Reservation,
) {
    let (rem_sp, rem_unsp) = remaining_owned_bytes(keys, states);
    if res.size() > rem_sp {
        res.shrink(res.size() - rem_sp);
    }
    if unspillable_res.size() > rem_unsp {
        unspillable_res.shrink(unspillable_res.size() - rem_unsp);
    }
}

struct PartialChunkCtx<'a> {
    writer: &'a mut SpillAppender,
    frame_cap_bytes: usize,
    ctx: &'a ExecContext,
    scratch: &'a mut Reservation,
}

fn write_partial_chunk(
    layout: &AggLayout<'_>,
    chunk_ctx: &mut PartialChunkCtx<'_>,
    mut chunk_keys: Vec<Vec<KeyAtom>>,
    mut chunk_states: Vec<Vec<AccState>>,
    res: &mut Reservation,
    unspillable_res: &mut Reservation,
    mut distinct_spills: Option<&mut [Option<DistinctSlotSpill>]>,
) -> Result<(), QueryError> {
    let n = chunk_keys.len();
    if n == 0 {
        return Ok(());
    }
    let batch = match build_partial_batch(
        Arc::clone(layout.partial_schema),
        layout.group_types,
        layout.acc_kinds,
        &chunk_keys,
        &chunk_states,
        &chunk_ctx.ctx.eval,
        chunk_ctx.scratch,
    ) {
        Ok(b) => b,
        Err(QueryError::TooLarge) if n > 1 => {
            chunk_ctx.scratch.free();
            let half = n / 2;
            let right_keys = chunk_keys.split_off(half);
            let right_states = chunk_states.split_off(half);
            write_partial_chunk(
                layout,
                chunk_ctx,
                chunk_keys,
                chunk_states,
                res,
                unspillable_res,
                distinct_spills.as_deref_mut(),
            )?;
            return write_partial_chunk(
                layout,
                chunk_ctx,
                right_keys,
                right_states,
                res,
                unspillable_res,
                distinct_spills,
            );
        }
        Err(QueryError::TooLarge) if distinct_spills.is_some() => {
            chunk_ctx.scratch.free();
            let Some(ds) = distinct_spills.as_deref_mut() else {
                return Err(QueryError::TooLarge);
            };
            let (old_sp, _) = chunk_owned_bytes(&chunk_keys, &chunk_states);
            if !flush_chunk_distinct_to_spills(
                ds,
                layout.group_types,
                &chunk_keys,
                &mut chunk_states,
                chunk_ctx.ctx,
            )? {
                return Err(QueryError::TooLarge);
            }
            let (new_sp, _) = chunk_owned_bytes(&chunk_keys, &chunk_states);
            res.shrink(old_sp.saturating_sub(new_sp));
            build_partial_batch(
                Arc::clone(layout.partial_schema),
                layout.group_types,
                layout.acc_kinds,
                &chunk_keys,
                &chunk_states,
                &chunk_ctx.ctx.eval,
                chunk_ctx.scratch,
            )?
        }
        Err(err) => {
            chunk_ctx.scratch.free();
            return Err(err);
        }
    };
    if batch.memory_bytes() > chunk_ctx.frame_cap_bytes && n > 1 {
        drop(batch);
        chunk_ctx.scratch.free();
        let half = n / 2;
        let right_keys = chunk_keys.split_off(half);
        let right_states = chunk_states.split_off(half);
        write_partial_chunk(
            layout,
            chunk_ctx,
            chunk_keys,
            chunk_states,
            res,
            unspillable_res,
            distinct_spills.as_deref_mut(),
        )?;
        return write_partial_chunk(
            layout,
            chunk_ctx,
            right_keys,
            right_states,
            res,
            unspillable_res,
            distinct_spills,
        );
    }
    let (chunk_sp, chunk_unsp) = chunk_owned_bytes(&chunk_keys, &chunk_states);
    drop(chunk_keys);
    drop(chunk_states);
    res.shrink(chunk_sp);
    unspillable_res.shrink(chunk_unsp);
    chunk_ctx.writer.append_batch(&batch, None)?;
    drop(batch);
    chunk_ctx.scratch.free();
    Ok(())
}

fn merge_distinct_spills_into(src: &mut HashAgg, dst: &mut HashAgg) -> Result<(), QueryError> {
    for agg_idx in 0..dst.distinct_spills.len() {
        let src_spilled = src.distinct_spills[agg_idx]
            .as_ref()
            .is_some_and(DistinctSlotSpill::has_spilled);
        let dst_spilled = dst.distinct_spills[agg_idx]
            .as_ref()
            .is_some_and(DistinctSlotSpill::has_spilled);
        if src_spilled || dst_spilled {
            src.flush_distinct_slot_idx(agg_idx)?;
            dst.flush_distinct_slot_idx(agg_idx)?;
            src.finish_distinct_slot_idx(agg_idx);
            dst.finish_distinct_slot_idx(agg_idx);
            if let (Some(src_slot), Some(dst_slot)) = (
                src.distinct_spills[agg_idx].as_mut(),
                dst.distinct_spills[agg_idx].as_mut(),
            ) {
                dst_slot.spilled = true;
                dst_slot.files.append(&mut src_slot.files);
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "drains remaining in-memory group slices directly into partition and distinct spill writers"
)]
fn drain_remaining_groups_to_writers(
    layout: &AggLayout<'_>,
    hashes: &[u64],
    keys: &mut [Option<Vec<KeyAtom>>],
    states: &mut [Option<Vec<AccState>>],
    start_gi: usize,
    res: &mut Reservation,
    unspillable_res: &mut Reservation,
    ctx: &ExecContext,
    writers: &mut Vec<Option<SpillAppender>>,
    distinct_spills: &mut [Option<DistinctSlotSpill>],
) -> Result<(), QueryError> {
    let frame_cap_bytes = target_spill_frame_bytes(ctx);
    let mut distinct_scratch = ctx.pool.register("distinct_rem_spill", false);
    for (agg_idx, slot_opt) in distinct_spills.iter_mut().enumerate() {
        let Some(slot) = slot_opt.as_mut() else {
            continue;
        };
        if !slot.has_spilled() {
            continue;
        }
        for idx in start_gi..keys.len() {
            if let (Some(k), Some(row_states)) = (keys[idx].as_ref(), states[idx].as_mut()) {
                let before_sp = row_states[agg_idx].spillable_heap_bytes();
                if let Some(ds) = DrainedDistinctSet::take_from(&mut row_states[agg_idx]) {
                    res.shrink(before_sp);
                    write_grouped_drained_set(
                        slot,
                        layout.group_types,
                        k.as_slice(),
                        ds,
                        frame_cap_bytes,
                        ctx,
                        &mut distinct_scratch,
                    )?;
                }
            }
        }
    }
    drop(distinct_scratch);

    if writers.is_empty() {
        *writers = (0..NUM_SPILL_PARTITIONS).map(|_| None).collect();
    }
    let mut buckets: Vec<Vec<usize>> = (0..NUM_SPILL_PARTITIONS).map(|_| Vec::new()).collect();
    for (gi, key) in keys.iter().enumerate().skip(start_gi) {
        if key.is_some() {
            let p = spill_partition(hashes[gi]);
            buckets[p].push(gi);
        }
    }

    let mut scratch = ctx.pool.register("hash_agg_rem_spill_build", false);
    for (p, indices) in buckets.iter().enumerate() {
        if indices.is_empty() {
            continue;
        }
        let writer = writers[p].get_or_insert_with(|| ctx.spill.create_appender());
        let mut pos = 0usize;
        while pos < indices.len() {
            let mut chunk_end = pos;
            let mut est_bytes = 0usize;
            while chunk_end < indices.len() && chunk_end - pos < ctx.batch_size.max(1) {
                let gi = indices[chunk_end];
                if let (Some(k), Some(s)) = (&keys[gi], &states[gi]) {
                    let row_est = estimate_partial_group_bytes(k, s);
                    if chunk_end > pos && est_bytes.saturating_add(row_est) > frame_cap_bytes {
                        break;
                    }
                    est_bytes = est_bytes.saturating_add(row_est);
                }
                chunk_end += 1;
            }
            let chunk_indices = &indices[pos..chunk_end];
            let mut chunk_keys = Vec::with_capacity(chunk_indices.len());
            let mut chunk_states = Vec::with_capacity(chunk_indices.len());
            for &gi in chunk_indices {
                if let (Some(k), Some(s)) = (keys[gi].take(), states[gi].take()) {
                    chunk_keys.push(k);
                    chunk_states.push(s);
                }
            }
            let mut chunk_ctx = PartialChunkCtx {
                writer,
                frame_cap_bytes,
                ctx,
                scratch: &mut scratch,
            };
            write_partial_chunk(
                layout,
                &mut chunk_ctx,
                chunk_keys,
                chunk_states,
                res,
                unspillable_res,
                Some(distinct_spills),
            )?;
            pos = chunk_end;
        }
    }
    res.free();
    unspillable_res.free();
    Ok(())
}

fn drain_group_table_to_writers(
    layout: &AggLayout<'_>,
    state: &mut GroupTableState<'_>,
    mix_round: u64,
    frame_cap_bytes: usize,
    ctx: &ExecContext,
    writers: &mut [Option<SpillAppender>],
) -> Result<(), QueryError> {
    state.table.slots = Vec::new();
    state.table.hashes = Vec::new();
    let mut keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut state.table.keys)
        .into_iter()
        .map(Some)
        .collect();
    let mut states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut state.table.states)
        .into_iter()
        .map(Some)
        .collect();
    state.table.spillable_bytes = 0;
    state.table.unspillable_bytes = 0;
    shrink_res_to_remaining(&keys, &states, state.res, state.unspillable_res);

    let mut buckets: Vec<Vec<usize>> = (0..NUM_SPILL_PARTITIONS).map(|_| Vec::new()).collect();
    for (gi, key) in keys.iter().enumerate() {
        if let Some(k) = key {
            let h = hash_atoms(k, mix_round);
            let p = spill_partition(h);
            buckets[p].push(gi);
        }
    }

    let mut scratch = ctx.pool.register("hash_agg_spill_build", false);
    for (p, indices) in buckets.iter().enumerate() {
        if indices.is_empty() {
            continue;
        }
        let writer = writers[p].get_or_insert_with(|| ctx.spill.create_appender());

        let mut pos = 0usize;
        while pos < indices.len() {
            // Write small chunks bounded by `frame_cap_bytes` so SpillReader always fits in tight pools.
            let mut chunk_end = pos;
            let mut est_bytes = 0usize;
            while chunk_end < indices.len() && chunk_end - pos < ctx.batch_size.max(1) {
                let gi = indices[chunk_end];
                if let (Some(k), Some(s)) = (&keys[gi], &states[gi]) {
                    let row_est = estimate_partial_group_bytes(k, s);
                    if chunk_end > pos && est_bytes.saturating_add(row_est) > frame_cap_bytes {
                        break;
                    }
                    est_bytes = est_bytes.saturating_add(row_est);
                }
                chunk_end += 1;
            }
            let chunk_indices = &indices[pos..chunk_end];
            let mut chunk_keys = Vec::with_capacity(chunk_indices.len());
            let mut chunk_states = Vec::with_capacity(chunk_indices.len());
            for &gi in chunk_indices {
                if let (Some(k), Some(s)) = (keys[gi].take(), states[gi].take()) {
                    chunk_keys.push(k);
                    chunk_states.push(s);
                }
            }
            let mut chunk_ctx = PartialChunkCtx {
                writer,
                frame_cap_bytes,
                ctx,
                scratch: &mut scratch,
            };
            write_partial_chunk(
                layout,
                &mut chunk_ctx,
                chunk_keys,
                chunk_states,
                state.res,
                state.unspillable_res,
                None,
            )?;
            pos = chunk_end;
        }
    }
    drop(keys);
    drop(states);
    state.res.free();
    state.unspillable_res.free();
    Ok(())
}

fn take_partial_batch_rows(
    batch: &Batch,
    indices: &[u32],
    res: &mut Reservation,
) -> Result<Batch, QueryError> {
    let mut cols = Vec::with_capacity(batch.columns().len());
    for col in batch.columns() {
        cols.push(Column::Flat(col.take(indices, Some(res))?));
    }
    Ok(Batch::try_new_all(
        Arc::clone(batch.schema()),
        cols,
        indices.len(),
    )?)
}

fn write_chunked_partial_rows(
    writer: &mut SpillAppender,
    batch: &Batch,
    indices: &[u32],
    frame_cap_bytes: usize,
    res: &mut Reservation,
) -> Result<(), QueryError> {
    if indices.is_empty() {
        return Ok(());
    }
    let rows_per_row_est = (batch.memory_bytes() / batch.raw_len().max(1)).max(1);
    let max_rows = (frame_cap_bytes / rows_per_row_est)
        .max(1)
        .min(indices.len());
    let mut start = 0usize;
    while start < indices.len() {
        let end = (start + max_rows).min(indices.len());
        let sub_idx = &indices[start..end];
        let sub = match take_partial_batch_rows(batch, sub_idx, res) {
            Ok(s) => s,
            Err(QueryError::TooLarge) if sub_idx.len() > 1 => {
                res.free();
                let half = sub_idx.len() / 2;
                write_chunked_partial_rows(writer, batch, &sub_idx[..half], frame_cap_bytes, res)?;
                write_chunked_partial_rows(writer, batch, &sub_idx[half..], frame_cap_bytes, res)?;
                start = end;
                continue;
            }
            Err(err) => {
                res.free();
                return Err(err);
            }
        };
        if sub.memory_bytes() > frame_cap_bytes && sub_idx.len() > 1 {
            drop(sub);
            res.free();
            let half = sub_idx.len() / 2;
            write_chunked_partial_rows(writer, batch, &sub_idx[..half], frame_cap_bytes, res)?;
            write_chunked_partial_rows(writer, batch, &sub_idx[half..], frame_cap_bytes, res)?;
        } else {
            writer.append_batch(&sub, None)?;
            drop(sub);
            res.free();
        }
        start = end;
    }
    Ok(())
}

fn route_partial_batch_to_writers(
    batch: &Batch,
    start_row: usize,
    num_group_cols: usize,
    mix_round: u64,
    frame_cap_bytes: usize,
    ctx: &ExecContext,
    writers: &mut [Option<SpillAppender>],
) -> Result<(), QueryError> {
    let cols: Vec<&Column> = batch.columns().iter().map(Arc::as_ref).collect();
    let group_cols = &cols[..num_group_cols];
    let num_rows = batch.num_rows();
    if start_row >= num_rows {
        return Ok(());
    }
    let mut part_rows: Vec<Vec<u32>> = (0..NUM_SPILL_PARTITIONS).map(|_| Vec::new()).collect();
    for row in start_row..num_rows {
        if (row & CANCEL_CHECK_MASK) == 0 && ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let h = hash_cols_row(group_cols, row, mix_round);
        let p = spill_partition(h);
        part_rows[p].push(row as u32);
    }

    let mut scratch = ctx.pool.register("hash_agg_route_take", false);
    for (p, rows) in part_rows.into_iter().enumerate() {
        if rows.is_empty() {
            continue;
        }
        let writer = writers[p].get_or_insert_with(|| ctx.spill.create_appender());
        write_chunked_partial_rows(writer, batch, &rows, frame_cap_bytes, &mut scratch)?;
    }
    Ok(())
}

fn estimate_partial_group_bytes(key: &[KeyAtom], states: &[AccState]) -> usize {
    let mut total = key.len() * 16 + key.iter().map(KeyAtom::heap_bytes).sum::<usize>();
    for st in states {
        total += 32 + st.spillable_heap_bytes() + st.unspillable_heap_bytes();
    }
    total
}

fn build_partial_batch(
    partial_schema: Arc<Schema>,
    group_types: &[DataType],
    acc_kinds: &[AccKind],
    keys: &[Vec<KeyAtom>],
    states: &[Vec<AccState>],
    eval_ctx: &EvalContext,
    res: &mut Reservation,
) -> Result<Batch, QueryError> {
    let num_rows = states.len();
    let mut columns = Vec::with_capacity(partial_schema.len());

    // Build group-by key columns.
    for (g_idx, dt) in group_types.iter().enumerate() {
        let scalars: Vec<ScalarValue> = keys.iter().map(|k| k[g_idx].to_scalar(dt)).collect();
        let col = build_column_from_scalars(dt, &scalars, eval_ctx, res)?;
        columns.push(col);
    }

    // Build partial-state accumulator columns.
    let mut row_encoded: Vec<Vec<ScalarValue>> = Vec::with_capacity(num_rows);
    for row_states in states {
        let mut vals = Vec::with_capacity(partial_schema.len() - group_types.len());
        for (st, kind) in row_states.iter().zip(acc_kinds) {
            st.encode_partial_scalars(kind, &mut vals);
        }
        row_encoded.push(vals);
    }

    let partial_acc_fields = &partial_schema.fields()[group_types.len()..];
    for (col_idx, field) in partial_acc_fields.iter().enumerate() {
        let scalars: Vec<ScalarValue> = row_encoded.iter().map(|r| r[col_idx].clone()).collect();
        let col = build_column_from_scalars(&field.data_type, &scalars, eval_ctx, res)?;
        columns.push(col);
    }

    Ok(Batch::try_new_all(partial_schema, columns, num_rows)?)
}

fn emit_chunked_output_batches(
    layout: &AggLayout<'_>,
    keys: &[Vec<KeyAtom>],
    states: &[Vec<AccState>],
    batch_size: usize,
    eval_ctx: &EvalContext,
    res: &mut Reservation,
) -> Result<Vec<Batch>, QueryError> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < states.len() {
        let end = (start + batch_size).min(states.len());
        let b = build_output_batch(
            Arc::clone(layout.output_schema),
            layout.group_types,
            layout.acc_kinds,
            &keys[start..end],
            &states[start..end],
            eval_ctx,
            res,
        )?;
        out.push(b);
        start = end;
    }
    Ok(out)
}

fn build_output_batch(
    output_schema: Arc<Schema>,
    group_types: &[DataType],
    acc_kinds: &[AccKind],
    keys: &[Vec<KeyAtom>],
    states: &[Vec<AccState>],
    eval_ctx: &EvalContext,
    res: &mut Reservation,
) -> Result<Batch, QueryError> {
    build_output_batch_opt(
        output_schema,
        group_types,
        acc_kinds,
        keys,
        states,
        eval_ctx,
        Some(res),
    )
}

fn build_output_batch_opt(
    output_schema: Arc<Schema>,
    group_types: &[DataType],
    acc_kinds: &[AccKind],
    keys: &[Vec<KeyAtom>],
    states: &[Vec<AccState>],
    eval_ctx: &EvalContext,
    mut res: Option<&mut Reservation>,
) -> Result<Batch, QueryError> {
    let num_rows = states.len();
    let mut columns = Vec::with_capacity(output_schema.len());

    for (g_idx, dt) in group_types.iter().enumerate() {
        let scalars: Vec<ScalarValue> = keys.iter().map(|k| k[g_idx].to_scalar(dt)).collect();
        let col = build_column_from_scalars_opt(dt, &scalars, eval_ctx, res.as_deref_mut())?;
        columns.push(col);
    }

    for (agg_idx, kind) in acc_kinds.iter().enumerate() {
        let field = &output_schema.fields()[group_types.len() + agg_idx];
        let mut scalars = Vec::with_capacity(num_rows);
        for row_states in states {
            scalars.push(row_states[agg_idx].finalize_scalar(kind)?);
        }
        let col = build_column_from_scalars_opt(
            &field.data_type,
            &scalars,
            eval_ctx,
            res.as_deref_mut(),
        )?;
        columns.push(col);
    }

    Ok(Batch::try_new_all(output_schema, columns, num_rows)?)
}

fn build_column_from_scalars(
    dt: &DataType,
    scalars: &[ScalarValue],
    eval_ctx: &EvalContext,
    res: &mut Reservation,
) -> Result<Column, QueryError> {
    build_column_from_scalars_opt(dt, scalars, eval_ctx, Some(res))
}

fn build_column_from_scalars_opt(
    dt: &DataType,
    scalars: &[ScalarValue],
    eval_ctx: &EvalContext,
    mut res: Option<&mut Reservation>,
) -> Result<Column, QueryError> {
    let before = res.as_ref().map_or(0, |r| r.size());
    let refs: Vec<ElemRef<'_>> = scalars
        .iter()
        .map(|sv| {
            if sv.is_null() {
                ElemRef::Null
            } else {
                ElemRef::Scalar(sv)
            }
        })
        .collect();
    let col = build_flat_from_elem_refs(dt, &refs, &mut res, eval_ctx, before)?;
    reconcile_output(&mut res, before, col.memory_bytes())?;
    Ok(col)
}

struct HashAggSpillTask {
    file: SpillFile,
    depth: usize,
}

struct HashAggInMemoryRows {
    keys: Vec<Option<Vec<KeyAtom>>>,
    states: Vec<Option<Vec<AccState>>>,
    pos: usize,
    res: Reservation,
    unspillable_res: Reservation,
}

enum FoldPartitionResult {
    Empty,
    Ready(HashAggInMemoryRows),
    Repartitioned(Vec<HashAggSpillTask>),
    Stream(Box<dyn PartitionStream>),
}

fn build_group_sort_keys(group_types: &[DataType]) -> Vec<SortKey> {
    group_types
        .iter()
        .enumerate()
        .map(|(i, dt)| SortKey {
            expr: Expr::Column {
                index: i,
                name: format!("g_{i}"),
                data_type: dt.clone(),
            },
            descending: false,
            nulls_first: false,
        })
        .collect()
}

fn push_mem_rows_to_sort(
    mut mem: HashAggInMemoryRows,
    layout: &AggLayout<'_>,
    left_sort: &mut ExternalSort,
    left_in_res: &mut Reservation,
    batch_size: usize,
    eval_ctx: &EvalContext,
) -> Result<(), QueryError> {
    let step = batch_size.max(1);
    while mem.pos < mem.states.len() {
        let end = (mem.pos + step).min(mem.states.len());
        let mut chunk_keys = Vec::with_capacity(end - mem.pos);
        let mut chunk_states = Vec::with_capacity(end - mem.pos);
        for gi in mem.pos..end {
            if let (Some(k), Some(s)) = (mem.keys[gi].take(), mem.states[gi].take()) {
                chunk_keys.push(k);
                chunk_states.push(s);
            }
        }
        mem.pos = end;
        let (c_sp, c_unsp) = chunk_owned_bytes(&chunk_keys, &chunk_states);
        mem.res.shrink(c_sp);
        mem.unspillable_res.shrink(c_unsp);
        let b = build_output_batch(
            Arc::clone(layout.output_schema),
            layout.group_types,
            layout.acc_kinds,
            &chunk_keys,
            &chunk_states,
            eval_ctx,
            left_in_res,
        )?;
        drop(chunk_keys);
        drop(chunk_states);
        left_sort.consume(b, left_in_res)?;
        left_in_res.free();
    }
    mem.res.free();
    mem.unspillable_res.free();
    Ok(())
}

fn finalize_local_partition_distinct_stream(
    layout: &AggLayout<'_>,
    ctx: &ExecContext,
    cancel: &CancelToken,
    mut local_distinct: Vec<Option<DistinctSlotSpill>>,
    left_sort: ExternalSort,
) -> Result<Box<dyn PartitionStream>, QueryError> {
    let group_sort_keys = build_group_sort_keys(layout.group_types);
    let left_stream = left_sort.into_stream()?;
    let mut right_streams: Vec<(usize, Box<dyn PartitionStream>)> = Vec::new();
    for (agg_idx, slot_opt) in local_distinct.iter_mut().enumerate() {
        let Some(slot) = slot_opt.as_mut() else {
            continue;
        };
        if !slot.has_spilled() {
            continue;
        }
        slot.finish_into_files(ctx);
        let files = std::mem::take(&mut slot.files);
        if files.is_empty() {
            continue;
        }
        let mut val_sort_keys = group_sort_keys.clone();
        val_sort_keys.push(SortKey {
            expr: Expr::Column {
                index: layout.group_types.len(),
                name: "d_val".to_owned(),
                data_type: slot.distinct_type.clone(),
            },
            descending: false,
            nulls_first: false,
        });
        let mut d_sort = ExternalSort::new(
            Arc::clone(&slot.row_schema),
            val_sort_keys,
            None,
            ctx.clone(),
        );
        let mut d_res = ctx.pool.register("part_distinct_sort_in", false);
        for file in files {
            let mut reader = file.open_reader(Arc::clone(&slot.row_schema))?;
            while let Some(b) = reader.next_batch(Some(&mut d_res))? {
                if cancel.is_cancelled() || ctx.eval.cancel.is_cancelled() {
                    return Err(QueryError::Cancelled);
                }
                d_sort.consume(b, &mut d_res)?;
                d_res.free();
            }
        }
        drop(d_res);
        let sorted_d = d_sort.into_stream()?;
        let count_stream = DistinctCountPerGroupStream::new(
            sorted_d,
            &slot.row_schema,
            layout.group_types.to_vec(),
            ctx,
        )?;
        right_streams.push((agg_idx, Box::new(count_stream)));
    }
    Ok(Box::new(DistinctLeftOuterJoinStream::new(
        Arc::clone(layout.output_schema),
        layout.group_types.to_vec(),
        group_sort_keys,
        left_stream,
        right_streams,
        ctx.clone(),
    )))
}

fn fold_spill_partition_or_repartition(
    layout: &AggLayout<'_>,
    ctx: &ExecContext,
    cancel: &CancelToken,
    file: SpillFile,
    depth: usize,
    mut part_distinct: Option<&mut Vec<Option<DistinctSlotSpill>>>,
) -> Result<FoldPartitionResult, QueryError> {
    let mut reader = file.open_reader(Arc::clone(layout.partial_schema))?;
    let mut reader_res = ctx.pool.register("hash_agg_merge_read", false);
    let mut local_table = GroupTable::new(layout.acc_kinds.to_vec());
    let mut local_res = ctx.pool.register("hash_agg_merge", true);
    let mut local_unsp = ctx.pool.register("hash_agg_merge_unsp", false);
    let has_distinct = layout
        .acc_kinds
        .iter()
        .any(|k| matches!(k, AccKind::CountDistinct(_)));
    let mut owned_local_distinct = if part_distinct.is_none() && has_distinct {
        Some(new_distinct_spills(
            layout.acc_kinds,
            layout.group_types,
            ctx,
        )?)
    } else {
        None
    };
    let frame_cap = target_spill_frame_bytes(ctx);
    let mut max_batch_bytes = frame_cap;

    while let Some(batch) = reader.next_batch(Some(&mut reader_res))? {
        if cancel.is_cancelled() || ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        max_batch_bytes = max_batch_bytes.max(batch.memory_bytes());
        let mut start_row = 0usize;
        let mut flushed_on_this_batch = false;
        loop {
            let headroom = max_batch_bytes.saturating_sub(reader_res.size());
            let mut group_state = GroupTableState {
                table: &mut local_table,
                res: &mut local_res,
                unspillable_res: &mut local_unsp,
            };
            let fold_res = fold_partial_batch_into_table(
                &batch,
                start_row,
                layout,
                &mut group_state,
                (depth as u64) | TABLE_HASH_DOMAIN_BIT,
                headroom,
                &ctx.eval,
            );
            match fold_res {
                Ok(None) => {
                    drop(batch);
                    reader_res.free();
                    break;
                }
                Ok(Some(failed_row)) => {
                    let distinct_ref = part_distinct
                        .as_deref_mut()
                        .or(owned_local_distinct.as_mut());
                    if let Some(ds) = distinct_ref
                        && !flushed_on_this_batch
                        && flush_distinct_slots_grouped(
                            ds,
                            false,
                            &mut local_table,
                            layout.group_types,
                            &mut local_res,
                            ctx,
                        )?
                    {
                        flushed_on_this_batch = true;
                        start_row = failed_row;
                        continue;
                    }
                    if depth >= MAX_REPARTITION_DEPTH {
                        return Err(QueryError::TooLarge);
                    }
                    let next_depth = depth + 1;
                    let mix_round = next_depth as u64;
                    let mut sub_writers: Vec<Option<SpillAppender>> =
                        (0..NUM_SPILL_PARTITIONS).map(|_| None).collect();

                    if local_table.num_groups() > 0 {
                        let any_local_spilled = owned_local_distinct.as_ref().is_some_and(|ds| {
                            ds.iter()
                                .any(|s| s.as_ref().is_some_and(DistinctSlotSpill::has_spilled))
                        });
                        if let Some(ds) = part_distinct.as_deref_mut() {
                            flush_distinct_slots_grouped(
                                ds,
                                false,
                                &mut local_table,
                                layout.group_types,
                                &mut local_res,
                                ctx,
                            )?;
                        } else if let Some(ds) = owned_local_distinct.as_mut()
                            && any_local_spilled
                        {
                            flush_distinct_slots_grouped(
                                ds,
                                false,
                                &mut local_table,
                                layout.group_types,
                                &mut local_res,
                                ctx,
                            )?;
                        }
                        let mut group_state = GroupTableState {
                            table: &mut local_table,
                            res: &mut local_res,
                            unspillable_res: &mut local_unsp,
                        };
                        drain_group_table_to_writers(
                            layout,
                            &mut group_state,
                            mix_round,
                            frame_cap,
                            ctx,
                            &mut sub_writers,
                        )?;
                    }
                    route_partial_batch_to_writers(
                        &batch,
                        failed_row,
                        layout.group_types.len(),
                        mix_round,
                        frame_cap,
                        ctx,
                        &mut sub_writers,
                    )?;
                    drop(batch);
                    reader_res.free();

                    while let Some(rem_batch) = reader.next_batch(Some(&mut reader_res))? {
                        if cancel.is_cancelled() || ctx.eval.cancel.is_cancelled() {
                            return Err(QueryError::Cancelled);
                        }
                        route_partial_batch_to_writers(
                            &rem_batch,
                            0,
                            layout.group_types.len(),
                            mix_round,
                            frame_cap,
                            ctx,
                            &mut sub_writers,
                        )?;
                        drop(rem_batch);
                        reader_res.free();
                    }

                    drop(reader);
                    drop(file);
                    drop(local_res);
                    drop(local_unsp);
                    drop(reader_res);

                    let mut sub_tasks = Vec::new();
                    for w in sub_writers.into_iter().flatten() {
                        if let Some(f) = w.finish() {
                            sub_tasks.push(HashAggSpillTask {
                                file: f,
                                depth: next_depth,
                            });
                        }
                    }

                    if let Some(mut local_ds) = owned_local_distinct.take()
                        && local_ds
                            .iter()
                            .any(|s| s.as_ref().is_some_and(DistinctSlotSpill::has_spilled))
                    {
                        let group_sort_keys = build_group_sort_keys(layout.group_types);
                        let mut left_sort = ExternalSort::new(
                            Arc::clone(layout.output_schema),
                            group_sort_keys,
                            None,
                            ctx.clone(),
                        );
                        let mut left_in_res = ctx.pool.register("part_distinct_left", false);
                        let mut sub_q: VecDeque<HashAggSpillTask> = sub_tasks.into();
                        while let Some(st) = sub_q.pop_front() {
                            match fold_spill_partition_or_repartition(
                                layout,
                                ctx,
                                cancel,
                                st.file,
                                st.depth,
                                Some(&mut local_ds),
                            )? {
                                FoldPartitionResult::Empty => {}
                                FoldPartitionResult::Ready(mem) => {
                                    push_mem_rows_to_sort(
                                        mem,
                                        layout,
                                        &mut left_sort,
                                        &mut left_in_res,
                                        ctx.batch_size,
                                        &ctx.eval,
                                    )?;
                                }
                                FoldPartitionResult::Repartitioned(nested) => {
                                    for nt in nested.into_iter().rev() {
                                        sub_q.push_front(nt);
                                    }
                                }
                                FoldPartitionResult::Stream(mut stream) => {
                                    while let Some(b) =
                                        stream.next_batch(cancel, Some(&mut left_in_res))?
                                    {
                                        left_sort.consume(b, &mut left_in_res)?;
                                        left_in_res.free();
                                    }
                                }
                            }
                        }
                        drop(left_in_res);
                        let join_stream = finalize_local_partition_distinct_stream(
                            layout, ctx, cancel, local_ds, left_sort,
                        )?;
                        return Ok(FoldPartitionResult::Stream(join_stream));
                    }

                    return Ok(FoldPartitionResult::Repartitioned(sub_tasks));
                }
                Err(err) => return Err(err),
            }
        }
    }

    drop(reader);
    drop(file);
    drop(reader_res);

    let any_spilled_here = part_distinct
        .as_deref()
        .or(owned_local_distinct.as_ref())
        .is_some_and(|ds| {
            ds.iter()
                .any(|s| s.as_ref().is_some_and(DistinctSlotSpill::has_spilled))
        });
    if any_spilled_here {
        if let Some(ds) = part_distinct {
            flush_distinct_slots_grouped(
                ds,
                false,
                &mut local_table,
                layout.group_types,
                &mut local_res,
                ctx,
            )?;
        } else if let Some(mut local_ds) = owned_local_distinct.take() {
            for slot_opt in &mut local_ds {
                if let Some(slot) = slot_opt.as_mut() {
                    flush_distinct_slot_grouped(
                        slot,
                        &mut local_table,
                        layout.group_types,
                        &mut local_res,
                        ctx,
                    )?;
                }
            }
            local_table.slots = Vec::new();
            local_table.hashes = Vec::new();
            let keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut local_table.keys)
                .into_iter()
                .map(Some)
                .collect();
            let states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut local_table.states)
                .into_iter()
                .map(Some)
                .collect();
            local_table.spillable_bytes = 0;
            local_table.unspillable_bytes = 0;
            if states.is_empty() {
                local_res.free();
                local_unsp.free();
                return Ok(FoldPartitionResult::Empty);
            }
            shrink_res_to_remaining(&keys, &states, &mut local_res, &mut local_unsp);
            let mem = HashAggInMemoryRows {
                keys,
                states,
                pos: 0,
                res: local_res,
                unspillable_res: local_unsp,
            };
            let group_sort_keys = build_group_sort_keys(layout.group_types);
            let mut left_sort = ExternalSort::new(
                Arc::clone(layout.output_schema),
                group_sort_keys,
                None,
                ctx.clone(),
            );
            let mut left_in_res = ctx.pool.register("part_distinct_left", false);
            push_mem_rows_to_sort(
                mem,
                layout,
                &mut left_sort,
                &mut left_in_res,
                ctx.batch_size,
                &ctx.eval,
            )?;
            drop(left_in_res);
            let join_stream =
                finalize_local_partition_distinct_stream(layout, ctx, cancel, local_ds, left_sort)?;
            return Ok(FoldPartitionResult::Stream(join_stream));
        }
    }

    local_table.slots = Vec::new();
    local_table.hashes = Vec::new();
    let keys: Vec<Option<Vec<KeyAtom>>> = std::mem::take(&mut local_table.keys)
        .into_iter()
        .map(Some)
        .collect();
    let states: Vec<Option<Vec<AccState>>> = std::mem::take(&mut local_table.states)
        .into_iter()
        .map(Some)
        .collect();
    local_table.spillable_bytes = 0;
    local_table.unspillable_bytes = 0;
    if states.is_empty() {
        local_res.free();
        local_unsp.free();
        return Ok(FoldPartitionResult::Empty);
    }
    shrink_res_to_remaining(&keys, &states, &mut local_res, &mut local_unsp);
    Ok(FoldPartitionResult::Ready(HashAggInMemoryRows {
        keys,
        states,
        pos: 0,
        res: local_res,
        unspillable_res: local_unsp,
    }))
}

struct HashAggStream {
    group_types: Vec<DataType>,
    acc_kinds: Vec<AccKind>,
    partial_schema: Arc<Schema>,
    output_schema: Arc<Schema>,
    ctx: ExecContext,
    batch_size: usize,
    active: Option<HashAggInMemoryRows>,
    active_stream: Option<Box<dyn PartitionStream>>,
    tasks: VecDeque<HashAggSpillTask>,
    done: bool,
}

impl fmt::Debug for HashAggStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashAggStream")
            .field("groups", &self.group_types.len())
            .field("aggs", &self.acc_kinds.len())
            .field("pending_tasks", &self.tasks.len())
            .field("done", &self.done)
            .finish()
    }
}

impl HashAggStream {
    fn cleanup(&mut self) {
        if let Some(mut mem) = self.active.take() {
            mem.keys.clear();
            mem.states.clear();
            mem.res.free();
            mem.unspillable_res.free();
        }
        self.active_stream = None;
        self.tasks.clear();
        self.done = true;
    }
}

impl PartitionStream for HashAggStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        loop {
            if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
                self.cleanup();
                rollback_res(res, before);
                return Err(QueryError::Cancelled);
            }
            if self.done {
                rollback_res(res, before);
                return Ok(None);
            }
            if let Some(stream) = self.active_stream.as_mut() {
                match stream.next_batch(cancel, res.as_deref_mut()) {
                    Ok(Some(b)) => return Ok(Some(b)),
                    Ok(None) => {
                        self.active_stream = None;
                        continue;
                    }
                    Err(err) => {
                        self.cleanup();
                        rollback_res(res, before);
                        return Err(err);
                    }
                }
            }
            if let Some(mem) = self.active.as_mut() {
                if mem.pos < mem.states.len() {
                    let end = (mem.pos + self.batch_size).min(mem.states.len());
                    let is_last = end == mem.states.len();
                    let mut chunk_keys = if self.group_types.is_empty() {
                        Vec::new()
                    } else {
                        Vec::with_capacity(end - mem.pos)
                    };
                    let mut chunk_states = Vec::with_capacity(end - mem.pos);
                    for i in mem.pos..end {
                        if !self.group_types.is_empty()
                            && let Some(k) = mem.keys[i].take()
                        {
                            chunk_keys.push(k);
                        }
                        if let Some(s) = mem.states[i].take() {
                            chunk_states.push(s);
                        }
                    }
                    mem.pos = end;

                    let (chunk_sp, chunk_unsp) = chunk_owned_bytes(&chunk_keys, &chunk_states);
                    let mut scratch = res
                        .is_none()
                        .then(|| self.ctx.pool.register("hash_agg_emit", false));
                    let built = build_output_batch_opt(
                        Arc::clone(&self.output_schema),
                        &self.group_types,
                        &self.acc_kinds,
                        &chunk_keys,
                        &chunk_states,
                        &self.ctx.eval,
                        res.as_deref_mut().or(scratch.as_mut()),
                    );
                    drop(scratch);
                    drop(chunk_keys);
                    drop(chunk_states);

                    if is_last {
                        mem.res.free();
                        mem.unspillable_res.free();
                        self.active = None;
                    } else {
                        mem.res.shrink(chunk_sp);
                        mem.unspillable_res.shrink(chunk_unsp);
                    }

                    let batch = match built {
                        Ok(b) => b,
                        Err(err) => {
                            self.cleanup();
                            rollback_res(res, before);
                            return Err(err);
                        }
                    };
                    if let Err(err) = reconcile_output(&mut res, before, batch.memory_bytes()) {
                        self.cleanup();
                        rollback_res(res, before);
                        return Err(err);
                    }
                    return Ok(Some(batch));
                }
                mem.res.free();
                mem.unspillable_res.free();
                self.active = None;
            }

            let Some(task) = self.tasks.pop_front() else {
                self.done = true;
                rollback_res(res, before);
                return Ok(None);
            };
            let layout = AggLayout {
                group_types: &self.group_types,
                acc_kinds: &self.acc_kinds,
                partial_schema: &self.partial_schema,
                output_schema: &self.output_schema,
            };
            match fold_spill_partition_or_repartition(
                &layout, &self.ctx, cancel, task.file, task.depth, None,
            ) {
                Ok(FoldPartitionResult::Empty) => {}
                Ok(FoldPartitionResult::Ready(mem)) => {
                    self.active = Some(mem);
                }
                Ok(FoldPartitionResult::Repartitioned(sub_tasks)) => {
                    for st in sub_tasks.into_iter().rev() {
                        self.tasks.push_front(st);
                    }
                }
                Ok(FoldPartitionResult::Stream(s)) => {
                    self.active_stream = Some(s);
                }
                Err(err) => {
                    self.cleanup();
                    rollback_res(res, before);
                    return Err(err);
                }
            }
        }
    }
}

fn write_global_distinct_slice(
    slot: &mut DistinctSlotSpill,
    slice: &[KeyAtom],
    frame_cap_bytes: usize,
    ctx: &ExecContext,
    scratch: &mut Reservation,
) -> Result<(), QueryError> {
    let n = slice.len();
    if n == 0 {
        return Ok(());
    }
    let scalars: Vec<ScalarValue> = slice
        .iter()
        .map(|a| a.to_scalar(&slot.distinct_type))
        .collect();
    let col = match build_column_from_scalars(&slot.distinct_type, &scalars, &ctx.eval, scratch) {
        Ok(c) => c,
        Err(QueryError::TooLarge) if n > 1 => {
            scratch.free();
            let half = n / 2;
            write_global_distinct_slice(slot, &slice[..half], frame_cap_bytes, ctx, scratch)?;
            return write_global_distinct_slice(
                slot,
                &slice[half..],
                frame_cap_bytes,
                ctx,
                scratch,
            );
        }
        Err(err) => {
            scratch.free();
            return Err(err);
        }
    };
    let batch = Batch::try_new_all(Arc::clone(&slot.row_schema), vec![col], n)?;
    if batch.memory_bytes() > frame_cap_bytes && n > 1 {
        drop(batch);
        scratch.free();
        let half = n / 2;
        write_global_distinct_slice(slot, &slice[..half], frame_cap_bytes, ctx, scratch)?;
        return write_global_distinct_slice(slot, &slice[half..], frame_cap_bytes, ctx, scratch);
    }
    slot.appender.append_batch(&batch, None)?;
    slot.spilled = true;
    drop(batch);
    scratch.free();
    Ok(())
}

enum DrainedDistinctSet {
    Atoms(FastHashSet<KeyAtom>),
    Fixed16(FastHashSet<[u8; 16]>),
    Utf8(FastHashSet<String>),
}

impl DrainedDistinctSet {
    fn take_from(state: &mut AccState) -> Option<Self> {
        match state {
            AccState::CountDistinct { set, heap_bytes } if !set.is_empty() => {
                *heap_bytes = 0;
                Some(Self::Atoms(std::mem::take(set)))
            }
            AccState::CountDistinctFixed16 { set } if !set.is_empty() => {
                Some(Self::Fixed16(std::mem::take(set)))
            }
            AccState::CountDistinctUtf8 { set, heap_bytes } if !set.is_empty() => {
                *heap_bytes = 0;
                Some(Self::Utf8(std::mem::take(set)))
            }
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Atoms(s) => s.len(),
            Self::Fixed16(s) => s.len(),
            Self::Utf8(s) => s.len(),
        }
    }

    fn into_key_atoms_chunks(
        self,
        max_rows: usize,
        mut emit: impl FnMut(&[KeyAtom]) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut chunk = Vec::with_capacity(max_rows.min(self.len()));
        match self {
            Self::Atoms(set) => {
                for atom in set {
                    chunk.push(atom);
                    if chunk.len() >= max_rows {
                        emit(&chunk)?;
                        chunk.clear();
                    }
                }
            }
            Self::Fixed16(set) => {
                for v in set {
                    chunk.push(KeyAtom::FixedBytes16(v));
                    if chunk.len() >= max_rows {
                        emit(&chunk)?;
                        chunk.clear();
                    }
                }
            }
            Self::Utf8(set) => {
                for s in set {
                    chunk.push(KeyAtom::Utf8(s));
                    if chunk.len() >= max_rows {
                        emit(&chunk)?;
                        chunk.clear();
                    }
                }
            }
        }
        if !chunk.is_empty() {
            emit(&chunk)?;
        }
        Ok(())
    }
}

fn write_grouped_drained_set(
    slot: &mut DistinctSlotSpill,
    group_types: &[DataType],
    gk: &[KeyAtom],
    ds: DrainedDistinctSet,
    frame_cap: usize,
    ctx: &ExecContext,
    scratch: &mut Reservation,
) -> Result<(), QueryError> {
    let max_rows = ctx.batch_size.clamp(1, 512);
    ds.into_key_atoms_chunks(max_rows, |chunk| {
        let pairs: Vec<(&[KeyAtom], &KeyAtom)> = chunk.iter().map(|v| (gk, v)).collect();
        write_grouped_distinct_slice(slot, group_types, &pairs, frame_cap, ctx, scratch)
    })
}

fn flush_distinct_slot_global(
    slot: &mut DistinctSlotSpill,
    state: &mut AccState,
    res: &mut Reservation,
    other_sp: usize,
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let Some(drained) = DrainedDistinctSet::take_from(state) else {
        return Ok(false);
    };
    if res.size() > other_sp {
        res.shrink(res.size() - other_sp);
    }
    let frame_cap = target_spill_frame_bytes(ctx);
    let max_rows = ctx.batch_size.clamp(1, 512);
    let mut scratch = ctx.pool.register("distinct_global_spill", false);
    drained.into_key_atoms_chunks(max_rows, |chunk| {
        write_global_distinct_slice(slot, chunk, frame_cap, ctx, &mut scratch)
    })?;
    slot.spilled = true;
    Ok(true)
}

fn flush_global_distinct_sets_inner(
    states: &mut [AccState],
    distinct_spills: &mut [Option<DistinctSlotSpill>],
    res: &mut Reservation,
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let mut any = false;
    for agg_idx in 0..states.len() {
        let Some(slot) = distinct_spills[agg_idx].as_mut() else {
            continue;
        };
        let other_sp: usize = states
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != agg_idx)
            .map(|(_, s)| s.spillable_heap_bytes())
            .sum();
        if flush_distinct_slot_global(slot, &mut states[agg_idx], res, other_sp, ctx)? {
            any = true;
        }
    }
    Ok(any)
}

fn spill_global_distinct_partial_list(
    slot: &mut DistinctSlotSpill,
    col: &Column,
    row: usize,
    ctx: &ExecContext,
) -> Result<(), QueryError> {
    let Some(lref) = eval::list_ref_at(col, row) else {
        return Ok(());
    };
    let n = list_ref_len(lref);
    if n == 0 {
        return Ok(());
    }
    let frame_cap = target_spill_frame_bytes(ctx);
    let max_rows = ctx.batch_size.clamp(1, 512);
    let mut chunk = Vec::with_capacity(max_rows.min(n));
    let mut scratch = ctx.pool.register("distinct_global_partial_spill", false);
    for i in 0..n {
        let elem = list_ref_elem(lref, i);
        if !elem.is_null() {
            chunk.push(elem_ref_to_key_atom(elem));
            if chunk.len() >= max_rows {
                write_global_distinct_slice(slot, &chunk, frame_cap, ctx, &mut scratch)?;
                chunk.clear();
            }
        }
    }
    if !chunk.is_empty() {
        write_global_distinct_slice(slot, &chunk, frame_cap, ctx, &mut scratch)?;
    }
    Ok(())
}

fn write_grouped_distinct_slice(
    slot: &mut DistinctSlotSpill,
    group_types: &[DataType],
    pairs: &[(&[KeyAtom], &KeyAtom)],
    frame_cap_bytes: usize,
    ctx: &ExecContext,
    scratch: &mut Reservation,
) -> Result<(), QueryError> {
    let n = pairs.len();
    if n == 0 {
        return Ok(());
    }
    let mut cols = Vec::with_capacity(group_types.len() + 1);
    for (g_idx, dt) in group_types.iter().enumerate() {
        let scalars: Vec<ScalarValue> = pairs
            .iter()
            .map(|(gk, _)| gk[g_idx].to_scalar(dt))
            .collect();
        match build_column_from_scalars(dt, &scalars, &ctx.eval, scratch) {
            Ok(c) => cols.push(c),
            Err(QueryError::TooLarge) if n > 1 => {
                scratch.free();
                let half = n / 2;
                write_grouped_distinct_slice(
                    slot,
                    group_types,
                    &pairs[..half],
                    frame_cap_bytes,
                    ctx,
                    scratch,
                )?;
                return write_grouped_distinct_slice(
                    slot,
                    group_types,
                    &pairs[half..],
                    frame_cap_bytes,
                    ctx,
                    scratch,
                );
            }
            Err(err) => {
                scratch.free();
                return Err(err);
            }
        }
    }
    let d_scalars: Vec<ScalarValue> = pairs
        .iter()
        .map(|(_, dv)| dv.to_scalar(&slot.distinct_type))
        .collect();
    match build_column_from_scalars(&slot.distinct_type, &d_scalars, &ctx.eval, scratch) {
        Ok(c) => cols.push(c),
        Err(QueryError::TooLarge) if n > 1 => {
            scratch.free();
            let half = n / 2;
            write_grouped_distinct_slice(
                slot,
                group_types,
                &pairs[..half],
                frame_cap_bytes,
                ctx,
                scratch,
            )?;
            return write_grouped_distinct_slice(
                slot,
                group_types,
                &pairs[half..],
                frame_cap_bytes,
                ctx,
                scratch,
            );
        }
        Err(err) => {
            scratch.free();
            return Err(err);
        }
    }
    let batch = Batch::try_new_all(Arc::clone(&slot.row_schema), cols, n)?;
    if batch.memory_bytes() > frame_cap_bytes && n > 1 {
        drop(batch);
        scratch.free();
        let half = n / 2;
        write_grouped_distinct_slice(
            slot,
            group_types,
            &pairs[..half],
            frame_cap_bytes,
            ctx,
            scratch,
        )?;
        return write_grouped_distinct_slice(
            slot,
            group_types,
            &pairs[half..],
            frame_cap_bytes,
            ctx,
            scratch,
        );
    }
    slot.appender.append_batch(&batch, None)?;
    slot.spilled = true;
    drop(batch);
    scratch.free();
    Ok(())
}

fn flush_distinct_slot_grouped(
    slot: &mut DistinctSlotSpill,
    table: &mut GroupTable,
    group_types: &[DataType],
    res: &mut Reservation,
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let mut drained_groups: Vec<(usize, DrainedDistinctSet)> = Vec::new();
    let mut freed = 0usize;
    for (gi, row_states) in table.states.iter_mut().enumerate() {
        let row_bytes = row_states[slot.agg_idx].spillable_heap_bytes();
        if let Some(ds) = DrainedDistinctSet::take_from(&mut row_states[slot.agg_idx]) {
            freed = freed.saturating_add(row_bytes);
            drained_groups.push((gi, ds));
        }
    }
    if drained_groups.is_empty() {
        return Ok(false);
    }
    table.spillable_bytes = table.spillable_bytes.saturating_sub(freed);
    if res.size() > table.spillable_bytes {
        res.shrink(res.size() - table.spillable_bytes);
    }

    let frame_cap = target_spill_frame_bytes(ctx);
    let mut scratch = ctx.pool.register("distinct_grouped_spill", false);
    for (gi, ds) in drained_groups {
        let gk = table.keys[gi].as_slice();
        write_grouped_drained_set(slot, group_types, gk, ds, frame_cap, ctx, &mut scratch)?;
    }
    slot.spilled = true;
    Ok(true)
}

fn flush_distinct_slots_grouped(
    distinct_spills: &mut [Option<DistinctSlotSpill>],
    only_already_spilled: bool,
    table: &mut GroupTable,
    group_types: &[DataType],
    res: &mut Reservation,
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let mut any = false;
    for slot_opt in distinct_spills.iter_mut() {
        let Some(slot) = slot_opt.as_mut() else {
            continue;
        };
        if only_already_spilled && !slot.has_spilled() {
            continue;
        }
        if flush_distinct_slot_grouped(slot, table, group_types, res, ctx)? {
            any = true;
        }
    }
    Ok(any)
}

fn flush_chunk_distinct_to_spills(
    distinct_spills: &mut [Option<DistinctSlotSpill>],
    group_types: &[DataType],
    chunk_keys: &[Vec<KeyAtom>],
    chunk_states: &mut [Vec<AccState>],
    ctx: &ExecContext,
) -> Result<bool, QueryError> {
    let mut any = false;
    let frame_cap = target_spill_frame_bytes(ctx);
    let mut scratch = ctx.pool.register("distinct_chunk_spill", false);
    for (agg_idx, slot_opt) in distinct_spills.iter_mut().enumerate() {
        let Some(slot) = slot_opt.as_mut() else {
            continue;
        };
        for (gi, row_states) in chunk_states.iter_mut().enumerate() {
            if let Some(ds) = DrainedDistinctSet::take_from(&mut row_states[agg_idx]) {
                let gk = chunk_keys[gi].as_slice();
                write_grouped_drained_set(slot, group_types, gk, ds, frame_cap, ctx, &mut scratch)?;
                slot.spilled = true;
                any = true;
            }
        }
    }
    Ok(any)
}

fn count_distinct_global_from_files(
    files: Vec<SpillFile>,
    row_schema: &Arc<Schema>,
    distinct_type: &DataType,
    ctx: &ExecContext,
) -> Result<i64, QueryError> {
    if files.is_empty() {
        return Ok(0);
    }
    let sort_key = SortKey {
        expr: Expr::Column {
            index: 0,
            name: "d_val".to_owned(),
            data_type: distinct_type.clone(),
        },
        descending: false,
        nulls_first: false,
    };
    let mut sort = ExternalSort::new(Arc::clone(row_schema), vec![sort_key], None, ctx.clone());
    let mut in_res = ctx.pool.register("distinct_global_sort_in", false);
    for file in files {
        let mut reader = file.open_reader(Arc::clone(row_schema))?;
        while let Some(b) = reader.next_batch(Some(&mut in_res))? {
            if ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            sort.consume(b, &mut in_res)?;
            in_res.free();
        }
    }
    drop(in_res);

    let mut stream = sort.into_stream()?;
    let mut out_res = ctx.pool.register("distinct_global_sort_out", false);
    let mut last: Option<KeyAtom> = None;
    let mut count = 0i64;
    while let Some(b) = stream.next_batch(&ctx.eval.cancel, Some(&mut out_res))? {
        let Some(col) = b.column(0) else {
            return Err(QueryError::internal(
                "missing d_val column in distinct count stream",
            ));
        };
        for row in 0..b.num_rows() {
            if (row & CANCEL_CHECK_MASK) == 0 && ctx.eval.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            let atom = read_key_atom(col, row);
            if !matches!(atom, KeyAtom::Null) && last.as_ref() != Some(&atom) {
                count = count
                    .checked_add(1)
                    .ok_or_else(|| QueryError::failed("count distinct overflow"))?;
                last = Some(atom);
            }
        }
        drop(b);
        out_res.free();
    }
    Ok(count)
}

fn pending_group_entry_bytes(gk: &[KeyAtom]) -> usize {
    size_of::<(Vec<KeyAtom>, i64)>()
        + gk.len().saturating_mul(size_of::<KeyAtom>())
        + gk.iter().map(KeyAtom::heap_bytes).sum::<usize>()
}

struct DistinctCountPerGroupStream {
    sorted: Box<dyn PartitionStream>,
    group_types: Vec<DataType>,
    out_schema: Arc<Schema>,
    ctx: ExecContext,
    cur_group: Option<Vec<KeyAtom>>,
    cur_last_val: Option<KeyAtom>,
    cur_count: i64,
    pending: VecDeque<(Vec<KeyAtom>, i64)>,
    pending_bytes: usize,
    pending_res: Reservation,
    sorted_eof: bool,
    done: bool,
}

impl DistinctCountPerGroupStream {
    fn new(
        sorted: Box<dyn PartitionStream>,
        row_schema: &Arc<Schema>,
        group_types: Vec<DataType>,
        ctx: &ExecContext,
    ) -> Result<Self, QueryError> {
        let mut fields = Vec::with_capacity(group_types.len() + 1);
        for (i, dt) in group_types.iter().enumerate() {
            let nullable = row_schema.fields().get(i).is_none_or(|f| f.nullable);
            fields.push(Field::new(format!("g_{i}"), dt.clone(), nullable));
        }
        fields.push(Field::new("count", DataType::I64, false));
        let out_schema = Arc::new(Schema::try_new(fields)?);
        let pending_res = ctx.pool.register("distinct_per_group_pending", false);
        Ok(Self {
            sorted,
            group_types,
            out_schema,
            ctx: ctx.clone(),
            cur_group: None,
            cur_last_val: None,
            cur_count: 0,
            pending: VecDeque::new(),
            pending_bytes: 0,
            pending_res,
            sorted_eof: false,
            done: false,
        })
    }

    fn emit_pending(
        &mut self,
        res: Option<&mut Reservation>,
        before: usize,
    ) -> Result<Option<Batch>, QueryError> {
        let batch_limit = self.ctx.batch_size.max(1);
        let frame_cap = target_spill_frame_bytes(&self.ctx);
        let max_take = self.pending.len().min(batch_limit);
        if max_take == 0 {
            rollback_res(res, before);
            return Ok(None);
        }
        let mut keys = Vec::with_capacity(max_take);
        let mut counts = Vec::with_capacity(max_take);
        let mut emitted_bytes = 0usize;
        for _ in 0..max_take {
            if !keys.is_empty() && emitted_bytes >= frame_cap {
                break;
            }
            if let Some((gk, c)) = self.pending.pop_front() {
                let eb = pending_group_entry_bytes(&gk);
                self.pending_bytes = self.pending_bytes.saturating_sub(eb);
                emitted_bytes = emitted_bytes.saturating_add(eb);
                keys.push(gk);
                counts.push(c);
            }
        }
        self.pending_res.shrink(emitted_bytes);
        let take_n = keys.len();
        let mut r = res;
        let mut scratch = r
            .is_none()
            .then(|| self.ctx.pool.register("distinct_per_group_out", false));
        let target_res = r.as_deref_mut().or(scratch.as_mut());
        let mut cols = Vec::with_capacity(self.group_types.len() + 1);
        if let Some(target) = target_res {
            for (g_idx, dt) in self.group_types.iter().enumerate() {
                let scalars: Vec<ScalarValue> =
                    keys.iter().map(|k| k[g_idx].to_scalar(dt)).collect();
                cols.push(build_column_from_scalars(
                    dt,
                    &scalars,
                    &self.ctx.eval,
                    target,
                )?);
            }
        } else {
            return Err(QueryError::internal("missing reservation target"));
        }
        cols.push(Column::Flat(FlatColumn::try_new(
            FlatData::I64(counts),
            None,
        )?));
        drop(scratch);
        let batch = Batch::try_new_all(Arc::clone(&self.out_schema), cols, take_n)?;
        reconcile_output(&mut r, before, batch.memory_bytes())?;
        Ok(Some(batch))
    }
}

impl PartitionStream for DistinctCountPerGroupStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        let batch_limit = self.ctx.batch_size.max(1);
        let frame_cap = target_spill_frame_bytes(&self.ctx);
        loop {
            if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
                self.done = true;
                self.pending.clear();
                self.pending_bytes = 0;
                self.pending_res.free();
                rollback_res(res, before);
                return Err(QueryError::Cancelled);
            }
            if self.pending.len() >= batch_limit
                || self.pending_bytes >= frame_cap
                || (self.sorted_eof && !self.pending.is_empty())
            {
                return self.emit_pending(res, before);
            }
            if self.done || self.sorted_eof {
                self.done = true;
                rollback_res(res, before);
                return Ok(None);
            }

            let mut in_res = self.ctx.pool.register("distinct_per_group_in", false);
            match self.sorted.next_batch(cancel, Some(&mut in_res))? {
                Some(b) => {
                    let k = self.group_types.len();
                    let cols = b.columns();
                    for row in 0..b.num_rows() {
                        let gk: Vec<KeyAtom> =
                            (0..k).map(|i| read_key_atom(&cols[i], row)).collect();
                        let dv = read_key_atom(&cols[k], row);
                        if self.cur_group.as_ref() != Some(&gk) {
                            if let Some(prev) = self.cur_group.take() {
                                let eb = pending_group_entry_bytes(&prev);
                                self.pending_res.try_grow(eb)?;
                                self.pending_bytes = self.pending_bytes.saturating_add(eb);
                                self.pending.push_back((prev, self.cur_count));
                            }
                            self.cur_group = Some(gk);
                            self.cur_last_val = None;
                            self.cur_count = 0;
                        }
                        if !matches!(dv, KeyAtom::Null) && self.cur_last_val.as_ref() != Some(&dv) {
                            self.cur_count = self
                                .cur_count
                                .checked_add(1)
                                .ok_or_else(|| QueryError::failed("count distinct overflow"))?;
                            self.cur_last_val = Some(dv);
                        }
                    }
                    drop(b);
                    in_res.free();
                }
                None => {
                    in_res.free();
                    if let Some(prev) = self.cur_group.take() {
                        let eb = pending_group_entry_bytes(&prev);
                        self.pending_res.try_grow(eb)?;
                        self.pending_bytes = self.pending_bytes.saturating_add(eb);
                        self.pending.push_back((prev, self.cur_count));
                    }
                    self.sorted_eof = true;
                }
            }
        }
    }
}

struct RightCursor {
    agg_idx: usize,
    stream: Box<dyn PartitionStream>,
    batch: Option<Batch>,
    pos: usize,
    res: Reservation,
    exhausted: bool,
}

impl RightCursor {
    fn count_for_group(
        &mut self,
        left_cols: &[Arc<Column>],
        left_row: usize,
        num_group_cols: usize,
        group_sort_keys: &[SortKey],
        cancel: &CancelToken,
    ) -> Result<i64, QueryError> {
        loop {
            if self.exhausted {
                return Ok(0);
            }
            let need_next = match &self.batch {
                None => true,
                Some(b) => self.pos >= b.num_rows(),
            };
            if need_next {
                self.batch = None;
                self.pos = 0;
                self.res.free();
                match self.stream.next_batch(cancel, Some(&mut self.res))? {
                    Some(b) => {
                        if b.is_empty() {
                            continue;
                        }
                        self.batch = Some(b);
                    }
                    None => {
                        self.exhausted = true;
                        return Ok(0);
                    }
                }
            }
            let Some(rb) = self.batch.as_ref() else {
                self.exhausted = true;
                return Ok(0);
            };
            let right_cols = rb.columns();
            let ord = compare_rows_across_borrowed(
                &left_cols[..num_group_cols],
                left_row,
                &right_cols[..num_group_cols],
                self.pos,
                group_sort_keys,
            );
            match ord {
                Ordering::Greater => {
                    self.pos += 1;
                }
                Ordering::Equal => {
                    let c = read_i64(&right_cols[num_group_cols], self.pos).unwrap_or(0);
                    return Ok(c);
                }
                Ordering::Less => return Ok(0),
            }
        }
    }
}

struct DistinctLeftOuterJoinStream {
    output_schema: Arc<Schema>,
    group_types: Vec<DataType>,
    group_sort_keys: Vec<SortKey>,
    left_stream: Box<dyn PartitionStream>,
    right_cursors: Vec<RightCursor>,
    ctx: ExecContext,
    done: bool,
}

impl DistinctLeftOuterJoinStream {
    fn new(
        output_schema: Arc<Schema>,
        group_types: Vec<DataType>,
        group_sort_keys: Vec<SortKey>,
        left_stream: Box<dyn PartitionStream>,
        right_streams: Vec<(usize, Box<dyn PartitionStream>)>,
        ctx: ExecContext,
    ) -> Self {
        let right_cursors = right_streams
            .into_iter()
            .map(|(agg_idx, stream)| RightCursor {
                agg_idx,
                stream,
                batch: None,
                pos: 0,
                res: ctx.pool.register("distinct_join_right", false),
                exhausted: false,
            })
            .collect();
        Self {
            output_schema,
            group_types,
            group_sort_keys,
            left_stream,
            right_cursors,
            ctx,
            done: false,
        }
    }
}

impl PartitionStream for DistinctLeftOuterJoinStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        if self.done {
            rollback_res(res, before);
            return Ok(None);
        }
        loop {
            if cancel.is_cancelled() || self.ctx.eval.cancel.is_cancelled() {
                self.done = true;
                rollback_res(res.as_deref_mut(), before);
                return Err(QueryError::Cancelled);
            }
            let left_batch = match self.left_stream.next_batch(cancel, res.as_deref_mut()) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    self.done = true;
                    for rc in &mut self.right_cursors {
                        rc.batch = None;
                        rc.res.free();
                    }
                    rollback_res(res.as_deref_mut(), before);
                    return Ok(None);
                }
                Err(err) => {
                    rollback_res(res, before);
                    return Err(err);
                }
            };
            if left_batch.is_empty() {
                drop(left_batch);
                rollback_res(res.as_deref_mut(), before);
                continue;
            }

            let built = (|| -> Result<Batch, QueryError> {
                let num_group_cols = self.group_types.len();
                let raw_len = left_batch.raw_len();
                let left_cols = left_batch.columns();
                let mut new_counts: Vec<Vec<i64>> = self
                    .right_cursors
                    .iter()
                    .map(|_| vec![0i64; raw_len])
                    .collect();

                let active_rows: Vec<usize> = match left_batch.selection() {
                    Selection::All => (0..raw_len).collect(),
                    Selection::Mask(mask) => (0..raw_len).filter(|&r| mask.get(r)).collect(),
                    Selection::Indices(idx) => idx.iter().map(|&i| i as usize).collect(),
                };
                for row in active_rows {
                    for (j, rc) in self.right_cursors.iter_mut().enumerate() {
                        new_counts[j][row] = rc.count_for_group(
                            left_cols,
                            row,
                            num_group_cols,
                            &self.group_sort_keys,
                            cancel,
                        )?;
                    }
                }

                let mut out_cols: Vec<Arc<Column>> = left_cols.to_vec();
                for (j, rc) in self.right_cursors.iter().enumerate() {
                    let counts = std::mem::take(&mut new_counts[j]);
                    let col = Column::Flat(FlatColumn::try_new(FlatData::I64(counts), None)?);
                    out_cols[num_group_cols + rc.agg_idx] = Arc::new(col);
                }
                let sel = left_batch.selection().clone();
                drop(left_batch);
                Ok(Batch::try_new_shared(
                    Arc::clone(&self.output_schema),
                    out_cols,
                    raw_len,
                    sel,
                )?)
            })();

            match built {
                Ok(out_batch) => {
                    reconcile_output(&mut res, before, out_batch.memory_bytes())?;
                    return Ok(Some(out_batch));
                }
                Err(err) => {
                    rollback_res(res, before);
                    return Err(err);
                }
            }
        }
    }
}

fn rollback_res(res: Option<&mut Reservation>, before: usize) {
    if let Some(r) = res {
        let cur = r.size();
        if cur > before {
            r.shrink(cur - before);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{BatchSource, ExecMetrics, SpillManager, WorkerPool};
    use crate::ir::BinaryOp;
    use cetra_column::{BinaryData, CancelToken, FlatColumn, FlatData, GlobalPool, Utf8Data};

    fn test_ctx(cap: usize) -> (ExecContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(cap),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                dir.path().to_path_buf(),
                16 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 128,
            target_partitions: 2,
            metrics: ExecMetrics::new(),
        };
        (ctx, dir)
    }

    fn col_ref(index: usize, name: &str, data_type: DataType) -> Expr {
        Expr::Column {
            index,
            name: name.to_owned(),
            data_type,
        }
    }

    #[test]
    fn ddsketch_accuracy_and_merge_within_one_percent() {
        let mut empty = DdSketch::new();
        assert_eq!(empty.count(), 0);
        assert_eq!(empty.quantile(0.5).unwrap(), None);
        assert!(empty.quantile(-0.01).is_err());
        assert!(empty.quantile(1.01).is_err());
        assert!(empty.quantile(f64::NAN).is_err());
        assert!(empty.quantile(f64::INFINITY).is_err());

        empty.add(f64::NAN);
        empty.add(f64::INFINITY);
        empty.add(f64::NEG_INFINITY);
        assert_eq!(empty.count(), 0);

        // Positive + zero + negative finite values across 2 sketches, merged and round-tripped.
        let mut s1 = DdSketch::new();
        let mut s2 = DdSketch::new();
        let mut all_vals = Vec::with_capacity(10_001);

        for i in 0..5000 {
            let v = (i as f64 - 2000.0) * 1.25;
            s1.add(v);
            all_vals.push(if v == 0.0 { 0.0 } else { v });
        }
        s1.add(-0.0);
        all_vals.push(0.0);
        for i in 5000..10_000 {
            let v = (i as f64 - 2000.0) * 1.25;
            s2.add(v);
            all_vals.push(v);
        }

        // Round-trip binary serialization before merging.
        let bytes1 = s1.to_bytes();
        let bytes2 = s2.to_bytes();
        let mut merged = DdSketch::from_bytes(&bytes1).unwrap();
        let decoded2 = DdSketch::from_bytes(&bytes2).unwrap();
        merged.merge(&decoded2);

        assert_eq!(merged.count(), 10_001);
        all_vals.sort_by(|a, b| a.total_cmp(b));

        for p in [0.0, 0.25, 0.5, 0.9, 0.95, 0.99, 1.0] {
            let est = merged.quantile(p).unwrap().unwrap();
            let idx = (p * (all_vals.len() - 1) as f64).round() as usize;
            let truth = all_vals[idx];
            let rel_err = if truth.abs() < 1e-9 {
                est.abs()
            } else {
                (est - truth).abs() / truth.abs()
            };
            assert!(
                rel_err <= 0.01,
                "p={p}: est={est}, truth={truth}, rel_err={rel_err}"
            );
        }

        // High-dynamic-range input exceeding max_buckets=2048 collapses lowest buckets cleanly.
        let mut wide = DdSketch::new();
        for exp in -1500..1500 {
            let v = 1.02f64.powi(exp);
            if v.is_finite() {
                wide.add(v);
            }
        }
        assert!(wide.bucket_count() <= DDSKETCH_MAX_BUCKETS);
        let p99 = wide.quantile(0.99).unwrap().unwrap();
        assert!(p99.is_finite() && p99 > 0.0);

        // Corrupt bytes rejected cleanly.
        assert!(DdSketch::from_bytes(&[1, 2, 3]).is_err());
        let mut bad_ver = bytes1;
        bad_ver[0] = 99;
        assert!(DdSketch::from_bytes(&bad_ver).is_err());
    }

    #[test]
    fn ddsketch_cached_ln_gamma_bit_exact_parity() {
        let direct_lg = gamma().ln();
        assert_eq!(ln_gamma().to_bits(), direct_lg.to_bits());

        let samples = [
            -1e12, -42.5, -1.0, -1e-6, -0.0, 0.0, 1e-6, 0.123, 1.0, 42.5, 1e12,
        ];
        let mut sketch = DdSketch::new();
        let mut expected_pos: Vec<(i32, u64)> = Vec::new();
        let mut expected_neg: Vec<(i32, u64)> = Vec::new();
        for &v in &samples {
            sketch.add(v);
            if v > 0.0 {
                let k = (v.ln() / direct_lg).floor() as i32;
                insert_bucket(&mut expected_pos, k, 1);
            } else if v < 0.0 {
                let k = ((-v).ln() / direct_lg).floor() as i32;
                insert_bucket(&mut expected_neg, k, 1);
            }
        }
        assert_eq!(sketch.pos_buckets(), expected_pos);
        assert_eq!(sketch.neg_buckets(), expected_neg);
        assert_eq!(sketch.zero_count, 2);

        let g = gamma();
        let factor = (2.0 * g) / (g + 1.0);
        let q50 = sketch.quantile(0.5).unwrap().unwrap();
        let q95 = sketch.quantile(0.95).unwrap().unwrap();
        let expected_q95 = ((f64::from(expected_pos.last().unwrap().0) * direct_lg).exp() * factor)
            .clamp(-1e12, 1e12);
        assert_eq!(q50.to_bits(), 0.0f64.to_bits());
        assert_eq!(q95.to_bits(), expected_q95.to_bits());
    }

    #[test]
    fn ddsketch_hybrid_dense_and_sparse_wide_range_accuracy_and_bounds() {
        // 1ms..10s latencies stay in Dense with bounded heap bytes.
        let mut lat_sk = DdSketch::new();
        for i in 0..=1000 {
            let v = 0.001 + (i as f64) * (9.999 / 1000.0);
            lat_sk.add(v);
        }
        assert!(matches!(lat_sk.pos, BucketStore::Dense { .. }));
        assert!(lat_sk.heap_bytes() <= MAX_DDSKETCH_HEAP_BYTES);

        // Wide-range positive values promote cleanly to Sparse, keeping all 5 buckets exact.
        let mut wide_sk = DdSketch::new();
        for v in [1e-200, 1e-9, 1.0, 1e9, 1e200] {
            wide_sk.add(v);
        }
        assert!(matches!(wide_sk.pos, BucketStore::Sparse(_)));
        assert_eq!(wide_sk.bucket_count(), 5);
        let p50 = wide_sk.quantile(0.5).unwrap().unwrap();
        assert!((p50 - 1.0).abs() / 1.0 <= 0.01, "p50={p50}");

        // Wide-range negative values also promote cleanly to Sparse and round-trip via bytes.
        let mut combined = wide_sk.clone();
        for v in [-1e9, -1e3, -1.0, -1e-3, -1e-9] {
            combined.add(v);
        }
        assert!(matches!(combined.neg, BucketStore::Sparse(_)));
        let roundtrip = DdSketch::from_bytes(&combined.to_bytes()).unwrap();
        assert_eq!(roundtrip, combined);

        // Dense + Dense (within 2048 span, including downward overlap) stays Dense.
        let mut d1 = DdSketch::new();
        let mut d2 = DdSketch::new();
        d1.add(10.0);
        d1.add(20.0);
        d2.add(5.0);
        d2.add(15.0);
        let mut d_merged = d1.clone();
        d_merged.merge(&d2);
        assert!(matches!(d_merged.pos, BucketStore::Dense { .. }));
        assert_eq!(d_merged.count(), 4);

        // Dense + Dense (wide span > 2048) promotes to Sparse.
        let mut d_far = DdSketch::new();
        d_far.add(1e30);
        let mut d_wide = d1.clone();
        d_wide.merge(&d_far);
        assert!(matches!(d_wide.pos, BucketStore::Sparse(_)));
        assert_eq!(d_wide.count(), 3);

        // Dense + Sparse and Sparse + Dense.
        let mut ds = d1.clone();
        ds.merge(&wide_sk);
        let mut sd = wide_sk.clone();
        sd.merge(&d1);
        assert_eq!(ds, sd);
        assert!(ds.heap_bytes() <= MAX_DDSKETCH_HEAP_BYTES);

        // Sparse + Sparse: two full 2048-bucket wide-range sketches with non-empty `neg`
        // (both disjoint keys and identical keys) must stay <= MAX_DDSKETCH_HEAP_BYTES.
        let lg = ln_gamma();
        let val_for_key = |k: i32| -> f64 { ((k as f64 + 0.5) * lg).exp() };

        let mut sp_a = DdSketch::new();
        let mut sp_b = DdSketch::new();
        for i in 0..1024 {
            sp_a.add(val_for_key(i * 10));
            sp_a.add(-val_for_key(i * 10));
            sp_b.add(val_for_key(i * 10 + 5));
            sp_b.add(-val_for_key(i * 10 + 5));
        }
        assert!(matches!(sp_a.pos, BucketStore::Sparse(_)));
        assert!(matches!(sp_a.neg, BucketStore::Sparse(_)));
        assert_eq!(sp_a.bucket_count(), DDSKETCH_MAX_BUCKETS);
        assert_eq!(sp_b.bucket_count(), DDSKETCH_MAX_BUCKETS);

        let mut sp_disjoint = sp_a.clone();
        sp_disjoint.merge(&sp_b);
        assert!(sp_disjoint.bucket_count() <= DDSKETCH_MAX_BUCKETS);
        assert!(
            sp_disjoint.heap_bytes() <= MAX_DDSKETCH_HEAP_BYTES,
            "disjoint sparse merge heap {} > {}",
            sp_disjoint.heap_bytes(),
            MAX_DDSKETCH_HEAP_BYTES
        );

        let mut sp_identical = sp_a.clone();
        sp_identical.merge(&sp_a);
        assert_eq!(sp_identical.bucket_count(), DDSKETCH_MAX_BUCKETS);
        assert!(
            sp_identical.heap_bytes() <= MAX_DDSKETCH_HEAP_BYTES,
            "identical sparse merge heap {} > {}",
            sp_identical.heap_bytes(),
            MAX_DDSKETCH_HEAP_BYTES
        );
    }

    #[test]
    fn ddsketch_dense_collapse_skips_zero_holes_and_preserves_invariants() {
        let lg = ln_gamma();
        let val_for_key = |k: i32| -> f64 { ((k as f64 + 0.5) * lg).exp() };

        // 1. Direct Dense collapse skips multi-slot zero holes on both ends and keeps invariants.
        let mut store = BucketStore::Empty;
        for k in [0, 500, 1000, 1500, 2000] {
            store.add(k, 1);
        }
        store.collapse_smallest_key();
        assert!(matches!(
            &store,
            BucketStore::Dense {
                offset: 500,
                counts,
                non_zero: 4
            } if counts[0] == 2 && counts[counts.len() - 1] == 1 && counts.len() == 1501
        ));
        store.collapse_largest_key();
        assert!(matches!(
            &store,
            BucketStore::Dense {
                offset: 500,
                counts,
                non_zero: 3
            } if counts[0] == 2 && counts[counts.len() - 1] == 2 && counts.len() == 1001
        ));

        // 2. Sparse keys in pos + 2045 negative keys trigger collapse_if_needed() cleanly.
        let mut sk = DdSketch::new();
        for k in [0, 500, 1000, 1500, 2000] {
            sk.add(val_for_key(k));
        }
        for k in 0..2045 {
            sk.add(-val_for_key(k));
        }
        assert!(sk.bucket_count() <= DDSKETCH_MAX_BUCKETS);
        assert_eq!(sk.count(), 2050);

        // 3. add_returning_delta hitting a zero hole when non_zero == DDSKETCH_MAX_BUCKETS
        // must NOT skip collapse_if_needed().
        let mut hole_sk = DdSketch::new();
        hole_sk.add(val_for_key(0));
        for k in 2..2048 {
            hole_sk.add(val_for_key(k));
        }
        hole_sk.add(-val_for_key(0));
        assert_eq!(hole_sk.bucket_count(), DDSKETCH_MAX_BUCKETS);
        assert!(matches!(
            &hole_sk.pos,
            BucketStore::Dense { counts, non_zero: 2047, .. } if counts[1] == 0
        ));

        let delta = hole_sk.add_returning_delta(val_for_key(1));
        let _ = delta;
        assert!(hole_sk.bucket_count() <= DDSKETCH_MAX_BUCKETS);
        assert_eq!(hole_sk.count(), 2049);
        match &hole_sk.pos {
            BucketStore::Dense {
                offset,
                counts,
                non_zero,
            } => {
                assert_eq!(*offset, 1);
                assert_eq!(*non_zero, 2047);
                assert!(counts[0] > 0 && counts[counts.len() - 1] > 0);
                assert_eq!(counts.iter().filter(|&&c| c > 0).count(), *non_zero);
            }
            other => panic!("expected Dense pos store, got {:?}", other.non_zero()),
        }
    }

    #[test]
    fn ddsketch_from_bytes_extreme_keys_and_zero_count_no_panic() {
        let craft = |pos: &[(i32, u64)]| -> Vec<u8> {
            let mut buf = Vec::new();
            buf.push(DDSKETCH_MAGIC_VERSION);
            buf.extend_from_slice(&0u64.to_le_bytes()); // zero_count
            buf.extend_from_slice(&1.0f64.to_le_bytes()); // min
            buf.extend_from_slice(&100.0f64.to_le_bytes()); // max
            buf.extend_from_slice(&(pos.len() as u32).to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes()); // neg_len
            for &(k, cnt) in pos {
                buf.extend_from_slice(&k.to_le_bytes());
                buf.extend_from_slice(&cnt.to_le_bytes());
            }
            buf
        };

        // Extreme span [i32::MIN, i32::MAX] with u64::MAX counts decodes to Sparse without overflow.
        let extreme_bytes = craft(&[(i32::MIN, u64::MAX), (i32::MAX, u64::MAX)]);
        let extreme = DdSketch::from_bytes(&extreme_bytes).unwrap();
        assert!(matches!(extreme.pos, BucketStore::Sparse(_)));
        assert_eq!(extreme.count(), u64::MAX);
        assert!(extreme.quantile(0.5).unwrap().is_some());
        assert_eq!(DdSketch::from_bytes(&extreme.to_bytes()).unwrap(), extreme);

        // Boundary Dense spans near i32::MIN and i32::MAX decode without overflow.
        let min_dense = DdSketch::from_bytes(&craft(&[(i32::MIN, 1), (i32::MIN + 5, 2)])).unwrap();
        assert!(matches!(min_dense.pos, BucketStore::Dense { .. }));
        let max_dense = DdSketch::from_bytes(&craft(&[(i32::MAX - 5, 2), (i32::MAX, 1)])).unwrap();
        assert!(matches!(max_dense.pos, BucketStore::Dense { .. }));

        // Zero bucket count rejected cleanly.
        let zero_cnt = craft(&[(0, 0)]);
        assert!(DdSketch::from_bytes(&zero_cnt).is_err());
    }

    #[test]
    fn ddsketch_add_returning_delta_matches_heap_bytes() {
        let mut sk = DdSketch::new();
        let mut tracked: isize = 0;

        // Edge inputs: NaN, +/-Inf, +/-0.0.
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.0] {
            tracked += sk.add_returning_delta(v);
            assert_eq!(tracked as usize, sk.heap_bytes());
        }

        let lg = ln_gamma();
        let val_for_key = |k: i32| -> f64 { ((k as f64 + 0.5) * lg).exp() };

        // 10k inserts: Dense hits, upward growth, downward in-place & reallocating prepends,
        // Dense -> Sparse promotion, and collapse across pos and neg.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for i in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let v = match i {
                0..=999 => val_for_key(100 + (i % 50)),
                1000..=1999 => val_for_key(100 - ((i - 1000) % 90)),
                2000..=2999 => val_for_key(200 + (i - 2000)),
                3000..=3999 => -val_for_key(500 - ((i - 3000) % 400)),
                4000..=6999 => val_for_key(((state % 10_000) as i32) - 5_000),
                _ => {
                    let sign = if (state & 1) == 0 { 1.0 } else { -1.0 };
                    sign * val_for_key(((state % 100_000) as i32) - 50_000)
                }
            };
            tracked += sk.add_returning_delta(v);
            assert_eq!(
                tracked as usize,
                sk.heap_bytes(),
                "mismatch at iter {i}: tracked={tracked}, actual={}",
                sk.heap_bytes()
            );
            assert!(sk.heap_bytes() <= MAX_DDSKETCH_HEAP_BYTES);
            assert!(sk.bucket_count() <= DDSKETCH_MAX_BUCKETS);
        }
    }

    #[test]
    fn all_aggregates_filter_where_decimal_cost_and_sessions() {
        let (ctx, _dir) = test_ctx(8 * 1024 * 1024);

        // Schema representing trace rows for sessions & general aggregates.
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new("start_time", DataType::TimestampNs { utc: true }, false),
            Field::new("trace_id", DataType::FixedBytes16, false),
            Field::new("user_id", DataType::Utf8, true),
            Field::new("tokens", DataType::I64, true),
            Field::new("cost", DataType::F64, true),
            Field::new("flag", DataType::Bool, true),
            Field::new("tags", DataType::List(Box::new(DataType::Utf8)), true),
            Field::new(
                "dec",
                DataType::Decimal128 {
                    precision: 10,
                    scale: 2,
                },
                true,
            ),
        ])
        .unwrap();

        // Build 2 batches so `execute_hash_agg` exercises 2 parallel partitions + combine.
        let tags_col_1 = Column::Flat(
            FlatColumn::try_new(
                FlatData::List {
                    item_type: DataType::Utf8,
                    offsets: vec![0, 2, 2, 4],
                    values: Box::new(Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(
                                Utf8Data::try_from_slices(["prod", "eval", "alpha", "prod"])
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    )),
                },
                Some(Bitmap::from_bools(&[true, false, true])),
            )
            .unwrap(),
        );
        let b1 = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["s1", "s2", "s1"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: vec![300, 100, 100],
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                            [3; 16], [1; 16], [2; 16],
                        ])),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(["u_later", "", "u_tie_2"]).unwrap(),
                        ),
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::I64(vec![10, 0, 20]),
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::F64(vec![0.1, 99.0, 0.2]),
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Bool(Bitmap::from_bools(&[true, false, false])),
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
                tags_col_1,
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Decimal128 {
                            values: vec![100, 0, 200],
                            precision: 10,
                            scale: 2,
                        },
                        Some(Bitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
            ],
            3,
        )
        .unwrap();

        // Batch 2: s1 gets earlier tie trace_id=[1;16] -> "u_first", s2 gets empty tags `[]`,
        // plus a NaN cost row in s2 that is excluded by `FILTER (WHERE tokens > 0)`.
        let tags_col_2 = Column::Flat(
            FlatColumn::try_new(
                FlatData::List {
                    item_type: DataType::Utf8,
                    offsets: vec![0, 1, 1],
                    values: Box::new(Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(["zeta"]).unwrap()),
                            None,
                        )
                        .unwrap(),
                    )),
                },
                None,
            )
            .unwrap(),
        );
        let b2 = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["s1", "s2"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: vec![100, 200],
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                            [1; 16], [2; 16],
                        ])),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["u_first", ""]).unwrap()),
                        Some(Bitmap::from_bools(&[true, false])),
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10, 0]), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vec![0.3, f64::NAN]), None).unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&[true, false])), None)
                        .unwrap(),
                ),
                tags_col_2,
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Decimal128 {
                            values: vec![300, 0],
                            precision: 10,
                            scale: 2,
                        },
                        Some(Bitmap::from_bools(&[true, false])),
                    )
                    .unwrap(),
                ),
            ],
            2,
        )
        .unwrap();

        let filter_tok_pos = Expr::Binary {
            left: Box::new(col_ref(4, "tokens", DataType::I64)),
            op: BinaryOp::Gt,
            right: Box::new(Expr::Literal(ScalarValue::I64(0))),
            data_type: DataType::Bool,
        };

        let agg_spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt_all".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "cnt_pos".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "cd_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "sum_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(5, "cost", DataType::F64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "sum_cost".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "avg_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(
                        8,
                        "dec",
                        DataType::Decimal128 {
                            precision: 10,
                            scale: 2,
                        },
                    )),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "avg_dec".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Min(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "min_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Max(col_ref(4, "tokens", DataType::I64)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "max_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::BoolOr(col_ref(6, "flag", DataType::Bool)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "b_or".to_owned(),
                },
                AggExpr {
                    func: AggFunc::BoolAnd(col_ref(6, "flag", DataType::Bool)),
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "b_and".to_owned(),
                },
                AggExpr {
                    func: AggFunc::PercentileCont {
                        expr: col_ref(4, "tokens", DataType::I64),
                        quantile: 0.5,
                    },
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "p50_exact".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(4, "tokens", DataType::I64),
                        quantile: 0.5,
                    },
                    filter: Some(filter_tok_pos.clone()),
                    output_name: "p50_approx".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ArrayAgg {
                        expr: col_ref(4, "tokens", DataType::I64),
                        distinct: true,
                    },
                    filter: Some(filter_tok_pos),
                    output_name: "arr_tok".to_owned(),
                },
                AggExpr {
                    func: AggFunc::FirstNonNullByOrder {
                        value: col_ref(3, "user_id", DataType::Utf8),
                        order_by: vec![
                            SortKey {
                                expr: col_ref(1, "start_time", DataType::TimestampNs { utc: true }),
                                descending: false,
                                nulls_first: true,
                            },
                            SortKey {
                                expr: col_ref(2, "trace_id", DataType::FixedBytes16),
                                descending: false,
                                nulls_first: true,
                            },
                        ],
                    },
                    filter: None,
                    output_name: "first_user".to_owned(),
                },
                AggExpr {
                    func: AggFunc::TagUnion(col_ref(
                        7,
                        "tags",
                        DataType::List(Box::new(DataType::Utf8)),
                    )),
                    filter: None,
                    output_name: "tags_union".to_owned(),
                },
            ],
        };

        let src = BatchSource::new(Arc::clone(&schema), vec![b1, b2.clone()]).unwrap();
        let out_batches = execute_hash_agg(&src, &ScanSpec::default(), agg_spec, &ctx).unwrap();

        let mut rows_by_grp = std::collections::HashMap::new();
        for b in &out_batches {
            for r in 0..b.num_rows() {
                let g = match b.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Utf8(s) => s,
                    other => panic!("unexpected grp {other:?}"),
                };
                let vals: Vec<ScalarValue> = (1..b.columns().len())
                    .map(|c| b.column(c).unwrap().get_scalar(r).unwrap())
                    .collect();
                rows_by_grp.insert(g, vals);
            }
        }
        assert_eq!(rows_by_grp.len(), 2);

        // Verify s1: 3 rows, tokens [10, 20, 10], cost 0.1+0.2+0.3 = 0.6 exact decimal
        let s1 = &rows_by_grp["s1"];
        assert_eq!(s1[0], ScalarValue::I64(3)); // cnt_all
        assert_eq!(s1[1], ScalarValue::I64(3)); // cnt_pos
        assert_eq!(s1[2], ScalarValue::I64(2)); // cd_tok
        assert_eq!(s1[3], ScalarValue::I64(40)); // sum_tok
        assert_eq!(
            s1[4],
            ScalarValue::Decimal128 {
                value: 600_000_000_000_000_000,
                precision: 38,
                scale: 18,
            }
        ); // exact 0.6 in Decimal128(38, 18)!
        assert_eq!(s1[5], ScalarValue::F64(40.0 / 3.0)); // avg_tok
        assert_eq!(
            s1[6],
            ScalarValue::Decimal128 {
                value: 2_000_000,
                precision: 14,
                scale: 6,
            }
        ); // avg(1.00, 2.00, 3.00) = 2.000000
        assert_eq!(s1[7], ScalarValue::I64(10)); // min_tok
        assert_eq!(s1[8], ScalarValue::I64(20)); // max_tok
        assert_eq!(s1[9], ScalarValue::Bool(true)); // bool_or
        assert_eq!(s1[10], ScalarValue::Bool(false)); // bool_and
        assert_eq!(s1[11], ScalarValue::F64(10.0)); // exact p50([10, 10, 20]) = 10.0
        assert_eq!(
            s1[13],
            ScalarValue::List {
                item_type: DataType::I64,
                values: vec![ScalarValue::I64(10), ScalarValue::I64(20)],
            }
        ); // array_agg distinct
        assert_eq!(s1[14], ScalarValue::Utf8("u_first".to_owned())); // FirstNonNullByOrder
        assert_eq!(
            s1[15],
            ScalarValue::List {
                item_type: DataType::Utf8,
                values: vec![
                    ScalarValue::Utf8("alpha".to_owned()),
                    ScalarValue::Utf8("eval".to_owned()),
                    ScalarValue::Utf8("prod".to_owned()),
                    ScalarValue::Utf8("zeta".to_owned()),
                ],
            }
        ); // TagUnion sorted distinct

        // Verify s2: 2 rows, both excluded by FILTER (tokens = NULL / 0), tags all empty/null -> []
        let s2 = &rows_by_grp["s2"];
        assert_eq!(s2[0], ScalarValue::I64(2)); // cnt_all
        assert_eq!(s2[1], ScalarValue::I64(0)); // cnt_pos
        assert_eq!(s2[2], ScalarValue::I64(0)); // cd_tok
        assert_eq!(s2[3], ScalarValue::Null(DataType::I64)); // sum_tok
        assert_eq!(s2[4], ScalarValue::Null(DataType::cost_decimal())); // sum_cost
        assert_eq!(s2[14], ScalarValue::Null(DataType::Utf8)); // first_user (all null)
        assert_eq!(
            s2[15],
            ScalarValue::List {
                item_type: DataType::Utf8,
                values: vec![],
            }
        ); // TagUnion returns non-null empty []!

        // Without FILTER, NaN cost in b2 causes SumCostDecimal to fail with QueryError::Failed.
        let bad_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![AggExpr {
                func: AggFunc::SumCostDecimal(col_ref(5, "cost", DataType::F64)),
                filter: None,
                output_name: "sum_cost".to_owned(),
            }],
        };
        let mut bad_agg = HashAgg::new(bad_spec, Arc::clone(&schema), ctx.clone()).unwrap();
        let mut res = ctx.pool.register("test_in", false);
        let err = bad_agg.consume(b2, &mut res).unwrap_err();
        res.free();
        assert!(matches!(err, QueryError::Failed(_)));

        // Global agg on empty input emits 1 row.
        let empty_src = BatchSource::empty(Arc::clone(&schema));
        let empty_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "c".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(5, "cost", DataType::F64)),
                    filter: None,
                    output_name: "cost".to_owned(),
                },
                AggExpr {
                    func: AggFunc::TagUnion(col_ref(
                        7,
                        "tags",
                        DataType::List(Box::new(DataType::Utf8)),
                    )),
                    filter: None,
                    output_name: "tags".to_owned(),
                },
            ],
        };
        let empty_out =
            execute_hash_agg(&empty_src, &ScanSpec::default(), empty_spec, &ctx).unwrap();
        assert_eq!(empty_out.len(), 1);
        assert_eq!(empty_out[0].num_rows(), 1);
        assert_eq!(
            empty_out[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(0)
        );
        assert_eq!(
            empty_out[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Null(DataType::cost_decimal())
        );
        assert_eq!(
            empty_out[0].column(2).unwrap().get_scalar(0).unwrap(),
            ScalarValue::List {
                item_type: DataType::Utf8,
                values: vec![],
            }
        );

        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_spills_under_tight_memory_with_count_distinct() {
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("val", DataType::Utf8, false),
            Field::new("num", DataType::I64, false),
        ])
        .unwrap();

        let mut batches = Vec::new();
        for b_idx in 0..8 {
            let mut grps = Vec::with_capacity(128);
            let mut vals = Vec::with_capacity(128);
            let mut nums = Vec::with_capacity(128);
            for r in 0..128 {
                let row_id = b_idx * 128 + r;
                grps.push(format!("group-{:04}", row_id % 400));
                vals.push(format!("distinct-val-{:04}", row_id % 600));
                nums.push((row_id as i64) + 1);
            }
            let c0 = Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(grps.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            let c1 = Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(vals.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            );
            let c2 = Column::Flat(FlatColumn::try_new(FlatData::I64(nums), None).unwrap());
            batches.push(Batch::try_new_all(Arc::clone(&schema), vec![c0, c1, c2], 128).unwrap());
        }
        let source = BatchSource::new(Arc::clone(&schema), batches.clone()).unwrap();

        let agg_spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "val", DataType::Utf8)),
                    filter: None,
                    output_name: "cd".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(2, "num", DataType::I64)),
                    filter: None,
                    output_name: "sum_num".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(2, "num", DataType::I64),
                        quantile: 0.9,
                    },
                    filter: None,
                    output_name: "p90".to_owned(),
                },
            ],
        };

        // Reference unspilled run under generous memory.
        let (big_ctx, _big_dir) = test_ctx(32 * 1024 * 1024);
        let expected_batches =
            execute_hash_agg(&source, &ScanSpec::default(), agg_spec.clone(), &big_ctx).unwrap();

        // Tight 64 KiB pool forcing multiple spills during single-sink and multi-partition runs.
        let (tight_ctx, _tight_dir) = test_ctx(64 * 1024);
        let tight_ctx_single = ExecContext {
            target_partitions: 1,
            ..tight_ctx.clone()
        };
        let mut sink =
            HashAgg::new(agg_spec.clone(), Arc::clone(&schema), tight_ctx_single).unwrap();
        let mut test_res = tight_ctx.pool.register("test_in", false);
        for b in &batches {
            sink.consume(b.clone(), &mut test_res).unwrap();
            test_res.free();
        }
        sink.finish().unwrap();
        assert!(
            sink.spilled || sink.any_distinct_spilled(),
            "expected HashAgg to spill under 64 KiB cap"
        );
        assert!(tight_ctx.spill.spilled_bytes() > 0);

        let actual_batches = sink.into_batches().unwrap();
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        assert_eq!(tight_ctx.pool.reserved(), 0);

        let to_map = |bs: &[Batch]| -> std::collections::BTreeMap<String, (i64, i64)> {
            let mut m = std::collections::BTreeMap::new();
            for b in bs {
                for r in 0..b.num_rows() {
                    let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected utf8 group");
                    };
                    let ScalarValue::I64(cd) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected i64 cd");
                    };
                    let ScalarValue::I64(sum) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected i64 sum");
                    };
                    m.insert(g, (cd, sum));
                }
            }
            m
        };

        let expected_map = to_map(&expected_batches);
        let actual_map = to_map(&actual_batches);
        assert_eq!(expected_map.len(), 400);
        assert_eq!(actual_map, expected_map);

        // Also test parallel 2-partition execution under tight 96 KiB pool.
        let (par_ctx, _par_dir) = test_ctx(96 * 1024);
        let par_batches =
            execute_hash_agg(&source, &ScanSpec::default(), agg_spec, &par_ctx).unwrap();
        assert_eq!(to_map(&par_batches), expected_map);
        assert_eq!(par_ctx.spill.spilled_bytes(), 0);
        assert_eq!(par_ctx.pool.reserved(), 0);
        assert_eq!(big_ctx.pool.reserved(), 0);

        // Also check I64 Sum overflow -> QueryError::Failed and BinaryData type compilation.
        let ovf_schema = Schema::try_new_arc(vec![
            Field::new("b", DataType::Binary, false),
            Field::new("n", DataType::I64, false),
        ])
        .unwrap();
        let ovf_batch = Batch::try_new_all(
            Arc::clone(&ovf_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Binary(
                            BinaryData::try_from_slices([b"x".as_slice(), b"x"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![i64::MAX, 1]), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let ovf_spec = HashAggSpec {
            group_by: vec![("b".to_owned(), col_ref(0, "b", DataType::Binary))],
            aggs: vec![AggExpr {
                func: AggFunc::Sum(col_ref(1, "n", DataType::I64)),
                filter: None,
                output_name: "s".to_owned(),
            }],
        };
        let mut ovf_agg = HashAgg::new(ovf_spec, ovf_schema, big_ctx.clone()).unwrap();
        let mut ovf_res = big_ctx.pool.register("ovf_in", false);
        assert!(matches!(
            ovf_agg.consume(ovf_batch, &mut ovf_res),
            Err(QueryError::Failed(_))
        ));
        ovf_res.free();

        // Unspillable global PercentileCont hits TooLarge under a tight 2 KiB pool.
        let (tiny_ctx, _tiny_dir) = test_ctx(2 * 1024);
        let pct_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![AggExpr {
                func: AggFunc::PercentileCont {
                    expr: col_ref(2, "num", DataType::I64),
                    quantile: 0.5,
                },
                filter: None,
                output_name: "p50".to_owned(),
            }],
        };
        let mut pct_agg = HashAgg::new(pct_spec, Arc::clone(&schema), tiny_ctx.clone()).unwrap();
        let mut pct_res = tiny_ctx.pool.register("pct_in", false);
        let mut hit_too_large = false;
        for b in &batches {
            if let Err(QueryError::TooLarge) = pct_agg.consume(b.clone(), &mut pct_res) {
                hit_too_large = true;
                break;
            }
            pct_res.free();
        }
        pct_res.free();
        assert!(
            hit_too_large,
            "expected unspillable global PercentileCont to hit TooLarge"
        );
        drop(pct_agg);
        assert_eq!(tiny_ctx.pool.reserved(), 0);
        assert_eq!(tiny_ctx.spill.spilled_bytes(), 0);
    }

    #[test]
    fn hash_cols_row_matches_hash_atoms_every_datatype() {
        use cetra_column::{DictColumn, EventItem, LinkItem, RleColumn};
        let (ctx, _dir) = test_ctx(4 * 1024 * 1024);
        let mut res = ctx.pool.register("hash_parity", false);

        let cols: Vec<Column> = vec![
            Column::try_new_const(ScalarValue::Null(DataType::Null), 2).unwrap(),
            build_column_from_scalars(
                &DataType::Bool,
                &[
                    ScalarValue::Bool(true),
                    ScalarValue::Bool(false),
                    ScalarValue::Null(DataType::Bool),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::I64,
                &[
                    ScalarValue::I64(-42),
                    ScalarValue::I64(99),
                    ScalarValue::Null(DataType::I64),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::F64,
                &[
                    ScalarValue::F64(0.0),
                    ScalarValue::F64(-0.0),
                    ScalarValue::F64(f64::NAN),
                    ScalarValue::F64(f64::INFINITY),
                    ScalarValue::Null(DataType::F64),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Decimal128 {
                    precision: 12,
                    scale: 3,
                },
                &[
                    ScalarValue::Decimal128 {
                        value: 123_456,
                        precision: 12,
                        scale: 3,
                    },
                    ScalarValue::Null(DataType::Decimal128 {
                        precision: 12,
                        scale: 3,
                    }),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::TimestampNs { utc: true },
                &[
                    ScalarValue::TimestampNs {
                        value: 1_700_000_000_000_000_000,
                        utc: true,
                    },
                    ScalarValue::Null(DataType::TimestampNs { utc: true }),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Date,
                &[ScalarValue::Date(19_700), ScalarValue::Null(DataType::Date)],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Interval,
                &[
                    ScalarValue::Interval(Interval {
                        months: 2,
                        days: 3,
                        nanos: 4_000,
                    }),
                    ScalarValue::Null(DataType::Interval),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Utf8,
                &[
                    ScalarValue::Utf8("hello".into()),
                    ScalarValue::Null(DataType::Utf8),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Binary,
                &[
                    ScalarValue::Binary(vec![1, 2, 3, 4]),
                    ScalarValue::Null(DataType::Binary),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::FixedBytes8,
                &[
                    ScalarValue::FixedBytes8([1, 2, 3, 4, 5, 6, 7, 8]),
                    ScalarValue::Null(DataType::FixedBytes8),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::FixedBytes16,
                &[
                    ScalarValue::FixedBytes16([9; 16]),
                    ScalarValue::Null(DataType::FixedBytes16),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::List(Box::new(DataType::I64)),
                &[
                    ScalarValue::List {
                        item_type: DataType::I64,
                        values: vec![ScalarValue::I64(1), ScalarValue::I64(2)],
                    },
                    ScalarValue::Null(DataType::List(Box::new(DataType::I64))),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::MapUtf8,
                &[
                    ScalarValue::MapUtf8(vec![("k".into(), Some("v".into()))]),
                    ScalarValue::Null(DataType::MapUtf8),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Events,
                &[
                    ScalarValue::Events(vec![EventItem {
                        time: 10,
                        name: "ev".into(),
                        attributes: Some("{}".into()),
                    }]),
                    ScalarValue::Null(DataType::Events),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            build_column_from_scalars(
                &DataType::Links,
                &[
                    ScalarValue::Links(vec![LinkItem {
                        trace_id: [1; 16],
                        span_id: [2; 8],
                        attributes: None,
                    }]),
                    ScalarValue::Null(DataType::Links),
                ],
                &ctx.eval,
                &mut res,
            )
            .unwrap(),
            Column::Dict(
                DictColumn::try_new(
                    FlatColumn::try_new(
                        FlatData::FixedBytes8(cetra_column::FixedBytes::from(vec![[1; 8], [2; 8]])),
                        None,
                    )
                    .unwrap(),
                    vec![0, 1, 0],
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
            ),
            Column::Rle(
                RleColumn::try_new(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                            [3; 16], [4; 16],
                        ])),
                        None,
                    )
                    .unwrap(),
                    vec![2, 4],
                )
                .unwrap(),
            ),
        ];

        for col in &cols {
            for r in 0..col.len() {
                for mix_round in [0u64, 1, 2, 42] {
                    let h_col = hash_cols_row(&[col], r, mix_round);
                    let atom = read_key_atom(col, r);
                    let h_atom = hash_atoms(&[atom], mix_round);
                    assert_eq!(
                        h_col,
                        h_atom,
                        "hash mismatch for {:?} row {r} round {mix_round}",
                        col.data_type()
                    );
                }
            }
        }
        res.free();
    }

    #[test]
    fn fast_hasher_distributes_top_and_bottom_bits_across_repartition_depths() {
        const N: usize = 10_000;
        let i64_vals: Vec<i64> = (0..N as i64).collect();
        let fixed16_vals: Vec<[u8; 16]> = (0..N as u64)
            .map(|i| {
                let mut bytes = [0u8; 16];
                bytes[8..].copy_from_slice(&i.to_be_bytes());
                bytes
            })
            .collect();

        let i64_col = Column::Flat(FlatColumn::try_new(FlatData::I64(i64_vals), None).unwrap());
        let fixed16_col = Column::Flat(
            FlatColumn::try_new(
                FlatData::FixedBytes16(cetra_column::FixedBytes::from(fixed16_vals)),
                None,
            )
            .unwrap(),
        );

        for (label, col) in [("I64", &i64_col), ("FixedBytes16", &fixed16_col)] {
            let mut per_key_seen = vec![HashSet::with_capacity(8); N];
            for domain_bit in [0u64, TABLE_HASH_DOMAIN_BIT] {
                for depth in 0..4u64 {
                    let mix_round = depth | domain_bit;
                    let mut top_buckets = [0usize; NUM_SPILL_PARTITIONS];
                    let mut bot_buckets = [0usize; NUM_SPILL_PARTITIONS];
                    for (row, seen) in per_key_seen.iter_mut().enumerate() {
                        let h = hash_cols_row(&[col], row, mix_round);
                        let atom = read_key_atom(col, row);
                        assert_eq!(h, hash_atoms(&[atom], mix_round));
                        top_buckets[spill_partition(h)] += 1;
                        bot_buckets[(h as usize) & (NUM_SPILL_PARTITIONS - 1)] += 1;
                        seen.insert(h);
                    }
                    assert!(
                        top_buckets.iter().all(|&c| c > 0),
                        "{label} depth={depth} domain={domain_bit:#x} empty top bucket: {top_buckets:?}"
                    );
                    assert!(
                        bot_buckets.iter().all(|&c| c > 0),
                        "{label} depth={depth} domain={domain_bit:#x} empty bottom bucket: {bot_buckets:?}"
                    );
                }
            }
            for (row, seen) in per_key_seen.iter().enumerate() {
                assert_eq!(
                    seen.len(),
                    8,
                    "{label} row {row} collided across mix_round/domain depths"
                );
            }
        }
    }

    #[test]
    fn group_by_fixed_bytes16_trace_id_spill_exact() {
        let schema = Schema::try_new_arc(vec![
            Field::new("trace_id", DataType::FixedBytes16, false),
            Field::new("val", DataType::I64, false),
        ])
        .unwrap();

        let mut batches = Vec::new();
        for b in 0..8 {
            let mut tids = Vec::with_capacity(200);
            let mut vals = Vec::with_capacity(200);
            for i in 0..200 {
                let g = (b * 50 + i) % 400;
                let mut tid = [0u8; 16];
                tid[..8].copy_from_slice(&(g as u64).to_le_bytes());
                tid[8..].copy_from_slice(&((g as u64) ^ 0xA5A5_5A5A).to_le_bytes());
                tids.push(tid);
                vals.push((g % 13 + 1) as i64);
            }
            batches.push(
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
                        Column::Flat(FlatColumn::try_new(FlatData::I64(vals), None).unwrap()),
                    ],
                    200,
                )
                .unwrap(),
            );
        }

        let source = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let agg_spec = HashAggSpec {
            group_by: vec![(
                "trace_id".to_owned(),
                col_ref(0, "trace_id", DataType::FixedBytes16),
            )],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "val", DataType::I64)),
                    filter: None,
                    output_name: "sum".to_owned(),
                },
            ],
        };

        let to_map = |bs: &[Batch]| -> std::collections::BTreeMap<[u8; 16], (i64, i64)> {
            let mut m = std::collections::BTreeMap::new();
            for b in bs {
                for r in 0..b.num_rows() {
                    let ScalarValue::FixedBytes16(tid) =
                        b.column(0).unwrap().get_scalar(r).unwrap()
                    else {
                        panic!("expected FixedBytes16");
                    };
                    let ScalarValue::I64(cnt) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected i64 cnt");
                    };
                    let ScalarValue::I64(sum) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected i64 sum");
                    };
                    assert!(
                        m.insert(tid, (cnt, sum)).is_none(),
                        "duplicate group after spill combine!"
                    );
                }
            }
            m
        };

        let (big_ctx, _big_dir) = test_ctx(8 * 1024 * 1024);
        let expected = to_map(
            &execute_hash_agg(&source, &ScanSpec::default(), agg_spec.clone(), &big_ctx).unwrap(),
        );
        assert_eq!(expected.len(), 400);

        let (tight_ctx, _tight_dir) = test_ctx(64 * 1024);
        let actual =
            to_map(&execute_hash_agg(&source, &ScanSpec::default(), agg_spec, &tight_ctx).unwrap());
        assert_eq!(actual, expected);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
    }

    #[test]
    fn group_table_incremental_bytes_match_full_scan() {
        let kinds = vec![
            AccKind::CountDistinct(DataType::Utf8),
            AccKind::Percentile {
                input_type: DataType::I64,
                quantile: 0.5,
            },
        ];
        let mut table = GroupTable::new(kinds.clone());
        assert_eq!(table.spillable_bytes, table.compute_spillable_bytes());

        let str_col = Column::Flat(
            FlatColumn::try_new(
                FlatData::Utf8(Utf8Data::try_from_slices(["alpha", "beta-longer"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let num_col = Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap());

        for g in 0..500usize {
            let key = vec![KeyAtom::Utf8(format!("group-{g:04}"))];
            let h = hash_atoms(&key, 0);
            let gi = table.insert_group(h, key);
            assert_eq!(table.spillable_bytes, table.compute_spillable_bytes());

            for r in 0..2 {
                let st0 = &mut table.states[gi][0];
                let sp_before = st0.spillable_heap_bytes();
                st0.fold_row(&kinds[0], &[&str_col], r).unwrap();
                table.spillable_bytes = table
                    .spillable_bytes
                    .saturating_sub(sp_before)
                    .saturating_add(st0.spillable_heap_bytes());

                let st1 = &mut table.states[gi][1];
                let unsp_before = st1.unspillable_heap_bytes();
                st1.fold_row(&kinds[1], &[&num_col], r).unwrap();
                table.unspillable_bytes = table
                    .unspillable_bytes
                    .saturating_sub(unsp_before)
                    .saturating_add(st1.unspillable_heap_bytes());

                assert_eq!(table.spillable_bytes, table.compute_spillable_bytes());
            }
        }
    }

    #[test]
    fn filter_where_computed_expr_no_fault_and_dict_rle_const_encodings() {
        use cetra_column::{DictColumn, RleColumn};

        // FILTER (WHERE denom != 0) with SUM(100 / denom) must not fault on denom == 0 rows
        // and must work cleanly with zero batch.clone() under a tight pool.
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("denom", DataType::I64, false),
            Field::new("tag", DataType::Utf8, false),
            Field::new("const_v", DataType::I64, false),
        ])
        .unwrap();

        let grp_dict = Column::Dict(
            DictColumn::try_new(
                FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(["g0", "g1"]).unwrap()),
                    None,
                )
                .unwrap(),
                vec![0, 1, 0, 1, 0, 1],
                None,
            )
            .unwrap(),
        );
        let denom_rle = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(FlatData::I64(vec![0, 2, 5]), None).unwrap(),
                vec![2, 4, 6],
            )
            .unwrap(),
        );
        let tag_flat = Column::Flat(
            FlatColumn::try_new(
                FlatData::Utf8(Utf8Data::try_from_slices(["a", "b", "c", "d", "e", "f"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let const_v = Column::try_new_const(ScalarValue::I64(7), 6).unwrap();

        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![grp_dict, denom_rle, tag_flat, const_v],
            6,
        )
        .unwrap();
        let src = BatchSource::new(Arc::clone(&schema), vec![batch]).unwrap();

        let denom_nz = Expr::Binary {
            left: Box::new(col_ref(1, "denom", DataType::I64)),
            op: BinaryOp::NotEq,
            right: Box::new(Expr::Literal(ScalarValue::I64(0))),
            data_type: DataType::Bool,
        };
        let div_expr = Expr::Binary {
            left: Box::new(Expr::Literal(ScalarValue::I64(100))),
            op: BinaryOp::Div,
            right: Box::new(col_ref(1, "denom", DataType::I64)),
            data_type: DataType::I64,
        };
        let agg_spec = HashAggSpec {
            group_by: vec![
                ("grp".to_owned(), col_ref(0, "grp", DataType::Utf8)),
                ("const_v".to_owned(), col_ref(3, "const_v", DataType::I64)),
            ],
            aggs: vec![
                AggExpr {
                    func: AggFunc::Sum(div_expr),
                    filter: Some(denom_nz.clone()),
                    output_name: "sum_div".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(2, "tag", DataType::Utf8)),
                    filter: Some(denom_nz),
                    output_name: "cnt_tag".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(3, "const_v", DataType::I64)),
                    filter: None,
                    output_name: "sum_const".to_owned(),
                },
            ],
        };

        let (ctx, _dir) = test_ctx(128 * 1024);
        let out = execute_hash_agg(&src, &ScanSpec::default(), agg_spec, &ctx).unwrap();
        assert_eq!(ctx.pool.reserved(), 0);

        let mut map = std::collections::BTreeMap::new();
        for b in &out {
            for r in 0..b.num_rows() {
                let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected utf8");
                };
                let ScalarValue::I64(cv) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected i64");
                };
                let ScalarValue::I64(sd) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected i64");
                };
                let ScalarValue::I64(ct) = b.column(3).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected i64");
                };
                let ScalarValue::I64(sc) = b.column(4).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected i64");
                };
                map.insert((g, cv), (sd, ct, sc));
            }
        }
        // Rows:
        // 0: g0, denom=0 (filtered out), const=7
        // 1: g1, denom=0 (filtered out), const=7
        // 2: g0, denom=2 -> 50, const=7
        // 3: g1, denom=2 -> 50, const=7
        // 4: g0, denom=5 -> 20, const=7
        // 5: g1, denom=5 -> 20, const=7
        assert_eq!(map.get(&("g0".to_owned(), 7)), Some(&(70, 2, 21)));
        assert_eq!(map.get(&("g1".to_owned(), 7)), Some(&(70, 2, 21)));

        // Equal +/-inf in exact_percentile_sorted does not produce NaN.
        assert_eq!(
            exact_percentile_sorted(&[f64::INFINITY, f64::INFINITY], 0.5).unwrap(),
            f64::INFINITY
        );
        assert_eq!(
            exact_percentile_sorted(&[f64::NEG_INFINITY, f64::NEG_INFINITY], 0.25).unwrap(),
            f64::NEG_INFINITY
        );
    }

    #[test]
    fn first_by_order_preserves_null_and_combines_sinks_to_stream() {
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("ord", DataType::I64, true),
            Field::new("val", DataType::Utf8, true),
            Field::new("ok", DataType::Bool, false),
        ])
        .unwrap();

        let make_batch = |rows: &[(&str, Option<i64>, Option<&str>, bool)]| -> Batch {
            let grps: Vec<&str> = rows.iter().map(|r| r.0).collect();
            let ords: Vec<i64> = rows.iter().map(|r| r.1.unwrap_or(0)).collect();
            let ord_nulls: Vec<bool> = rows.iter().map(|r| r.1.is_some()).collect();
            let vals: Vec<&str> = rows.iter().map(|r| r.2.unwrap_or("")).collect();
            let val_nulls: Vec<bool> = rows.iter().map(|r| r.2.is_some()).collect();
            let oks: Vec<bool> = rows.iter().map(|r| r.3).collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(grps).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::I64(ords),
                            Some(Bitmap::from_bools(&ord_nulls)),
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(vals).unwrap()),
                            Some(Bitmap::from_bools(&val_nulls)),
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&oks)), None)
                            .unwrap(),
                    ),
                ],
                rows.len(),
            )
            .unwrap()
        };

        // Partition 1:
        // - "g_null_win": ord=1 has val=NULL (must win over ord=2!)
        // - "g_val_win": ord=2 has val=NULL
        // - "g_filt": ok=false (no matching row in partition 1, so state has best=None)
        // - "g_null_ord_win": ord=NULL (nulls_first=true) has val=NULL (must beat ord=10 in P2!)
        let b1 = make_batch(&[
            ("g_null_win", Some(1), None, true),
            ("g_null_win", Some(2), Some("later"), true),
            ("g_val_win", Some(2), None, true),
            ("g_filt", Some(1), Some("ignored"), false),
            ("g_null_ord_win", None, None, true),
        ]);
        // Partition 2:
        // - "g_null_win": ord=0? No, ord=5 has val="even_later"
        // - "g_val_win": ord=1 has val="winner"
        // - "g_filt": ok=true, ord=5 has val="from_p2" (must NOT be beaten by P1's None!)
        // - "g_null_ord_win": ord=10 has val="ten"
        let b2 = make_batch(&[
            ("g_null_win", Some(5), Some("even_later"), true),
            ("g_val_win", Some(1), Some("winner"), true),
            ("g_filt", Some(5), Some("from_p2"), true),
            ("g_null_ord_win", Some(10), Some("ten"), true),
        ]);

        let spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::FirstByOrder {
                        value: col_ref(2, "val", DataType::Utf8),
                        order_by: vec![SortKey {
                            expr: col_ref(1, "ord", DataType::I64),
                            descending: false,
                            nulls_first: true,
                        }],
                    },
                    filter: None,
                    output_name: "first_any".to_owned(),
                },
                AggExpr {
                    func: AggFunc::FirstByOrder {
                        value: col_ref(2, "val", DataType::Utf8),
                        order_by: vec![SortKey {
                            expr: col_ref(1, "ord", DataType::I64),
                            descending: false,
                            nulls_first: true,
                        }],
                    },
                    filter: Some(col_ref(3, "ok", DataType::Bool)),
                    output_name: "first_filt".to_owned(),
                },
            ],
        };

        let (ctx, _dir) = test_ctx(8 * 1024 * 1024);
        let src = BatchSource::new(Arc::clone(&schema), vec![b1, b2]).unwrap();
        let parts = src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
        let mut stream =
            execute_hash_agg_streams(parts, Arc::clone(&schema), spec.clone(), &ctx).unwrap();

        let mut res = ctx.pool.register("test_stream", false);
        res.try_grow(128).unwrap();
        let before = res.size();
        let mut out_batches = Vec::new();
        while let Some(b) = stream.next_batch(&ctx.eval.cancel, Some(&mut res)).unwrap() {
            assert_eq!(res.size(), before + b.memory_bytes());
            res.shrink(b.memory_bytes());
            out_batches.push(b);
        }
        assert_eq!(res.size(), before);
        res.free();
        assert_eq!(ctx.pool.reserved(), 0);

        let mut map = std::collections::BTreeMap::new();
        for b in &out_batches {
            for r in 0..b.num_rows() {
                let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected grp");
                };
                let v1 = b.column(1).unwrap().get_scalar(r).unwrap();
                let v2 = b.column(2).unwrap().get_scalar(r).unwrap();
                map.insert(g, (v1, v2));
            }
        }
        assert_eq!(
            map.get("g_null_win"),
            Some(&(
                ScalarValue::Null(DataType::Utf8),
                ScalarValue::Null(DataType::Utf8),
            ))
        );
        assert_eq!(
            map.get("g_val_win"),
            Some(&(
                ScalarValue::Utf8("winner".to_owned()),
                ScalarValue::Utf8("winner".to_owned()),
            ))
        );
        assert_eq!(
            map.get("g_filt"),
            Some(&(
                ScalarValue::Utf8("ignored".to_owned()),
                ScalarValue::Utf8("from_p2".to_owned()),
            ))
        );
        assert_eq!(
            map.get("g_null_ord_win"),
            Some(&(
                ScalarValue::Null(DataType::Utf8),
                ScalarValue::Null(DataType::Utf8),
            ))
        );

        // Empty sinks on global agg emits 1-row default global-agg batch via both merge_sinks and combine_sinks_to_stream.
        let global_spec = HashAggSpec {
            group_by: Vec::new(),
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt".to_owned(),
                },
                AggExpr {
                    func: AggFunc::FirstByOrder {
                        value: col_ref(2, "val", DataType::Utf8),
                        order_by: vec![SortKey {
                            expr: col_ref(1, "ord", DataType::I64),
                            descending: false,
                            nulls_first: false,
                        }],
                    },
                    filter: None,
                    output_name: "first_v".to_owned(),
                },
            ],
        };
        let merged = HashAgg::merge_sinks(Vec::new(), &global_spec, &schema, &ctx).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].num_rows(), 1);
        assert_eq!(
            merged[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(0)
        );
        assert_eq!(
            merged[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Null(DataType::Utf8)
        );

        let mut g_stream =
            HashAgg::combine_sinks_to_stream(Vec::new(), &global_spec, &schema, &ctx).unwrap();
        let g_b = g_stream
            .next_batch(&ctx.eval.cancel, None)
            .unwrap()
            .unwrap();
        assert_eq!(g_b.num_rows(), 1);
        assert!(
            g_stream
                .next_batch(&ctx.eval.cancel, None)
                .unwrap()
                .is_none()
        );
        drop(merged);
        drop(g_b);
        drop(g_stream);

        // Spilled streaming path: high-cardinality groups under tight pool + small batch_size.
        let (tight_ctx, _tight_dir) = test_ctx(96 * 1024);
        let mut tight_ctx = tight_ctx;
        tight_ctx.batch_size = 64;
        let big_rows: Vec<(String, Option<i64>, Option<String>, bool)> = (0..1500)
            .map(|i| {
                (
                    format!("g_{:04}", i % 400),
                    Some(1500 - i),
                    if i % 3 == 0 {
                        None
                    } else {
                        Some(format!("v_{i}"))
                    },
                    true,
                )
            })
            .collect();
        let big_refs: Vec<(&str, Option<i64>, Option<&str>, bool)> = big_rows
            .iter()
            .map(|(g, o, v, ok)| (g.as_str(), *o, v.as_deref(), *ok))
            .collect();
        let big_batches: Vec<Batch> = big_refs.chunks(250).map(make_batch).collect();
        let big_src = BatchSource::new(Arc::clone(&schema), big_batches).unwrap();
        let big_parts = big_src
            .open_partitions(&ScanSpec::default(), &tight_ctx)
            .unwrap();
        let mut big_stream =
            execute_hash_agg_streams(big_parts, Arc::clone(&schema), spec, &tight_ctx).unwrap();
        let mut total_groups = 0usize;
        let mut g0_vals = None;
        while let Some(b) = big_stream.next_batch(&tight_ctx.eval.cancel, None).unwrap() {
            total_groups += b.num_rows();
            for r in 0..b.num_rows() {
                if b.column(0).unwrap().get_scalar(r).unwrap()
                    == ScalarValue::Utf8("g_0000".to_owned())
                {
                    g0_vals = Some(b.column(1).unwrap().get_scalar(r).unwrap());
                }
            }
        }
        assert_eq!(total_groups, 400);
        // For g_0000, i in {0, 400, 800, 1200}: smallest ord = 1500 - 1200 = 300 (i=1200, 1200 % 3 == 0 -> NULL!).
        assert_eq!(g0_vals, Some(ScalarValue::Null(DataType::Utf8)));
        drop(big_stream);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
    }

    fn nullable_i64_col(vals: &[Option<i64>]) -> Column {
        let raw: Vec<i64> = vals.iter().map(|v| v.unwrap_or(0)).collect();
        let valid: Vec<bool> = vals.iter().map(Option::is_some).collect();
        Column::Flat(
            FlatColumn::try_new(FlatData::I64(raw), Some(Bitmap::from_bools(&valid))).unwrap(),
        )
    }

    #[test]
    fn global_count_distinct_50k_spills_in_64kib_pool() {
        let schema = Schema::try_new_arc(vec![
            Field::new("val", DataType::I64, true),
            Field::new("num", DataType::I64, false),
        ])
        .unwrap();

        let mut batches = Vec::new();
        for chunk in (0..50_000i64).collect::<Vec<_>>().chunks(256) {
            let vals: Vec<Option<i64>> = chunk.iter().copied().map(Some).collect();
            let nums: Vec<i64> = vec![1; chunk.len()];
            let c0 = nullable_i64_col(&vals);
            let c1 = Column::Flat(FlatColumn::try_new(FlatData::I64(nums), None).unwrap());
            batches
                .push(Batch::try_new_all(Arc::clone(&schema), vec![c0, c1], chunk.len()).unwrap());
        }
        // Add duplicates + NULLs in final batch.
        let dup_vals = vec![Some(0), Some(42), None, Some(49_999), None];
        let dup_nums = vec![1i64; 5];
        batches.push(
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    nullable_i64_col(&dup_vals),
                    Column::Flat(FlatColumn::try_new(FlatData::I64(dup_nums), None).unwrap()),
                ],
                5,
            )
            .unwrap(),
        );

        let src = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(0, "val", DataType::I64)),
                    filter: None,
                    output_name: "cd".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "num", DataType::I64)),
                    filter: None,
                    output_name: "sum_num".to_owned(),
                },
            ],
        };

        let (mut ctx, _dir) = test_ctx(64 * 1024);
        ctx.batch_size = 256;
        ctx.target_partitions = 2;
        let out = execute_hash_agg(&src, &ScanSpec::default(), spec, &ctx).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].num_rows(), 1);
        assert_eq!(
            out[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(50_000)
        );
        assert_eq!(
            out[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(50_005)
        );
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn skewed_grouped_count_distinct_preserves_null_and_filtered_groups_in_64kib_pool() {
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("val", DataType::I64, true),
            Field::new("ok", DataType::Bool, false),
            Field::new("num", DataType::I64, false),
        ])
        .unwrap();

        let mut batches = Vec::new();
        // Hot skewed group with 5_000 distinct values across batches.
        let mut r_vals = Vec::new();
        let mut r_grps = Vec::new();
        let mut r_oks = Vec::new();
        let mut r_nums = Vec::new();
        for i in 0..5_000i64 {
            r_grps.push("hot");
            r_vals.push(Some(i % 4_500));
            r_oks.push(true);
            r_nums.push(2);
            if r_grps.len() == 512 {
                batches.push(
                    Batch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Utf8(
                                        Utf8Data::try_from_slices(r_grps.drain(..)).unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                            nullable_i64_col(&std::mem::take(&mut r_vals)),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::Bool(Bitmap::from_bools(&r_oks)),
                                    None,
                                )
                                .unwrap(),
                            ),
                            Column::Flat(
                                FlatColumn::try_new(
                                    FlatData::I64(std::mem::take(&mut r_nums)),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        512,
                    )
                    .unwrap(),
                );
                r_oks.clear();
            }
        }
        // Plus: NULL-only group, filtered-out distinct group, and many small groups.
        r_grps.push("null_only");
        r_vals.push(None);
        r_oks.push(true);
        r_nums.push(10);

        r_grps.push("filtered_only");
        r_vals.push(Some(999));
        r_oks.push(false);
        r_nums.push(20);

        for g in 0..200i64 {
            r_grps.push("small_g");
            r_vals.push(Some(g % 7));
            r_oks.push(true);
            r_nums.push(1);
        }

        let n = r_grps.len();
        batches.push(
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(r_grps).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    nullable_i64_col(&r_vals),
                    Column::Flat(
                        FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&r_oks)), None)
                            .unwrap(),
                    ),
                    Column::Flat(FlatColumn::try_new(FlatData::I64(r_nums), None).unwrap()),
                ],
                n,
            )
            .unwrap(),
        );

        let src = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "val", DataType::I64)),
                    filter: Some(col_ref(2, "ok", DataType::Bool)),
                    output_name: "cd".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(3, "num", DataType::I64)),
                    filter: None,
                    output_name: "sum_num".to_owned(),
                },
            ],
        };

        let (mut ctx, _dir) = test_ctx(64 * 1024);
        ctx.batch_size = 256;
        ctx.target_partitions = 4;
        let out = execute_hash_agg(&src, &ScanSpec::default(), spec, &ctx).unwrap();
        let mut results = std::collections::BTreeMap::new();
        for b in &out {
            for r in 0..b.num_rows() {
                let g = match b.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Utf8(s) => s,
                    other => panic!("unexpected {other:?}"),
                };
                let ScalarValue::I64(cd) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected I64");
                };
                let ScalarValue::I64(s) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected I64");
                };
                results.insert(g, (cd, s));
            }
        }
        assert_eq!(results.get("hot"), Some(&(4_500, 10_000)));
        assert_eq!(results.get("null_only"), Some(&(0, 10)));
        assert_eq!(results.get("filtered_only"), Some(&(0, 20)));
        assert_eq!(results.get("small_g"), Some(&(7, 200)));
        assert_eq!(results.len(), 4);
        drop(out);
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_canonical_interval_groups_1_day_and_24_hours_together() {
        let schema = Schema::try_new_arc(vec![
            Field::new("iv", DataType::Interval, false),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let ivs = vec![
            Interval {
                months: 0,
                days: 1,
                nanos: 0,
            },
            Interval {
                months: 0,
                days: 0,
                nanos: 86_400_000_000_000,
            },
            Interval {
                months: 0,
                days: 2,
                nanos: 0,
            },
        ];
        let vals = vec![10i64, 20, 5];
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::Interval(ivs), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vals), None).unwrap()),
            ],
            3,
        )
        .unwrap();
        let src = BatchSource::new(Arc::clone(&schema), vec![batch]).unwrap();
        let spec = HashAggSpec {
            group_by: vec![("iv".to_owned(), col_ref(0, "iv", DataType::Interval))],
            aggs: vec![AggExpr {
                func: AggFunc::Sum(col_ref(1, "v", DataType::I64)),
                filter: None,
                output_name: "sum_v".to_owned(),
            }],
        };
        let (ctx, _dir) = test_ctx(1024 * 1024);
        let out = execute_hash_agg(&src, &ScanSpec::default(), spec, &ctx).unwrap();
        let total_rows: usize = out.iter().map(Batch::num_rows).sum();
        assert_eq!(total_rows, 2);
    }

    #[test]
    fn hash_agg_grouped_distinct_spill_with_partition_writers_preserves_counts() {
        // H3a-B1 (a) single-worker: batch 1 NULLs spill partition_writers, batch 2 normal group g1,
        // batch 3 skewed g2 spills distinct_spills -> g1 must emit exact count (not 0).
        let schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::Utf8, false),
            Field::new("dv", DataType::I64, true),
        ])
        .unwrap();

        let mk_batch = |groups: Vec<String>, vals: Vec<Option<i64>>| -> Batch {
            let n = groups.len();
            let g_refs: Vec<&str> = groups.iter().map(String::as_str).collect();
            let mut valid = Bitmap::new_zeroed(n);
            let raw_vals: Vec<i64> = vals
                .iter()
                .enumerate()
                .map(|(i, v)| match v {
                    Some(x) => {
                        let _ = valid.set(i, true);
                        *x
                    }
                    None => 0,
                })
                .collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(g_refs).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(FlatData::I64(raw_vals), Some(valid)).unwrap(),
                    ),
                ],
                n,
            )
            .unwrap()
        };

        let b1a = mk_batch(
            (0..200).map(|i| format!("p1_{i:04}")).collect(),
            vec![None; 200],
        );
        let b1b = mk_batch(
            (200..400).map(|i| format!("p1_{i:04}")).collect(),
            vec![None; 200],
        );
        let b2 = mk_batch(
            vec!["g1".to_owned(); 7],
            vec![Some(1), Some(2), Some(2), Some(3), Some(4), Some(5), None],
        );
        let b3 = mk_batch(
            vec!["g2".to_owned(); 2_500],
            (0..2_500i64).map(Some).collect(),
        );

        let spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::Utf8))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "dv", DataType::I64)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };

        let collect_map = |batches: &[Batch]| -> std::collections::BTreeMap<String, i64> {
            let mut m = std::collections::BTreeMap::new();
            for b in batches {
                for r in 0..b.num_rows() {
                    let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected Utf8");
                    };
                    let ScalarValue::I64(c) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    assert!(m.insert(g, c).is_none(), "duplicate group");
                }
            }
            m
        };

        let single_batches = vec![b1a, b1b, b2, b3];
        let src_single = BatchSource::new(Arc::clone(&schema), single_batches).unwrap();
        let (mut ctx_single, _dir1) = test_ctx(64 * 1024);
        ctx_single.target_partitions = 1;
        let parts_s = src_single
            .open_partitions(&ScanSpec::default(), &ctx_single)
            .unwrap();
        let sinks_s = run_pipeline(&ctx_single, parts_s, |_| Ok(Vec::new()), {
            let sp = spec.clone();
            let sc = Arc::clone(&schema);
            let cx = ctx_single.clone();
            move |_| HashAgg::new(sp.clone(), Arc::clone(&sc), cx.clone())
        })
        .unwrap();
        assert!(sinks_s[0].spilled);
        assert!(sinks_s[0].any_distinct_spilled());
        let out_batches = HashAgg::merge_sinks(sinks_s, &spec, &schema, &ctx_single).unwrap();
        let out_single = collect_map(&out_batches);
        assert_eq!(out_single.get("g1"), Some(&5));
        assert_eq!(out_single.get("g2"), Some(&2_500));
        assert_eq!(out_single.get("p1_0000"), Some(&0));
        assert_eq!(out_single.len(), 402);
        assert_eq!(ctx_single.spill.spilled_bytes(), 0);
        assert_eq!(ctx_single.pool.reserved(), 0);

        // H3a-B1 (b) multi-worker: worker 0 spills partition_writers (NULLs + normal g1) and
        // worker 1 spills distinct_spills (skewed g2).
        // Keep each batch well below `cap / 2` (64 KiB pool across 2 concurrent workers) so
        // an unspillable scan reservation can never exceed `cap - sibling_spill_share` mid-batch.
        // First 10 batches -> partition 0 (400 p1_ NULLs across 8x50 + g1 across 2 batches)
        // Next 10 batches -> partition 1 (5_000 distinct values for g2 across 10x500 + dup 0)
        let mut multi_batches = Vec::with_capacity(20);
        for chunk in 0..8 {
            let start = chunk * 50;
            multi_batches.push(mk_batch(
                (start..start + 50).map(|i| format!("p1_{i:04}")).collect(),
                vec![None; 50],
            ));
        }
        multi_batches.push(mk_batch(
            vec!["g1".to_owned(); 3],
            vec![Some(1), Some(2), Some(2)],
        ));
        multi_batches.push(mk_batch(
            vec!["g1".to_owned(); 3],
            vec![Some(3), Some(4), Some(5)],
        ));
        for chunk in 0..10 {
            let start = (chunk * 500) as i64;
            let mut gs = vec!["g2".to_owned(); 500];
            let mut vs: Vec<Option<i64>> = (start..start + 500).map(Some).collect();
            if chunk == 9 {
                gs.push("g2".to_owned());
                vs.push(Some(0));
            }
            multi_batches.push(mk_batch(gs, vs));
        }
        let src_multi = BatchSource::new(Arc::clone(&schema), multi_batches).unwrap();
        let (mut ctx_multi, _dir2) = test_ctx(64 * 1024);
        ctx_multi.target_partitions = 2;
        let parts_m = src_multi
            .open_partitions(&ScanSpec::default(), &ctx_multi)
            .unwrap();
        let sinks_m = run_pipeline(&ctx_multi, parts_m, |_| Ok(Vec::new()), {
            let sp = spec.clone();
            let sc = Arc::clone(&schema);
            let cx = ctx_multi.clone();
            move |_| HashAgg::new(sp.clone(), Arc::clone(&sc), cx.clone())
        })
        .unwrap();
        assert!(sinks_m[0].spilled && !sinks_m[0].any_distinct_spilled());
        assert!(sinks_m[1].any_distinct_spilled());
        let out_multi =
            collect_map(&HashAgg::merge_sinks(sinks_m, &spec, &schema, &ctx_multi).unwrap());
        assert_eq!(out_multi.get("g1"), Some(&5));
        assert_eq!(out_multi.get("g2"), Some(&5_000));
        assert_eq!(out_multi.get("p1_0000"), Some(&0));
        assert_eq!(out_multi.len(), 402);
        assert_eq!(ctx_multi.spill.spilled_bytes(), 0);
        assert_eq!(ctx_multi.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_skewed_1_group_count_distinct_i64_and_fixed16_under_64k() {
        // H3a-B2: flush_distinct_slot_grouped must free HashSet bucket capacity, not just *heap_bytes.
        let n_distinct = 50_000usize;
        let chunk = 256usize;

        // 1. I64 distinct values
        let schema_i64 = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let mut batches_i64 = Vec::new();
        for start in (0..n_distinct).step_by(chunk) {
            let end = (start + chunk).min(n_distinct);
            let len = end - start;
            batches_i64.push(
                Batch::try_new_all(
                    Arc::clone(&schema_i64),
                    vec![
                        Column::try_new_const(ScalarValue::I64(1), len).unwrap(),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::I64((start as i64..end as i64).collect()),
                                None,
                            )
                            .unwrap(),
                        ),
                    ],
                    len,
                )
                .unwrap(),
            );
        }
        let src_i64 = BatchSource::new(Arc::clone(&schema_i64), batches_i64).unwrap();
        let spec_i64 = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "v", DataType::I64)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };
        let (mut ctx_i64, _d1) = test_ctx(64 * 1024);
        ctx_i64.target_partitions = 1;
        let out_i64 = execute_hash_agg(&src_i64, &ScanSpec::default(), spec_i64, &ctx_i64).unwrap();
        assert_eq!(out_i64.iter().map(Batch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            out_i64[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(n_distinct as i64)
        );
        assert_eq!(ctx_i64.pool.reserved(), 0);

        // 2. FixedBytes16 distinct values
        let schema_f16 = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("v", DataType::FixedBytes16, false),
        ])
        .unwrap();
        let mut batches_f16 = Vec::new();
        for start in (0..n_distinct).step_by(chunk) {
            let end = (start + chunk).min(n_distinct);
            let len = end - start;
            let vals: Vec<[u8; 16]> = (start..end)
                .map(|i| {
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&(i as u64).to_le_bytes());
                    b
                })
                .collect();
            batches_f16.push(
                Batch::try_new_all(
                    Arc::clone(&schema_f16),
                    vec![
                        Column::try_new_const(ScalarValue::I64(1), len).unwrap(),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::FixedBytes16(cetra_column::FixedBytes::from(vals)),
                                None,
                            )
                            .unwrap(),
                        ),
                    ],
                    len,
                )
                .unwrap(),
            );
        }
        let src_f16 = BatchSource::new(Arc::clone(&schema_f16), batches_f16).unwrap();
        let spec_f16 = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "v", DataType::FixedBytes16)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };
        let (mut ctx_f16, _d2) = test_ctx(64 * 1024);
        ctx_f16.target_partitions = 1;
        let out_f16 = execute_hash_agg(&src_f16, &ScanSpec::default(), spec_f16, &ctx_f16).unwrap();
        assert_eq!(out_f16.iter().map(Batch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            out_f16[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(n_distinct as i64)
        );
        assert_eq!(ctx_f16.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_canonical_interval_inside_list_groups_and_distinct_together() {
        // `List(Interval)` containing `1 day` vs `24 hours` must compare equal via `scalar_key_eq`
        // in both `KeyAtom::PartialEq` and `col_row_eq_atom` (matching `hash_scalar_value`).
        let list_dt = DataType::List(Box::new(DataType::Interval));
        let schema = Schema::try_new_arc(vec![
            Field::new("iv_list", list_dt.clone(), false),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();

        let iv_1day = Interval {
            months: 0,
            days: 1,
            nanos: 0,
        };
        let iv_24h = Interval {
            months: 0,
            days: 0,
            nanos: 24 * 3_600_000_000_000,
        };
        let inner = Column::Flat(
            FlatColumn::try_new(FlatData::Interval(vec![iv_1day, iv_24h]), None).unwrap(),
        );
        let list_col = Column::Flat(
            FlatColumn::try_new(
                FlatData::List {
                    item_type: DataType::Interval,
                    offsets: vec![0, 1, 2],
                    values: Box::new(inner),
                },
                None,
            )
            .unwrap(),
        );
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                list_col,
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap()),
            ],
            2,
        )
        .unwrap();

        // Direct KeyAtom + col_row_eq_atom checks
        let a0 = read_key_atom(batch.column(0).unwrap(), 0);
        let a1 = read_key_atom(batch.column(0).unwrap(), 1);
        assert!(a0 == a1);
        assert!(col_row_eq_atom(batch.column(0).unwrap(), 1, &a0));

        // End-to-end GROUP BY `List(Interval)` + COUNT(DISTINCT `List(Interval)`)
        let src = BatchSource::new(Arc::clone(&schema), vec![batch]).unwrap();
        let (ctx, _dir) = test_ctx(1024 * 1024);
        let spec = HashAggSpec {
            group_by: vec![("iv_list".to_owned(), col_ref(0, "iv_list", list_dt.clone()))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "v", DataType::I64)),
                    filter: None,
                    output_name: "s".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(0, "iv_list", list_dt)),
                    filter: None,
                    output_name: "cd".to_owned(),
                },
            ],
        };
        let out = execute_hash_agg(&src, &ScanSpec::default(), spec, &ctx).unwrap();
        assert_eq!(out.iter().map(Batch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            out[0].column(1).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(30)
        );
        assert_eq!(
            out[0].column(2).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(1)
        );
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn estimate_growth_gates_doubling_on_capacity_and_charges_2x_array_agg_distinct() {
        // 1. Percentile: 0 growth when len < capacity; exact doubling when len >= capacity.
        let mut pct = AccState::Percentile(Vec::with_capacity(8));
        if let AccState::Percentile(v) = &mut pct {
            v.extend_from_slice(&[1.0, 2.0, 3.0]);
        }
        let col_f64 = Column::Flat(FlatColumn::try_new(FlatData::F64(vec![4.0]), None).unwrap());
        let pct_kind = AccKind::Percentile {
            input_type: DataType::F64,
            quantile: 0.5,
        };
        assert_eq!(pct.estimate_fold_growth(&pct_kind, &[&col_f64], 0), (0, 0));

        if let AccState::Percentile(v) = &mut pct {
            v.extend_from_slice(&[4.0, 5.0, 6.0, 7.0, 8.0]);
            assert_eq!(v.len(), v.capacity());
        }
        let (_, pct_realloc) = pct.estimate_fold_growth(&pct_kind, &[&col_f64], 0);
        assert!(pct_realloc >= 8 * size_of::<f64>());

        // 2. ArrayAgg(distinct = true) charges 2x item heap and gates Vec/HashSet doubling on capacity.
        let arr_kind = AccKind::ArrayAgg {
            input_type: DataType::Utf8,
            distinct: true,
        };
        let mut arr_st = AccState::ArrayAgg {
            seen_any: true,
            values: Vec::with_capacity(8),
            set: Some(FastHashSet::with_capacity_and_hasher(8, FastBuildHasher)),
            heap_bytes: 0,
        };
        let payload = "x".repeat(200);
        let col_str = Column::Flat(
            FlatColumn::try_new(
                FlatData::Utf8(Utf8Data::try_from_slices([payload.as_str()]).unwrap()),
                None,
            )
            .unwrap(),
        );
        // Both values and set have spare capacity -> charges strictly 2x item heap (400), no table doubling.
        let (sp, unsp) = arr_st.estimate_fold_growth(&arr_kind, &[&col_str], 0);
        assert_eq!(sp, 0);
        assert_eq!(unsp, 400);

        // Non-distinct ArrayAgg charges 1x item heap (200) when values has spare capacity.
        let arr_non_distinct_kind = AccKind::ArrayAgg {
            input_type: DataType::Utf8,
            distinct: false,
        };
        let arr_nd = AccState::ArrayAgg {
            seen_any: true,
            values: Vec::with_capacity(8),
            set: None,
            heap_bytes: 0,
        };
        assert_eq!(
            arr_nd.estimate_fold_growth(&arr_non_distinct_kind, &[&col_str], 0),
            (0, 200)
        );
        // Fold into distinct state and verify actual heap_bytes matches 2x item.
        arr_st.fold_row(&arr_kind, &[&col_str], 0).unwrap();
        if let AccState::ArrayAgg { heap_bytes, .. } = arr_st {
            assert_eq!(heap_bytes, 400);
        }
    }

    #[test]
    fn hash_agg_global_distinct_flushes_to_unblock_unspillable_array_agg_and_propagates_finish_err()
    {
        // 1. Global aggregation with both COUNT(DISTINCT v) (spillable) and ARRAY_AGG(tag) (unspillable)
        // under tight memory flushes global distinct sets when unspillable_res hits MemoryLimit.
        let schema = Schema::try_new_arc(vec![
            Field::new("v", DataType::Utf8, false),
            Field::new("tag", DataType::Utf8, false),
        ])
        .unwrap();
        let mut batches = Vec::new();
        for chunk in 0..8usize {
            let n = 64usize;
            let vs: Vec<String> = (0..n)
                .map(|i| format!("distinct-key-{chunk}-{i:0>40}"))
                .collect();
            let tags: Vec<String> = (0..n)
                .map(|i| format!("t-{}", (chunk * n + i) % 16))
                .collect();
            batches.push(
                Batch::try_new_all(
                    Arc::clone(&schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(vs.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(tags.iter().map(String::as_str))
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
        let src = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let (mut ctx, _dir) = test_ctx(96 * 1024);
        ctx.target_partitions = 2;
        let spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(0, "v", DataType::Utf8)),
                    filter: None,
                    output_name: "cd".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ArrayAgg {
                        expr: col_ref(1, "tag", DataType::Utf8),
                        distinct: true,
                    },
                    filter: None,
                    output_name: "tags".to_owned(),
                },
            ],
        };
        let out = execute_hash_agg(&src, &ScanSpec::default(), spec, &ctx).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::I64(8 * 64)
        );
        match out[0].column(1).unwrap().get_scalar(0).unwrap() {
            ScalarValue::List { values, .. } => assert_eq!(values.len(), 16),
            other => panic!("expected list, got {other:?}"),
        }
        assert_eq!(ctx.pool.reserved(), 0);
        assert_eq!(ctx.spill.spilled_bytes(), 0);

        // 2. finish_into_spill_files propagates spill cap failure instead of swallowing it.
        let dir2 = tempfile::tempdir().unwrap();
        let ctx_zero_spill = ExecContext {
            pool: GlobalPool::standalone(1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(dir2.path().to_path_buf(), 0)),
            workers: Arc::new(WorkerPool::new(1).unwrap()),
            batch_size: 8192,
            target_partitions: 1,
            metrics: ExecMetrics::new(),
        };
        let g_schema = Schema::try_new_arc(vec![Field::new("g", DataType::I64, false)]).unwrap();
        let g_batch = Batch::try_new_all(
            Arc::clone(&g_schema),
            vec![Column::Flat(
                FlatColumn::try_new(FlatData::I64(vec![1, 2, 3]), None).unwrap(),
            )],
            3,
        )
        .unwrap();
        let g_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::CountStar,
                filter: None,
                output_name: "c".to_owned(),
            }],
        };
        let mut agg = HashAgg::new(g_spec, Arc::clone(&g_schema), ctx_zero_spill.clone()).unwrap();
        let mut bres = ctx_zero_spill.pool.register("in", false);
        agg.consume(g_batch, &mut bres).unwrap();
        drop(bres);
        let err = agg.finish_into_spill_files().unwrap_err();
        assert!(matches!(err, QueryError::TooLarge));
        assert_eq!(ctx_zero_spill.pool.reserved(), 0);
    }

    #[test]
    fn distinct_count_per_group_stream_tracks_pending_res_and_frees_on_cancel() {
        let row_schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::Utf8, false),
            Field::new("v", DataType::I64, false),
        ])
        .unwrap();
        let gs: Vec<String> = (0..64).map(|i| format!("grp-{i:0>40}")).collect();
        let vs: Vec<i64> = (0..64).collect();
        let batch = Batch::try_new_all(
            Arc::clone(&row_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(gs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vs), None).unwrap()),
            ],
            64,
        )
        .unwrap();
        let (mut ctx, _dir) = test_ctx(512 * 1024);
        ctx.batch_size = 16;

        let src = BatchSource::new(Arc::clone(&row_schema), vec![batch]).unwrap();
        let sorted = src
            .open_partitions(&ScanSpec::default(), &ctx)
            .unwrap()
            .remove(0);
        let mut stream =
            DistinctCountPerGroupStream::new(sorted, &row_schema, vec![DataType::Utf8], &ctx)
                .unwrap();

        // Pull first chunk (16 groups); remaining groups stay in `pending` with `pending_res.size() == pending_bytes`.
        let mut out_res = ctx.pool.register("out", false);
        let first = stream
            .next_batch(&ctx.eval.cancel, Some(&mut out_res))
            .unwrap()
            .unwrap();
        assert_eq!(first.num_rows(), 16);
        assert_eq!(stream.pending_res.size(), stream.pending_bytes);
        assert!(stream.pending_res.size() > 0);
        drop(first);
        out_res.free();

        // Cancelling clears `pending` and frees `pending_res` to 0.
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = stream.next_batch(&cancel, Some(&mut out_res)).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        assert_eq!(stream.pending_bytes, 0);
        assert_eq!(stream.pending_res.size(), 0);
        drop(stream);
        drop(out_res);
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_typed_count_distinct_fixed16_and_utf8_parity_and_spill() {
        assert!(matches!(
            AccKind::CountDistinct(DataType::FixedBytes16).make_state(),
            AccState::CountDistinctFixed16 { .. }
        ));
        assert!(matches!(
            AccKind::CountDistinct(DataType::Utf8).make_state(),
            AccState::CountDistinctUtf8 { .. }
        ));
        assert!(matches!(
            AccKind::CountDistinct(DataType::I64).make_state(),
            AccState::CountDistinct { .. }
        ));

        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("tag", DataType::Utf8, true),
        ])
        .unwrap();

        let mut batches = Vec::new();
        for b_idx in 0..8usize {
            let n = 256usize;
            let mut grps = Vec::with_capacity(n);
            let mut tids = Vec::with_capacity(n);
            let mut tid_valid = Vec::with_capacity(n);
            let mut tags = Vec::with_capacity(n);
            let mut tag_valid = Vec::with_capacity(n);
            for r in 0..n {
                let id = b_idx * n + r;
                let g = if id % 10 < 7 {
                    "hot".to_owned()
                } else {
                    format!("g_{}", id % 25)
                };
                grps.push(g);
                if id.is_multiple_of(17) {
                    tids.push([0u8; 16]);
                    tid_valid.push(false);
                } else {
                    let mut tid = [0u8; 16];
                    tid[..8].copy_from_slice(&((id % 700) as u64).to_le_bytes());
                    tid[8..].copy_from_slice(&0xCAFE_BABEu64.to_le_bytes());
                    tids.push(tid);
                    tid_valid.push(true);
                }
                if id.is_multiple_of(19) {
                    tags.push(String::new());
                    tag_valid.push(false);
                } else {
                    tags.push(format!("distinct-utf8-value-{:04}", id % 650));
                    tag_valid.push(true);
                }
            }
            batches.push(
                Batch::try_new_all(
                    Arc::clone(&schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(grps.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                                Some(Bitmap::from_bools(&tid_valid)),
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(tags.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                Some(Bitmap::from_bools(&tag_valid)),
                            )
                            .unwrap(),
                        ),
                    ],
                    n,
                )
                .unwrap(),
            );
        }

        let src = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let grouped_spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "tid", DataType::FixedBytes16)),
                    filter: None,
                    output_name: "cd_tid".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(2, "tag", DataType::Utf8)),
                    filter: None,
                    output_name: "cd_tag".to_owned(),
                },
            ],
        };

        let to_map = |bs: &[Batch]| -> std::collections::BTreeMap<String, (i64, i64)> {
            let mut m = std::collections::BTreeMap::new();
            for b in bs {
                for r in 0..b.num_rows() {
                    let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected Utf8");
                    };
                    let ScalarValue::I64(c1) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    let ScalarValue::I64(c2) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    assert!(m.insert(g, (c1, c2)).is_none(), "duplicate group");
                }
            }
            m
        };

        // 1-partition unspilled reference
        let (mut ref_ctx, _d1) = test_ctx(16 * 1024 * 1024);
        ref_ctx.target_partitions = 1;
        let expected = to_map(
            &execute_hash_agg(&src, &ScanSpec::default(), grouped_spec.clone(), &ref_ctx).unwrap(),
        );
        assert_eq!(ref_ctx.pool.reserved(), 0);

        // 8-partition parallel tree-reduction combine
        let (mut par_ctx, _d2) = test_ctx(16 * 1024 * 1024);
        par_ctx.workers = Arc::new(WorkerPool::new(4).unwrap());
        par_ctx.target_partitions = 8;
        let actual_par = to_map(
            &execute_hash_agg(&src, &ScanSpec::default(), grouped_spec.clone(), &par_ctx).unwrap(),
        );
        assert_eq!(actual_par, expected);
        assert_eq!(par_ctx.pool.reserved(), 0);
        assert_eq!(par_ctx.spill.spilled_bytes(), 0);

        // Tight 64 KiB pool forcing distinct_spills on FixedBytes16 + Utf8
        let (mut tight_ctx, _d3) = test_ctx(64 * 1024);
        tight_ctx.target_partitions = 2;
        let actual_tight = to_map(
            &execute_hash_agg(&src, &ScanSpec::default(), grouped_spec, &tight_ctx).unwrap(),
        );
        assert_eq!(actual_tight, expected);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);

        // Global CountDistinct under tight 48 KiB pool
        let global_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "tid", DataType::FixedBytes16)),
                    filter: None,
                    output_name: "cd_tid".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(2, "tag", DataType::Utf8)),
                    filter: None,
                    output_name: "cd_tag".to_owned(),
                },
            ],
        };
        let ref_global =
            execute_hash_agg(&src, &ScanSpec::default(), global_spec.clone(), &ref_ctx).unwrap();
        let (mut tight_g_ctx, _d4) = test_ctx(48 * 1024);
        tight_g_ctx.target_partitions = 2;
        let tight_global =
            execute_hash_agg(&src, &ScanSpec::default(), global_spec, &tight_g_ctx).unwrap();
        assert_eq!(
            tight_global[0].column(0).unwrap().get_scalar(0).unwrap(),
            ref_global[0].column(0).unwrap().get_scalar(0).unwrap()
        );
        assert_eq!(
            tight_global[0].column(1).unwrap().get_scalar(0).unwrap(),
            ref_global[0].column(1).unwrap().get_scalar(0).unwrap()
        );
        assert_eq!(tight_g_ctx.pool.reserved(), 0);
        assert_eq!(tight_g_ctx.spill.spilled_bytes(), 0);
    }

    #[test]
    fn hash_agg_direct_in_memory_merge_all_agg_variants() {
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("num", DataType::I64, true),
            Field::new("flt", DataType::F64, true),
            Field::new(
                "dec",
                DataType::Decimal128 {
                    precision: 12,
                    scale: 2,
                },
                true,
            ),
            Field::new("flag", DataType::Bool, true),
            Field::new("tid", DataType::FixedBytes16, true),
            Field::new("txt", DataType::Utf8, true),
            Field::new("tags", DataType::List(Box::new(DataType::Utf8)), true),
            Field::new("ord", DataType::I64, true),
            Field::new("ok", DataType::Bool, false),
        ])
        .unwrap();

        let mut batches = Vec::new();
        for p in 0..8usize {
            let n = 16usize;
            let mut grps = Vec::with_capacity(n);
            let mut nums = Vec::with_capacity(n);
            let mut flts = Vec::with_capacity(n);
            let mut decs = Vec::with_capacity(n);
            let mut flags = Vec::with_capacity(n);
            let mut tids = Vec::with_capacity(n);
            let mut txts = Vec::with_capacity(n);
            let mut ords = Vec::with_capacity(n);
            let mut oks = Vec::with_capacity(n);
            let mut tag_offsets = Vec::with_capacity(n + 1);
            tag_offsets.push(0u32);
            let mut tag_vals = Vec::new();
            for r in 0..n {
                let id = p * n + r;
                // Group "g_sparse" only has ok=true on partitions p >= 4 so earlier partitions have None for FirstByOrder!
                let g = if r == 0 {
                    "g_sparse"
                } else if r % 2 == 0 {
                    "g_even"
                } else {
                    "g_odd"
                };
                grps.push(g);
                nums.push(((id % 9) + 1) as i64);
                flts.push(((id % 11) + 1) as f64 * 0.25);
                decs.push(((id % 7) + 1) as i128 * 100);
                flags.push(id.is_multiple_of(3));
                let mut tid = [0u8; 16];
                tid[0] = (id % 5) as u8;
                tids.push(tid);
                txts.push(format!("v_{}", id % 6));
                ords.push(1000 - id as i64);
                oks.push(!(g == "g_sparse" && p < 4));
                tag_vals.push(format!("t_{}", id % 4));
                tag_offsets.push(tag_vals.len() as u32);
            }
            let tags_col = Column::Flat(
                FlatColumn::try_new(
                    FlatData::List {
                        item_type: DataType::Utf8,
                        offsets: tag_offsets,
                        values: Box::new(Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(tag_vals.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        )),
                    },
                    None,
                )
                .unwrap(),
            );
            batches.push(
                Batch::try_new_all(
                    Arc::clone(&schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(Utf8Data::try_from_slices(grps).unwrap()),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(FlatColumn::try_new(FlatData::I64(nums), None).unwrap()),
                        Column::Flat(FlatColumn::try_new(FlatData::F64(flts), None).unwrap()),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Decimal128 {
                                    values: decs,
                                    precision: 12,
                                    scale: 2,
                                },
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&flags)), None)
                                .unwrap(),
                        ),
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
                                    Utf8Data::try_from_slices(txts.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                        tags_col,
                        Column::Flat(FlatColumn::try_new(FlatData::I64(ords), None).unwrap()),
                        Column::Flat(
                            FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&oks)), None)
                                .unwrap(),
                        ),
                    ],
                    n,
                )
                .unwrap(),
            );
        }

        let ok_filter = col_ref(9, "ok", DataType::Bool);
        let dec_dt = DataType::Decimal128 {
            precision: 12,
            scale: 2,
        };
        let spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt_star".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(1, "num", DataType::I64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "cnt".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "num", DataType::I64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "sum_i64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(2, "flt", DataType::F64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "sum_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(3, "dec", dec_dt.clone())),
                    filter: Some(ok_filter.clone()),
                    output_name: "sum_dec".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(2, "flt", DataType::F64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "sum_cost".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(2, "flt", DataType::F64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "avg_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(3, "dec", dec_dt)),
                    filter: Some(ok_filter.clone()),
                    output_name: "avg_dec".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Min(col_ref(1, "num", DataType::I64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "min_num".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Max(col_ref(1, "num", DataType::I64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "max_num".to_owned(),
                },
                AggExpr {
                    func: AggFunc::BoolOr(col_ref(4, "flag", DataType::Bool)),
                    filter: Some(ok_filter.clone()),
                    output_name: "bool_or".to_owned(),
                },
                AggExpr {
                    func: AggFunc::BoolAnd(col_ref(4, "flag", DataType::Bool)),
                    filter: Some(ok_filter.clone()),
                    output_name: "bool_and".to_owned(),
                },
                AggExpr {
                    func: AggFunc::FirstByOrder {
                        value: col_ref(6, "txt", DataType::Utf8),
                        order_by: vec![SortKey {
                            expr: col_ref(8, "ord", DataType::I64),
                            descending: false,
                            nulls_first: false,
                        }],
                    },
                    filter: Some(ok_filter.clone()),
                    output_name: "first_by_ord".to_owned(),
                },
                AggExpr {
                    func: AggFunc::FirstNonNullByOrder {
                        value: col_ref(6, "txt", DataType::Utf8),
                        order_by: vec![SortKey {
                            expr: col_ref(8, "ord", DataType::I64),
                            descending: false,
                            nulls_first: false,
                        }],
                    },
                    filter: Some(ok_filter.clone()),
                    output_name: "first_nn_by_ord".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(5, "tid", DataType::FixedBytes16)),
                    filter: Some(ok_filter.clone()),
                    output_name: "cd_f16".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(6, "txt", DataType::Utf8)),
                    filter: Some(ok_filter.clone()),
                    output_name: "cd_utf8".to_owned(),
                },
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "num", DataType::I64)),
                    filter: Some(ok_filter.clone()),
                    output_name: "cd_i64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(1, "num", DataType::I64),
                        quantile: 0.5,
                    },
                    filter: Some(ok_filter.clone()),
                    output_name: "approx_p50".to_owned(),
                },
                AggExpr {
                    func: AggFunc::PercentileCont {
                        expr: col_ref(1, "num", DataType::I64),
                        quantile: 0.5,
                    },
                    filter: Some(ok_filter.clone()),
                    output_name: "exact_p50".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ArrayAgg {
                        expr: col_ref(1, "num", DataType::I64),
                        distinct: false,
                    },
                    filter: Some(ok_filter.clone()),
                    output_name: "arr_all".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ArrayAgg {
                        expr: col_ref(1, "num", DataType::I64),
                        distinct: true,
                    },
                    filter: Some(ok_filter),
                    output_name: "arr_dist".to_owned(),
                },
                AggExpr {
                    func: AggFunc::TagUnion(col_ref(
                        7,
                        "tags",
                        DataType::List(Box::new(DataType::Utf8)),
                    )),
                    filter: None,
                    output_name: "tags_u".to_owned(),
                },
            ],
        };

        let src = BatchSource::new(Arc::clone(&schema), batches).unwrap();
        let (mut ctx1, _d1) = test_ctx(16 * 1024 * 1024);
        ctx1.target_partitions = 1;
        let out1 = execute_hash_agg(&src, &ScanSpec::default(), spec.clone(), &ctx1).unwrap();
        assert_eq!(ctx1.pool.reserved(), 0);

        let (mut ctx8, _d8) = test_ctx(16 * 1024 * 1024);
        ctx8.workers = Arc::new(WorkerPool::new(4).unwrap());
        ctx8.target_partitions = 8;
        let out8 = execute_hash_agg(&src, &ScanSpec::default(), spec.clone(), &ctx8).unwrap();
        assert_eq!(ctx8.pool.reserved(), 0);
        assert_eq!(ctx8.spill.spilled_bytes(), 0);

        let normalize_rows =
            |bs: &[Batch]| -> std::collections::BTreeMap<String, Vec<ScalarValue>> {
                let mut m = std::collections::BTreeMap::new();
                for b in bs {
                    for r in 0..b.num_rows() {
                        let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap()
                        else {
                            panic!("expected Utf8 grp");
                        };
                        let mut row = Vec::new();
                        for c in 1..b.columns().len() {
                            let mut sv = b.column(c).unwrap().get_scalar(r).unwrap();
                            if let ScalarValue::List { values, .. } = &mut sv {
                                values.sort_by(|a, b| {
                                    compare_scalars_for_agg(a, b).unwrap_or(Ordering::Equal)
                                });
                            }
                            row.push(sv);
                        }
                        m.insert(g, row);
                    }
                }
                m
            };
        assert_eq!(normalize_rows(&out8), normalize_rows(&out1));

        // Also test global 8-sink parallel tree reduction
        let global_spec = HashAggSpec {
            group_by: vec![],
            aggs: spec.aggs,
        };
        let g1 = execute_hash_agg(&src, &ScanSpec::default(), global_spec.clone(), &ctx1).unwrap();
        let g8 = execute_hash_agg(&src, &ScanSpec::default(), global_spec, &ctx8).unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g8.len(), 1);
        for c in 0..g1[0].columns().len() {
            let mut v1 = g1[0].column(c).unwrap().get_scalar(0).unwrap();
            let mut v8 = g8[0].column(c).unwrap().get_scalar(0).unwrap();
            if let ScalarValue::List { values, .. } = &mut v1 {
                values.sort_by(|a, b| compare_scalars_for_agg(a, b).unwrap_or(Ordering::Equal));
            }
            if let ScalarValue::List { values, .. } = &mut v8 {
                values.sort_by(|a, b| compare_scalars_for_agg(a, b).unwrap_or(Ordering::Equal));
            }
            assert_eq!(v8, v1, "global col {c} mismatch");
        }
        assert_eq!(ctx1.pool.reserved(), 0);
        assert_eq!(ctx8.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_tree_reduction_mid_merge_spill_and_distinct_spills() {
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("tid", DataType::FixedBytes16, false),
            Field::new("val", DataType::I64, false),
        ])
        .unwrap();

        // Build 8 partitions with overlapping groups + large distinct sets so that individually
        // some sinks stay in-memory, while under a 96 KiB combine pool pairs spill mid-merge
        // during tree reduction and trigger distinct_spills.
        let mut sink_batches = Vec::with_capacity(8);
        for p in 0..8usize {
            let n = 180usize;
            let mut grps = Vec::with_capacity(n);
            let mut tids = Vec::with_capacity(n);
            let mut vals = Vec::with_capacity(n);
            for r in 0..n {
                let g_id = (p * 40 + r) % 240;
                grps.push(format!("grp_{g_id:04}"));
                let mut tid = [0u8; 16];
                tid[..8].copy_from_slice(&((p * 70 + r) as u64).to_le_bytes());
                tid[8..].copy_from_slice(&(g_id as u64).to_le_bytes());
                tids.push(tid);
                vals.push(1);
            }
            sink_batches.push(
                Batch::try_new_all(
                    Arc::clone(&schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(
                                    Utf8Data::try_from_slices(grps.iter().map(String::as_str))
                                        .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(FlatColumn::try_new(FlatData::I64(vals), None).unwrap()),
                    ],
                    n,
                )
                .unwrap(),
            );
        }

        let spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountDistinct(col_ref(1, "tid", DataType::FixedBytes16)),
                    filter: None,
                    output_name: "cd".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(2, "val", DataType::I64)),
                    filter: None,
                    output_name: "sum_v".to_owned(),
                },
            ],
        };

        let to_map = |bs: &[Batch]| -> std::collections::BTreeMap<String, (i64, i64)> {
            let mut m = std::collections::BTreeMap::new();
            for b in bs {
                for r in 0..b.num_rows() {
                    let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected Utf8");
                    };
                    let ScalarValue::I64(cd) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    let ScalarValue::I64(s) = b.column(2).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    assert!(m.insert(g, (cd, s)).is_none(), "duplicate group");
                }
            }
            m
        };

        let src = BatchSource::new(Arc::clone(&schema), sink_batches.clone()).unwrap();
        let (mut big_ctx, _d1) = test_ctx(16 * 1024 * 1024);
        big_ctx.target_partitions = 1;
        let expected =
            to_map(&execute_hash_agg(&src, &ScanSpec::default(), spec.clone(), &big_ctx).unwrap());
        assert_eq!(expected.len(), 240);

        // Build 8 sinks under a generous pool so all 8 start `!spilled`, then combine under a tight
        // 80 KiB pool so tree-reduction pairs spill mid-merge and flush distinct_spills.
        let (mut tight_ctx, _d2) = test_ctx(80 * 1024);
        tight_ctx.workers = Arc::new(WorkerPool::new(4).unwrap());
        tight_ctx.target_partitions = 8;

        let mut sinks = Vec::with_capacity(8);
        for (i, b) in sink_batches.into_iter().enumerate() {
            let mut s = HashAgg::new(spec.clone(), Arc::clone(&schema), tight_ctx.clone()).unwrap();
            let mut bres = tight_ctx.pool.register("test_in", false);
            s.consume(b, &mut bres).unwrap();
            bres.free();
            if i == 0 {
                // Force sink 0 to have a spilled distinct slot upfront alongside in-memory peers.
                let _ = s.flush_distinct_slot_idx(0).unwrap();
                s.finish_distinct_slot_idx(0);
            }
            s.finish().unwrap();
            sinks.push(s);
        }

        let actual = to_map(&HashAgg::merge_sinks(sinks, &spec, &schema, &tight_ctx).unwrap());
        assert_eq!(actual, expected);
        assert_eq!(tight_ctx.spill.spilled_bytes(), 0);
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(big_ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_approx_percentile_zero_growth_on_spare_capacity_and_nulls() {
        let sk = DdSketch::with_dense_cap_for_test(512, 1);
        let st = AccState::ApproxPercentile(sk);
        let kind = AccKind::ApproxPercentile {
            input_type: DataType::F64,
            quantile: 0.5,
        };

        let col = Column::Flat(
            FlatColumn::try_new(
                FlatData::F64(vec![0.0, -0.0, 0.0, f64::NAN, f64::INFINITY, 42.0, -42.0]),
                Some(Bitmap::from_bools(&[
                    false, true, true, true, true, true, true,
                ])),
            )
            .unwrap(),
        );
        // Null, -0.0, 0.0, NaN, Inf, and finite pos/neg with spare capacity all estimate (0, 0).
        for row in 0..7 {
            assert_eq!(
                st.estimate_fold_growth(&kind, &[&col], row),
                (0, 0),
                "expected zero growth for row {row}"
            );
        }

        // When pos/neg are full (len == capacity), finite pos/neg return > 0 growth.
        let full_sk = DdSketch::with_dense_cap_for_test(4, 4);
        let full_st = AccState::ApproxPercentile(full_sk);
        assert!(full_st.estimate_fold_growth(&kind, &[&col], 5).0 > 0);
        assert!(full_st.estimate_fold_growth(&kind, &[&col], 6).0 > 0);
        assert_eq!(full_st.estimate_fold_growth(&kind, &[&col], 0), (0, 0));
        assert_eq!(full_st.estimate_fold_growth(&kind, &[&col], 2), (0, 0));

        // Verify finish() shrinks all chunked reservation slack back to exact actual_spillable.
        let schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("v", DataType::F64, false),
        ])
        .unwrap();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![1, 2, 3]), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vec![1.0, 2.0, 3.0]), None).unwrap(),
                ),
            ],
            3,
        )
        .unwrap();
        let (ctx, _dir) = test_ctx(8 * 1024 * 1024);

        // Grouped sink
        let g_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::ApproxPercentileCont {
                    expr: col_ref(1, "v", DataType::F64),
                    quantile: 0.5,
                },
                filter: None,
                output_name: "p50".to_owned(),
            }],
        };
        let mut g_sink = HashAgg::new(g_spec, Arc::clone(&schema), ctx.clone()).unwrap();
        let mut bres = ctx.pool.register("in", false);
        g_sink.consume(batch.clone(), &mut bres).unwrap();
        bres.free();
        assert!(g_sink.res.size() >= g_sink.table.spillable_bytes);
        g_sink.finish().unwrap();
        assert_eq!(g_sink.res.size(), g_sink.table.spillable_bytes);
        let _ = g_sink.into_batches().unwrap();
        assert_eq!(ctx.pool.reserved(), 0);

        // Grouped sink with CountDistinct so `try_grow_chunked` leaves quantum slack until finish()
        let gcd_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "v", DataType::F64)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };
        let mut gcd_sink = HashAgg::new(gcd_spec, Arc::clone(&schema), ctx.clone()).unwrap();
        let mut bres_cd = ctx.pool.register("in_cd", false);
        gcd_sink.consume(batch, &mut bres_cd).unwrap();
        bres_cd.free();
        assert!(gcd_sink.res.size() > gcd_sink.table.spillable_bytes);
        gcd_sink.finish().unwrap();
        assert_eq!(gcd_sink.res.size(), gcd_sink.table.spillable_bytes);
        let _ = gcd_sink.into_batches().unwrap();
        assert_eq!(ctx.pool.reserved(), 0);

        // Global sink with CountDistinct so `can_spill = true`
        let gl_schema = Schema::try_new_arc(vec![Field::new("k", DataType::I64, false)]).unwrap();
        let gl_batch = Batch::try_new_all(
            Arc::clone(&gl_schema),
            vec![Column::Flat(
                FlatColumn::try_new(FlatData::I64(vec![10, 20]), None).unwrap(),
            )],
            2,
        )
        .unwrap();
        let gl_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(0, "k", DataType::I64)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };
        let mut gl_sink = HashAgg::new(gl_spec, gl_schema, ctx.clone()).unwrap();
        let mut bres2 = ctx.pool.register("in2", false);
        gl_sink.consume(gl_batch, &mut bres2).unwrap();
        bres2.free();
        let actual_gl_sp: usize = gl_sink
            .global_states
            .as_ref()
            .unwrap()
            .iter()
            .map(AccState::spillable_heap_bytes)
            .sum();
        assert!(gl_sink.res.size() > actual_gl_sp);
        gl_sink.finish().unwrap();
        assert_eq!(gl_sink.res.size(), actual_gl_sp);
        let _ = gl_sink.into_batches().unwrap();
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_drain_into_empty_combined_above_half_cap_no_spurious_too_large() {
        // Grouped: empty combined + >50%-cap self (unspillable ArrayAgg) and non-empty combined + >50%-cap new group.
        // `cap = 7/4 * unsp_bytes` so `unsp_bytes > cap / 2` (~57% > 50%, double-counting would exceed cap)
        // while still leaving room for global `build_output_batch` alongside `unspillable_res`.
        let unsp_bytes = 1024 * size_of::<KeyAtom>();
        let cap = unsp_bytes * 7 / 4;
        let (ctx, _dir) = test_ctx(cap);

        let g_schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("val", DataType::I64, false),
        ])
        .unwrap();
        let g_spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![AggExpr {
                func: AggFunc::ArrayAgg {
                    expr: col_ref(1, "val", DataType::I64),
                    distinct: false,
                },
                filter: None,
                output_name: "arr".to_owned(),
            }],
        };

        let make_grouped_big = |grp_name: &str| -> HashAgg {
            let mut sink =
                HashAgg::new(g_spec.clone(), Arc::clone(&g_schema), ctx.clone()).unwrap();
            for chunk in 0..10i64 {
                let n = 100usize;
                let grps: Vec<&str> = vec![grp_name; n];
                let vals: Vec<i64> = (chunk * 100..(chunk + 1) * 100).collect();
                let batch = Batch::try_new_all(
                    Arc::clone(&g_schema),
                    vec![
                        Column::Flat(
                            FlatColumn::try_new(
                                FlatData::Utf8(Utf8Data::try_from_slices(grps).unwrap()),
                                None,
                            )
                            .unwrap(),
                        ),
                        Column::Flat(FlatColumn::try_new(FlatData::I64(vals), None).unwrap()),
                    ],
                    n,
                )
                .unwrap();
                let mut bres = ctx.pool.register("in", false);
                sink.consume(batch, &mut bres).unwrap();
                bres.free();
            }
            sink.finish().unwrap();
            assert!(!sink.spilled);
            assert!(sink.unspillable_res.size() > cap / 2);
            sink
        };

        let expected_list = ScalarValue::List {
            item_type: DataType::I64,
            values: (0..1000i64).map(ScalarValue::I64).collect(),
        };

        // 1a) Grouped empty `combined` + >50%-cap `self` (`in_mem.pop()` pops the last element as `combined`).
        let full_g = make_grouped_big("g_big");
        let mut empty_g = HashAgg::new(g_spec.clone(), Arc::clone(&g_schema), ctx.clone()).unwrap();
        empty_g.finish().unwrap();
        let out_g = HashAgg::merge_sinks(vec![full_g, empty_g], &g_spec, &g_schema, &ctx).unwrap();
        assert_eq!(out_g.len(), 1);
        assert_eq!(out_g[0].num_rows(), 1);
        assert_eq!(
            out_g[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::Utf8("g_big".to_owned())
        );
        assert_eq!(
            out_g[0].column(1).unwrap().get_scalar(0).unwrap(),
            expected_list
        );
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);

        // 1b) Grouped non-empty `combined` + >50%-cap new group in `self`.
        let mut small_combined =
            HashAgg::new(g_spec.clone(), Arc::clone(&g_schema), ctx.clone()).unwrap();
        let small_batch = Batch::try_new_all(
            Arc::clone(&g_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(Utf8Data::try_from_slices(["g_small"]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![42]), None).unwrap()),
            ],
            1,
        )
        .unwrap();
        let mut bres = ctx.pool.register("small_in", false);
        small_combined.consume(small_batch, &mut bres).unwrap();
        bres.free();
        small_combined.finish().unwrap();

        let big_self = make_grouped_big("g_big");
        big_self.drain_in_memory_into(&mut small_combined).unwrap();
        let out_g2 = small_combined.into_batches().unwrap();
        let mut g_map = std::collections::BTreeMap::new();
        for b in &out_g2 {
            for r in 0..b.num_rows() {
                let ScalarValue::Utf8(k) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected Utf8");
                };
                let v = b.column(1).unwrap().get_scalar(r).unwrap();
                g_map.insert(k, v);
            }
        }
        assert_eq!(g_map.len(), 2);
        assert_eq!(
            g_map.get("g_small"),
            Some(&ScalarValue::List {
                item_type: DataType::I64,
                values: vec![ScalarValue::I64(42)],
            })
        );
        assert_eq!(g_map.get("g_big"), Some(&expected_list));
        assert_eq!(ctx.spill.spilled_bytes(), 0);
        assert_eq!(ctx.pool.reserved(), 0);

        // 2) Global unspillable `ArrayAgg`: empty `combined` + >50%-cap `self`.
        let arr_schema =
            Schema::try_new_arc(vec![Field::new("val", DataType::I64, false)]).unwrap();
        let arr_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![AggExpr {
                func: AggFunc::ArrayAgg {
                    expr: col_ref(0, "val", DataType::I64),
                    distinct: false,
                },
                filter: None,
                output_name: "arr".to_owned(),
            }],
        };
        let mut full_arr =
            HashAgg::new(arr_spec.clone(), Arc::clone(&arr_schema), ctx.clone()).unwrap();
        for chunk in 0..10i64 {
            let vals: Vec<i64> = (chunk * 100..(chunk + 1) * 100).collect();
            let batch = Batch::try_new_all(
                Arc::clone(&arr_schema),
                vec![Column::Flat(
                    FlatColumn::try_new(FlatData::I64(vals), None).unwrap(),
                )],
                100,
            )
            .unwrap();
            let mut bres = ctx.pool.register("arr_in", false);
            full_arr.consume(batch, &mut bres).unwrap();
            bres.free();
        }
        full_arr.finish().unwrap();
        assert!(full_arr.unspillable_res.size() > cap / 2);

        let mut empty_arr =
            HashAgg::new(arr_spec.clone(), Arc::clone(&arr_schema), ctx.clone()).unwrap();
        empty_arr.finish().unwrap();
        let out_arr =
            HashAgg::merge_sinks(vec![full_arr, empty_arr], &arr_spec, &arr_schema, &ctx).unwrap();
        assert_eq!(out_arr.len(), 1);
        assert_eq!(
            out_arr[0].column(0).unwrap().get_scalar(0).unwrap(),
            expected_list
        );
        assert_eq!(ctx.pool.reserved(), 0);

        // 3) Global unspillable `PercentileCont`: empty `combined` + >50%-cap `self`.
        let pct_cap = 96 * 1024;
        let (pct_ctx, _pct_dir) = test_ctx(pct_cap);
        let pct_schema = Schema::try_new_arc(vec![Field::new("v", DataType::F64, false)]).unwrap();
        let pct_spec = HashAggSpec {
            group_by: vec![],
            aggs: vec![AggExpr {
                func: AggFunc::PercentileCont {
                    expr: col_ref(0, "v", DataType::F64),
                    quantile: 0.5,
                },
                filter: None,
                output_name: "p50".to_owned(),
            }],
        };
        let mut full_pct =
            HashAgg::new(pct_spec.clone(), Arc::clone(&pct_schema), pct_ctx.clone()).unwrap();
        for chunk in 0..15usize {
            let vals: Vec<f64> = (chunk * 500..(chunk + 1) * 500).map(|i| i as f64).collect();
            let batch = Batch::try_new_all(
                Arc::clone(&pct_schema),
                vec![Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vals), None).unwrap(),
                )],
                500,
            )
            .unwrap();
            let mut bres = pct_ctx.pool.register("pct_in", false);
            full_pct.consume(batch, &mut bres).unwrap();
            bres.free();
        }
        full_pct.finish().unwrap();
        assert!(full_pct.unspillable_res.size() > pct_cap / 2);

        let mut empty_pct =
            HashAgg::new(pct_spec.clone(), Arc::clone(&pct_schema), pct_ctx.clone()).unwrap();
        empty_pct.finish().unwrap();
        let out_pct =
            HashAgg::merge_sinks(vec![full_pct, empty_pct], &pct_spec, &pct_schema, &pct_ctx)
                .unwrap();
        assert_eq!(out_pct.len(), 1);
        assert_eq!(
            out_pct[0].column(0).unwrap().get_scalar(0).unwrap(),
            ScalarValue::F64(3749.5)
        );
        assert_eq!(pct_ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_drain_into_spilled_combined_flushes_large_unspilled_distinct_slot() {
        let cap = 64 * 1024;
        let (ctx, _dir) = test_ctx(cap);
        let schema = Schema::try_new_arc(vec![
            Field::new("grp", DataType::Utf8, false),
            Field::new("tid", DataType::FixedBytes16, true),
        ])
        .unwrap();
        let spec = HashAggSpec {
            group_by: vec![("grp".to_owned(), col_ref(0, "grp", DataType::Utf8))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "tid", DataType::FixedBytes16)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };

        // Build the in-memory sink FIRST while it is the sole spillable consumer (full 64 KiB
        // `spill_share`), holding 1650 unique FixedBytes16 values (~43 KiB) without spilling.
        // Then `build_partial_batch` (~26.4 KiB) exceeds the 64 KiB cap unless flushed to distinct_spills.
        let mut in_mem = HashAgg::new(spec.clone(), Arc::clone(&schema), ctx.clone()).unwrap();
        let mut idx = 0usize;
        while idx < 1650 {
            let n = (1650 - idx).min(100);
            let grps = vec!["big"; n];
            let tids: Vec<[u8; 16]> = (idx..idx + n)
                .map(|v| {
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&(v as u64).to_le_bytes());
                    b
                })
                .collect();
            let batch = Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(grps).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(tids)),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();
            let mut bres = ctx.pool.register("in_mem_in", false);
            in_mem.consume(batch, &mut bres).unwrap();
            bres.free();
            idx += n;
        }
        in_mem.finish().unwrap();
        assert!(!in_mem.spilled);
        assert!(!in_mem.any_distinct_spilled());
        assert!(in_mem.res.size() > cap / 2);

        // Spill `combined` using 800 groups with NULL `tid`s so `combined.spilled == true`
        // while `combined.distinct_spills[0]` remains unspilled.
        let mut combined = HashAgg::new(spec, Arc::clone(&schema), ctx.clone()).unwrap();
        for chunk in 0..8usize {
            let n = 100usize;
            let grps: Vec<String> = (chunk * 100..(chunk + 1) * 100)
                .map(|r| format!("c_{r:04}"))
                .collect();
            let batch = Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(
                                Utf8Data::try_from_slices(grps.iter().map(String::as_str)).unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::FixedBytes16(cetra_column::FixedBytes::from(vec![
                                [0u8; 16];
                                n
                            ])),
                            Some(Bitmap::new_zeroed(n)),
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();
            let mut bres = ctx.pool.register("comb_in", false);
            combined.consume(batch, &mut bres).unwrap();
            bres.free();
        }
        combined.finish().unwrap();
        assert!(combined.spilled);
        assert!(!combined.any_distinct_spilled());

        in_mem.drain_in_memory_into(&mut combined).unwrap();
        assert!(combined.any_distinct_spilled());

        let out = combined.into_batches().unwrap();
        let mut map = std::collections::BTreeMap::new();
        for b in &out {
            for r in 0..b.num_rows() {
                let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected Utf8");
                };
                let ScalarValue::I64(cd) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                    panic!("expected I64");
                };
                assert!(map.insert(g, cd).is_none(), "duplicate group");
            }
        }
        assert_eq!(map.len(), 801);
        assert_eq!(map.get("big"), Some(&1650));
        for r in 0..800 {
            assert_eq!(map.get(&format!("c_{r:04}")), Some(&0));
        }
        assert_eq!(ctx.pool.reserved(), 0);
    }

    fn run_hash_agg_batches(
        spec: &HashAggSpec,
        schema: &Arc<Schema>,
        batches: &[Batch],
        ctx: &ExecContext,
    ) -> Result<Vec<Batch>, QueryError> {
        let mut sink = HashAgg::new(spec.clone(), Arc::clone(schema), ctx.clone())?;
        for batch in batches {
            let mut bres = ctx.pool.register("test_in", false);
            let res = sink.consume(batch.clone(), &mut bres);
            bres.free();
            res?;
        }
        sink.finish()?;
        sink.into_batches()
    }

    fn scalar_test_sort_key(sv: &ScalarValue) -> String {
        match sv {
            ScalarValue::Null(_) => "0:null".to_owned(),
            ScalarValue::Bool(b) => format!("1:{b}"),
            ScalarValue::I64(v) => format!("2:{v:020}"),
            ScalarValue::F64(v) => format!("3:{:016x}", f64_canonical_bits(*v)),
            ScalarValue::Decimal128 { value, scale, .. } => format!("4:{value}:{scale}"),
            ScalarValue::TimestampNs { value, utc } => format!("5:{value}:{utc}"),
            ScalarValue::Utf8(s) => format!("6:{s}"),
            other => format!("9:{other:?}"),
        }
    }

    fn collect_agg_rows(batches: &[Batch]) -> Vec<Vec<ScalarValue>> {
        let mut rows = Vec::new();
        for b in batches {
            for r in 0..b.num_rows() {
                let row: Vec<ScalarValue> = (0..b.columns().len())
                    .map(|c| b.column(c).unwrap().get_scalar(r).unwrap())
                    .collect();
                rows.push(row);
            }
        }
        rows.sort_by_key(|r| r.iter().map(scalar_test_sort_key).collect::<Vec<_>>());
        rows
    }

    fn with_forced_row_fallback(spec: &HashAggSpec) -> HashAggSpec {
        let mut fallback = spec.clone();
        if let Some(first) = fallback.aggs.first_mut() {
            first.filter = Some(Expr::Literal(ScalarValue::Bool(true)));
        }
        fallback
    }

    #[test]
    fn hash_single_helpers_match_hash_cols_row_and_hash_atoms() {
        use cetra_column::{DictColumn, RleColumn};

        // Null
        let null_col = Column::Flat(FlatColumn::try_new(FlatData::Null(2), None).unwrap());
        assert_eq!(hash_single_null(), hash_cols_row(&[&null_col], 0, 0));
        assert_eq!(hash_single_null(), hash_atoms(&[KeyAtom::Null], 0));

        // I64 (Flat + Rle + Const + nullable)
        let i64_vals = [0i64, -1, 42, i64::MIN, i64::MAX];
        let i64_col = Column::Flat(
            FlatColumn::try_new(
                FlatData::I64(i64_vals.to_vec()),
                Some(Bitmap::from_bools(&[true, false, true, true, true])),
            )
            .unwrap(),
        );
        for (row, &v) in i64_vals.iter().enumerate() {
            if row == 1 {
                assert_eq!(hash_single_null(), hash_cols_row(&[&i64_col], row, 0));
            } else {
                assert_eq!(hash_single_i64(v), hash_cols_row(&[&i64_col], row, 0));
                assert_eq!(hash_single_i64(v), hash_atoms(&[KeyAtom::I64(v)], 0));
            }
        }

        // TimestampNs
        let ts_vals = [0i64, 1_700_000_000_000_000_000, i64::MIN, i64::MAX];
        let ts_col = Column::Flat(
            FlatColumn::try_new(
                FlatData::TimestampNs {
                    values: ts_vals.to_vec(),
                    utc: true,
                },
                None,
            )
            .unwrap(),
        );
        for (row, &v) in ts_vals.iter().enumerate() {
            assert_eq!(hash_single_i64(v), hash_cols_row(&[&ts_col], row, 0));
            assert_eq!(
                hash_single_i64(v),
                hash_atoms(&[KeyAtom::TimestampNs(v)], 0)
            );
        }

        // Utf8 (empty, ASCII, multi-byte UTF-8, embedded NUL) across Flat/Dict/Rle
        let strs = ["", "gpt-4o", "claude-3-5-sonnet", "🚀 café 日本語", "a\0b"];
        let utf8_dict = Column::Dict(
            DictColumn::try_new(
                FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(strs).unwrap()),
                    Some(Bitmap::from_bools(&[true, true, true, true, false])),
                )
                .unwrap(),
                vec![0, 1, 2, 3, 4, 1],
                Some(Bitmap::from_bools(&[true, false, true, true, true, true])),
            )
            .unwrap(),
        );
        for row in 0..6 {
            let expected = hash_cols_row(&[&utf8_dict], row, 0);
            if row == 1 || row == 4 {
                assert_eq!(hash_single_null(), expected);
            } else {
                let code = match row {
                    0 => 0,
                    2 => 2,
                    3 => 3,
                    5 => 1,
                    _ => unreachable!(),
                };
                assert_eq!(hash_single_utf8(strs[code]), expected);
                assert_eq!(
                    hash_single_utf8(strs[code]),
                    hash_atoms(&[KeyAtom::Utf8(strs[code].to_owned())], 0)
                );
            }
        }

        let rle_utf8 = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(["alpha", "🚀 café"]).unwrap()),
                    None,
                )
                .unwrap(),
                vec![2, 4],
            )
            .unwrap(),
        );
        assert_eq!(hash_single_utf8("alpha"), hash_cols_row(&[&rle_utf8], 0, 0));
        assert_eq!(
            hash_single_utf8("🚀 café"),
            hash_cols_row(&[&rle_utf8], 3, 0)
        );
    }

    #[test]
    fn hash_agg_vectorized_batch_matches_row_fallback_all_encodings() {
        use cetra_column::{DictColumn, RleColumn};

        let (ctx, _dir) = test_ctx(16 * 1024 * 1024);

        // 8 raw rows exercising nulls, floats, integers, Dict/Rle/Flat/Const/FlatData::Null
        let dict_grp = Column::Dict(
            DictColumn::try_new(
                FlatColumn::try_new(
                    FlatData::Utf8(
                        Utf8Data::try_from_slices(["gpt-4o", "claude", "ignored"]).unwrap(),
                    ),
                    Some(Bitmap::from_bools(&[true, true, false])),
                )
                .unwrap(),
                vec![0, 1, 0, 2, 1, 0, 2, 1],
                Some(Bitmap::from_bools(&[
                    true, true, false, true, true, true, true, true,
                ])),
            )
            .unwrap(),
        );
        let flat_ts_grp = Column::Flat(
            FlatColumn::try_new(
                FlatData::TimestampNs {
                    values: vec![100, 200, 100, 300, 200, 100, 300, 200],
                    utc: true,
                },
                Some(Bitmap::from_bools(&[
                    true, true, false, true, true, true, true, true,
                ])),
            )
            .unwrap(),
        );
        let flat_i64_grp = Column::Flat(
            FlatColumn::try_new(
                FlatData::I64(vec![10, 20, 10, 30, 20, 10, 30, 20]),
                Some(Bitmap::from_bools(&[
                    true, true, false, true, true, true, true, true,
                ])),
            )
            .unwrap(),
        );
        let rle_ts_grp = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::TimestampNs {
                        values: vec![1000, 2000, 3000],
                        utc: false,
                    },
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
                vec![3, 5, 8],
            )
            .unwrap(),
        );
        let rle_i64_grp = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::I64(vec![7, 8, 9]),
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
                vec![2, 5, 8],
            )
            .unwrap(),
        );
        let rle_utf8_grp = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(["", "prod", "eval"]).unwrap()),
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
                vec![3, 6, 8],
            )
            .unwrap(),
        );
        let const_utf8_grp = Column::try_new_const(ScalarValue::Utf8("shared".into()), 8).unwrap();
        let const_null_grp = Column::try_new_const(ScalarValue::Null(DataType::Utf8), 8).unwrap();

        let grp_variants: Vec<(&str, DataType, Column)> = vec![
            ("dict_utf8", DataType::Utf8, dict_grp),
            ("flat_ts", DataType::TimestampNs { utc: true }, flat_ts_grp),
            ("flat_i64", DataType::I64, flat_i64_grp),
            ("rle_ts", DataType::TimestampNs { utc: false }, rle_ts_grp),
            ("rle_i64", DataType::I64, rle_i64_grp),
            ("rle_utf8", DataType::Utf8, rle_utf8_grp),
            ("const_utf8", DataType::Utf8, const_utf8_grp),
            ("const_null", DataType::Utf8, const_null_grp),
        ];

        // Value columns covering Flat, Dict, Rle, Const, and FlatData::Null
        let flat_i64_val = Column::Flat(
            FlatColumn::try_new(
                FlatData::I64(vec![10, 20, 30, 40, 50, 60, 70, 80]),
                Some(Bitmap::from_bools(&[
                    true, false, true, true, true, false, true, true,
                ])),
            )
            .unwrap(),
        );
        let rle_i64_val = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::I64(vec![5, 99, 15]),
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
                vec![3, 5, 8],
            )
            .unwrap(),
        );
        let flat_f64_val = Column::Flat(
            FlatColumn::try_new(
                FlatData::F64(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]),
                Some(Bitmap::from_bools(&[
                    true, true, false, true, true, true, false, true,
                ])),
            )
            .unwrap(),
        );
        let rle_f64_val = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(
                    FlatData::F64(vec![0.25, 0.0, 1.5]),
                    Some(Bitmap::from_bools(&[true, false, true])),
                )
                .unwrap(),
                vec![3, 5, 8],
            )
            .unwrap(),
        );
        let dict_f64_val = Column::Dict(
            DictColumn::try_new(
                FlatColumn::try_new(
                    FlatData::F64(vec![1.25, 2.5, 9.9]),
                    Some(Bitmap::from_bools(&[true, true, false])),
                )
                .unwrap(),
                vec![0, 1, 2, 0, 1, 0, 2, 1],
                Some(Bitmap::from_bools(&[
                    true, true, true, false, true, true, true, true,
                ])),
            )
            .unwrap(),
        );
        let const_i64_val = Column::try_new_const(ScalarValue::I64(12), 8).unwrap();
        let const_null_val = Column::try_new_const(ScalarValue::Null(DataType::F64), 8).unwrap();
        let flat_null_val = Column::Flat(FlatColumn::try_new(FlatData::Null(8), None).unwrap());

        let selections = [
            Selection::All,
            Selection::Mask(Bitmap::from_bools(&[
                true, false, true, true, false, true, true, false,
            ])),
            // Non-monotonic Selection::Indices
            Selection::Indices(vec![5, 1, 4, 0, 2, 7]),
        ];

        for (grp_name, grp_dt, grp_col) in &grp_variants {
            let schema = Schema::try_new_arc(vec![
                Field::new(*grp_name, grp_dt.clone(), true),
                Field::new("flat_i64", DataType::I64, true),
                Field::new("rle_i64", DataType::I64, true),
                Field::new("flat_f64", DataType::F64, true),
                Field::new("rle_f64", DataType::F64, true),
                Field::new("dict_f64", DataType::F64, true),
                Field::new("const_i64", DataType::I64, false),
                Field::new("const_null", DataType::F64, true),
                Field::new("flat_null", DataType::Null, true),
            ])
            .unwrap();

            let aggs = vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "c_star".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(8, "flat_null", DataType::Null)),
                    filter: None,
                    output_name: "c_flat_null".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(7, "const_null", DataType::F64)),
                    filter: None,
                    output_name: "c_const_null".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(4, "rle_f64", DataType::F64)),
                    filter: None,
                    output_name: "c_rle".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Count(col_ref(5, "dict_f64", DataType::F64)),
                    filter: None,
                    output_name: "c_dict".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "flat_i64", DataType::I64)),
                    filter: None,
                    output_name: "sum_i64_flat".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(2, "rle_i64", DataType::I64)),
                    filter: None,
                    output_name: "sum_i64_rle".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(3, "flat_f64", DataType::F64)),
                    filter: None,
                    output_name: "sum_f64_flat".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(4, "rle_f64", DataType::F64)),
                    filter: None,
                    output_name: "cost_rle_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(5, "dict_f64", DataType::F64)),
                    filter: None,
                    output_name: "cost_dict_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::SumCostDecimal(col_ref(6, "const_i64", DataType::I64)),
                    filter: None,
                    output_name: "cost_const_i64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(3, "flat_f64", DataType::F64)),
                    filter: None,
                    output_name: "avg_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Avg(col_ref(2, "rle_i64", DataType::I64)),
                    filter: None,
                    output_name: "avg_i64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(5, "dict_f64", DataType::F64),
                        quantile: 0.9,
                    },
                    filter: None,
                    output_name: "p90_f64".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(1, "flat_i64", DataType::I64),
                        quantile: 0.5,
                    },
                    filter: None,
                    output_name: "p50_i64".to_owned(),
                },
            ];

            for sel in &selections {
                let batch = Batch::try_new(
                    Arc::clone(&schema),
                    vec![
                        grp_col.clone(),
                        flat_i64_val.clone(),
                        rle_i64_val.clone(),
                        flat_f64_val.clone(),
                        rle_f64_val.clone(),
                        dict_f64_val.clone(),
                        const_i64_val.clone(),
                        const_null_val.clone(),
                        flat_null_val.clone(),
                    ],
                    8,
                    sel.clone(),
                )
                .unwrap();

                // Grouped mode parity
                let grouped_spec = HashAggSpec {
                    group_by: vec![((*grp_name).to_owned(), col_ref(0, grp_name, grp_dt.clone()))],
                    aggs: aggs.clone(),
                };
                let fast_grouped = run_hash_agg_batches(
                    &grouped_spec,
                    &schema,
                    &[batch.clone(), batch.clone()],
                    &ctx,
                )
                .unwrap();
                let slow_grouped = run_hash_agg_batches(
                    &with_forced_row_fallback(&grouped_spec),
                    &schema,
                    &[batch.clone(), batch.clone()],
                    &ctx,
                )
                .unwrap();
                assert_eq!(
                    collect_agg_rows(&fast_grouped),
                    collect_agg_rows(&slow_grouped),
                    "grouped mismatch for {grp_name} with {sel:?}"
                );

                // Global mode parity
                let global_spec = HashAggSpec {
                    group_by: vec![],
                    aggs: aggs.clone(),
                };
                let fast_global = run_hash_agg_batches(
                    &global_spec,
                    &schema,
                    &[batch.clone(), batch.clone()],
                    &ctx,
                )
                .unwrap();
                let slow_global = run_hash_agg_batches(
                    &with_forced_row_fallback(&global_spec),
                    &schema,
                    &[batch.clone(), batch],
                    &ctx,
                )
                .unwrap();
                assert_eq!(
                    collect_agg_rows(&fast_global),
                    collect_agg_rows(&slow_global),
                    "global mismatch for {grp_name} with {sel:?}"
                );
            }
        }
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_vectorized_rle_lazy_cost_decimal_ignores_filtered_out_nan() {
        use cetra_column::RleColumn;
        let (ctx, _dir) = test_ctx(4 * 1024 * 1024);
        let schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("cost", DataType::F64, false),
        ])
        .unwrap();
        let grp = Column::Flat(
            FlatColumn::try_new(FlatData::I64(vec![1, 1, 1, 1, 1, 1, 1, 1]), None).unwrap(),
        );
        // Run 0 (rows 0..3) is NaN, Run 1 (rows 3..6) is 0.25, Run 2 (rows 6..8) is +inf.
        let cost = Column::Rle(
            RleColumn::try_new(
                FlatColumn::try_new(FlatData::F64(vec![f64::NAN, 0.25, f64::INFINITY]), None)
                    .unwrap(),
                vec![3, 6, 8],
            )
            .unwrap(),
        );
        let mask_batch = Batch::try_new(
            Arc::clone(&schema),
            vec![grp.clone(), cost.clone()],
            8,
            Selection::Mask(Bitmap::from_bools(&[
                false, false, false, true, false, false, false, false,
            ])),
        )
        .unwrap();
        let non_mono_batch = Batch::try_new(
            Arc::clone(&schema),
            vec![grp, cost],
            8,
            Selection::Indices(vec![5, 3, 4]),
        )
        .unwrap();

        let grouped_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::SumCostDecimal(col_ref(1, "cost", DataType::F64)),
                filter: None,
                output_name: "total".to_owned(),
            }],
        };
        let global_spec = HashAggSpec {
            group_by: vec![],
            aggs: grouped_spec.aggs.clone(),
        };

        for spec in [&grouped_spec, &global_spec] {
            let out_mask =
                run_hash_agg_batches(spec, &schema, std::slice::from_ref(&mask_batch), &ctx)
                    .unwrap();
            let col_idx = usize::from(!spec.group_by.is_empty());
            assert_eq!(
                out_mask[0].column(col_idx).unwrap().get_scalar(0).unwrap(),
                ScalarValue::Decimal128 {
                    value: 250_000_000_000_000_000,
                    precision: COST_DECIMAL_PRECISION,
                    scale: COST_DECIMAL_SCALE,
                }
            );
            let out_nm =
                run_hash_agg_batches(spec, &schema, std::slice::from_ref(&non_mono_batch), &ctx)
                    .unwrap();
            assert_eq!(
                out_nm[0].column(col_idx).unwrap().get_scalar(0).unwrap(),
                ScalarValue::Decimal128 {
                    value: 750_000_000_000_000_000,
                    precision: COST_DECIMAL_PRECISION,
                    scale: COST_DECIMAL_SCALE,
                }
            );
        }
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_vectorized_batch_preserves_spill_and_oom_under_tight_pool() {
        // 1. Mid-batch group resolution fallback + spill under tight pool (64 KiB)
        let (tight_ctx, _dir1) = test_ctx(64 * 1024);
        let (big_ctx, _dir2) = test_ctx(16 * 1024 * 1024);
        let schema = Schema::try_new_arc(vec![
            Field::new("model", DataType::Utf8, false),
            Field::new("lat", DataType::F64, false),
        ])
        .unwrap();
        let names: Vec<String> = (0..600)
            .map(|i| format!("model_{i:04}_padding_key"))
            .collect();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Utf8(
                            Utf8Data::try_from_slices(names.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::F64((0..600).map(|i| (i % 50) as f64 + 1.0).collect()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            600,
        )
        .unwrap();
        // Force Dict(Utf8) via DictColumn over the 600 unique names so fast path resolves groups.
        let dict_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Dict(
                    cetra_column::DictColumn::try_new(
                        FlatColumn::try_new(
                            FlatData::Utf8(
                                Utf8Data::try_from_slices(names.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                        (0..600).map(|i| i as u32).collect(),
                        None,
                    )
                    .unwrap(),
                ),
                batch.columns()[1].as_ref().clone(),
            ],
            600,
        )
        .unwrap();

        let grouped_spec = HashAggSpec {
            group_by: vec![("model".to_owned(), col_ref(0, "model", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt".to_owned(),
                },
                AggExpr {
                    func: AggFunc::ApproxPercentileCont {
                        expr: col_ref(1, "lat", DataType::F64),
                        quantile: 0.5,
                    },
                    filter: None,
                    output_name: "p50".to_owned(),
                },
            ],
        };
        let tight_out = run_hash_agg_batches(
            &grouped_spec,
            &schema,
            std::slice::from_ref(&dict_batch),
            &tight_ctx,
        )
        .unwrap();
        let big_out =
            run_hash_agg_batches(&grouped_spec, &schema, &[dict_batch], &big_ctx).unwrap();
        assert_eq!(collect_agg_rows(&tight_out), collect_agg_rows(&big_out));
        assert_eq!(tight_ctx.pool.reserved(), 0);
        assert_eq!(big_ctx.pool.reserved(), 0);

        // 2. Grouped ApproxPercentile pre-reservation fallback with 2 groups in 96 KiB pool
        // (2 * MAX_DDSKETCH_HEAP_BYTES = ~131 KiB > 96 KiB cap, while actual 2-bucket sketches fit easily)
        let (tight_p_ctx, _dir3) = test_ctx(96 * 1024);
        let small_batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Dict(
                    cetra_column::DictColumn::try_new(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(["g1", "g2"]).unwrap()),
                            None,
                        )
                        .unwrap(),
                        vec![0, 1, 0, 1],
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(FlatData::F64(vec![10.0, 20.0, 10.0, 20.0]), None).unwrap(),
                ),
            ],
            4,
        )
        .unwrap();
        let tight_p_out = run_hash_agg_batches(
            &grouped_spec,
            &schema,
            std::slice::from_ref(&small_batch),
            &tight_p_ctx,
        )
        .unwrap();
        let big_p_out = run_hash_agg_batches(
            &grouped_spec,
            &schema,
            std::slice::from_ref(&small_batch),
            &big_ctx,
        )
        .unwrap();
        assert_eq!(collect_agg_rows(&tight_p_out), collect_agg_rows(&big_p_out));
        assert_eq!(tight_p_ctx.pool.reserved(), 0);

        // 3. Global ApproxPercentile pre-reservation fallback in 16 KiB pool (< MAX_DDSKETCH_HEAP_BYTES)
        let (tiny_g_ctx, _dir4) = test_ctx(16 * 1024);
        let global_spec = HashAggSpec {
            group_by: vec![],
            aggs: grouped_spec.aggs,
        };
        let tiny_g_out = run_hash_agg_batches(
            &global_spec,
            &schema,
            std::slice::from_ref(&small_batch),
            &tiny_g_ctx,
        )
        .unwrap();
        let big_g_out =
            run_hash_agg_batches(&global_spec, &schema, &[small_batch], &big_ctx).unwrap();
        assert_eq!(collect_agg_rows(&tiny_g_out), collect_agg_rows(&big_g_out));
        assert_eq!(tiny_g_ctx.pool.reserved(), 0);
        assert_eq!(big_ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_vectorized_sum_cost_decimal_rejects_nan_inf_and_overflow() {
        use cetra_column::{DictColumn, RleColumn};
        let (ctx, _dir) = test_ctx(4 * 1024 * 1024);
        let schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("v", DataType::F64, false),
        ])
        .unwrap();
        let grp = Column::Flat(FlatColumn::try_new(FlatData::I64(vec![1, 1]), None).unwrap());

        let bad_cols = vec![
            Column::Flat(FlatColumn::try_new(FlatData::F64(vec![0.1, f64::NAN]), None).unwrap()),
            Column::Flat(
                FlatColumn::try_new(FlatData::F64(vec![0.1, f64::INFINITY]), None).unwrap(),
            ),
            Column::Flat(
                FlatColumn::try_new(FlatData::F64(vec![0.1, f64::NEG_INFINITY]), None).unwrap(),
            ),
            Column::Flat(FlatColumn::try_new(FlatData::F64(vec![6e19, 6e19]), None).unwrap()),
            Column::Rle(
                RleColumn::try_new(
                    FlatColumn::try_new(FlatData::F64(vec![f64::NAN]), None).unwrap(),
                    vec![2],
                )
                .unwrap(),
            ),
            Column::Dict(
                DictColumn::try_new(
                    FlatColumn::try_new(FlatData::F64(vec![f64::INFINITY]), None).unwrap(),
                    vec![0, 0],
                    None,
                )
                .unwrap(),
            ),
            Column::try_new_const(ScalarValue::F64(f64::NAN), 2).unwrap(),
        ];

        let grouped_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::SumCostDecimal(col_ref(1, "v", DataType::F64)),
                filter: None,
                output_name: "sum_cost".to_owned(),
            }],
        };
        let global_spec = HashAggSpec {
            group_by: vec![],
            aggs: grouped_spec.aggs.clone(),
        };

        for bad_col in bad_cols {
            let batch =
                Batch::try_new_all(Arc::clone(&schema), vec![grp.clone(), bad_col], 2).unwrap();
            for spec in [&grouped_spec, &global_spec] {
                let fast_err =
                    run_hash_agg_batches(spec, &schema, std::slice::from_ref(&batch), &ctx)
                        .unwrap_err()
                        .to_string();
                let slow_err = run_hash_agg_batches(
                    &with_forced_row_fallback(spec),
                    &schema,
                    std::slice::from_ref(&batch),
                    &ctx,
                )
                .unwrap_err()
                .to_string();
                assert_eq!(fast_err, slow_err);
            }
        }

        // Integer sum overflow parity
        let i_schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::I64, false),
            Field::new("n", DataType::I64, false),
        ])
        .unwrap();
        let i_batch = Batch::try_new_all(
            Arc::clone(&i_schema),
            vec![
                grp,
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![i64::MAX, 1]), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let i_spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::I64))],
            aggs: vec![AggExpr {
                func: AggFunc::Sum(col_ref(1, "n", DataType::I64)),
                filter: None,
                output_name: "s".to_owned(),
            }],
        };
        let fast_i_err =
            run_hash_agg_batches(&i_spec, &i_schema, std::slice::from_ref(&i_batch), &ctx)
                .unwrap_err()
                .to_string();
        let slow_i_err = run_hash_agg_batches(
            &with_forced_row_fallback(&i_spec),
            &i_schema,
            &[i_batch],
            &ctx,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(fast_i_err, slow_i_err);
        assert!(fast_i_err.contains("integer sum overflow"));
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_vectorized_large_shared_dict_skips_dense_cache() {
        use cetra_column::DictColumn;
        let (ctx, _dir) = test_ctx(8 * 1024 * 1024);
        let dict_len = MAX_DICT_CACHE_LEN + 1;
        let dict_strs: Vec<String> = (0..dict_len).map(|i| format!("m_{i:05}")).collect();
        let dict_values = Arc::new(
            FlatColumn::try_new(
                FlatData::Utf8(
                    Utf8Data::try_from_slices(dict_strs.iter().map(String::as_str)).unwrap(),
                ),
                None,
            )
            .unwrap(),
        );
        let codes = vec![0u32, 1, 0, (dict_len - 1) as u32, 1];
        let schema = Schema::try_new_arc(vec![
            Field::new("model", DataType::Utf8, false),
            Field::new("tok", DataType::I64, false),
        ])
        .unwrap();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![
                Column::Dict(DictColumn::try_new_shared(dict_values, codes, None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(FlatData::I64(vec![10, 20, 30, 40, 50]), None).unwrap(),
                ),
            ],
            5,
        )
        .unwrap();
        let spec = HashAggSpec {
            group_by: vec![("model".to_owned(), col_ref(0, "model", DataType::Utf8))],
            aggs: vec![
                AggExpr {
                    func: AggFunc::CountStar,
                    filter: None,
                    output_name: "cnt".to_owned(),
                },
                AggExpr {
                    func: AggFunc::Sum(col_ref(1, "tok", DataType::I64)),
                    filter: None,
                    output_name: "sum_tok".to_owned(),
                },
            ],
        };
        let out = run_hash_agg_batches(&spec, &schema, std::slice::from_ref(&batch), &ctx).unwrap();
        let fallback_out =
            run_hash_agg_batches(&with_forced_row_fallback(&spec), &schema, &[batch], &ctx)
                .unwrap();
        assert_eq!(collect_agg_rows(&out), collect_agg_rows(&fallback_out));
        assert_eq!(ctx.pool.reserved(), 0);
    }

    #[test]
    fn hash_agg_multi_worker_staggered_start_preserves_fair_spill_headroom() {
        let schema = Schema::try_new_arc(vec![
            Field::new("g", DataType::Utf8, false),
            Field::new("dv", DataType::I64, true),
        ])
        .unwrap();
        let mk_batch = |groups: Vec<String>, vals: Vec<Option<i64>>| -> Batch {
            let n = groups.len();
            let g_refs: Vec<&str> = groups.iter().map(String::as_str).collect();
            let mut valid = Bitmap::new_zeroed(n);
            let raw_vals: Vec<i64> = vals
                .iter()
                .enumerate()
                .map(|(i, v)| match v {
                    Some(x) => {
                        let _ = valid.set(i, true);
                        *x
                    }
                    None => 0,
                })
                .collect();
            Batch::try_new_all(
                Arc::clone(&schema),
                vec![
                    Column::Flat(
                        FlatColumn::try_new(
                            FlatData::Utf8(Utf8Data::try_from_slices(g_refs).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    Column::Flat(
                        FlatColumn::try_new(FlatData::I64(raw_vals), Some(valid)).unwrap(),
                    ),
                ],
                n,
            )
            .unwrap()
        };
        let mut multi_batches = Vec::with_capacity(20);
        for chunk in 0..8 {
            let start = chunk * 50;
            multi_batches.push(mk_batch(
                (start..start + 50).map(|i| format!("p1_{i:04}")).collect(),
                vec![None; 50],
            ));
        }
        multi_batches.push(mk_batch(
            vec!["g1".to_owned(); 3],
            vec![Some(1), Some(2), Some(2)],
        ));
        multi_batches.push(mk_batch(
            vec!["g1".to_owned(); 3],
            vec![Some(3), Some(4), Some(5)],
        ));
        for chunk in 0..10 {
            let start = (chunk * 500) as i64;
            let mut gs = vec!["g2".to_owned(); 500];
            let mut vs: Vec<Option<i64>> = (start..start + 500).map(Some).collect();
            if chunk == 9 {
                gs.push("g2".to_owned());
                vs.push(Some(0));
            }
            multi_batches.push(mk_batch(gs, vs));
        }
        let spec = HashAggSpec {
            group_by: vec![("g".to_owned(), col_ref(0, "g", DataType::Utf8))],
            aggs: vec![AggExpr {
                func: AggFunc::CountDistinct(col_ref(1, "dv", DataType::I64)),
                filter: None,
                output_name: "cd".to_owned(),
            }],
        };

        struct GatedStream {
            inner: Box<dyn PartitionStream>,
            on_batch: Box<dyn FnMut(usize) + Send>,
            idx: usize,
        }
        impl PartitionStream for GatedStream {
            fn next_batch(
                &mut self,
                cancel: &CancelToken,
                res: Option<&mut Reservation>,
            ) -> Result<Option<Batch>, QueryError> {
                (self.on_batch)(self.idx);
                self.idx += 1;
                self.inner.next_batch(cancel, res)
            }
        }

        // Stagger partition 1 behind partition 0 until batch 5 (previously reproduced `TooLarge`
        // when partition 0 observed `spillable_consumers == 1` and grew past 58 KiB before
        // partition 1 woke up and reserved its ~7 KiB scan batch), and vice versa.
        for (lead_part, wake_at) in [(0usize, 5usize), (1usize, 2usize)] {
            let src = BatchSource::new(Arc::clone(&schema), multi_batches.clone()).unwrap();
            let (mut ctx, _dir) = test_ctx(64 * 1024);
            ctx.target_partitions = 2;
            let mut parts = src.open_partitions(&ScanSpec::default(), &ctx).unwrap();
            let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
            let gate_lead = Arc::clone(&gate);
            let gate_wait = Arc::clone(&gate);
            let pool_lead = Arc::clone(&ctx.pool);
            let p0 = parts.remove(0);
            let p1 = parts.remove(0);

            let make_lead = move |inner: Box<dyn PartitionStream>| -> Box<dyn PartitionStream> {
                Box::new(GatedStream {
                    inner,
                    on_batch: Box::new(move |b| {
                        assert!(
                            pool_lead.spill_share() <= 32 * 1024,
                            "lead partition {lead_part} observed spill_share={} > 32 KiB on batch {b}",
                            pool_lead.spill_share()
                        );
                        if b == wake_at {
                            let (lock, cv) = &*gate_lead;
                            *lock.lock().unwrap() = true;
                            cv.notify_all();
                        }
                    }),
                    idx: 0,
                })
            };
            let make_wait = move |inner: Box<dyn PartitionStream>| -> Box<dyn PartitionStream> {
                Box::new(GatedStream {
                    inner,
                    on_batch: Box::new(move |b| {
                        if b == 0 {
                            let (lock, cv) = &*gate_wait;
                            let mut ready = lock.lock().unwrap();
                            while !*ready {
                                ready = cv.wait(ready).unwrap();
                            }
                        }
                    }),
                    idx: 0,
                })
            };

            let gated_parts = if lead_part == 0 {
                vec![make_lead(p0), make_wait(p1)]
            } else {
                vec![make_wait(p0), make_lead(p1)]
            };

            let sinks = run_pipeline(&ctx, gated_parts, |_| Ok(Vec::new()), {
                let sp = spec.clone();
                let sc = Arc::clone(&schema);
                let cx = ctx.clone();
                move |_| HashAgg::new(sp.clone(), Arc::clone(&sc), cx.clone())
            })
            .unwrap();
            assert!(sinks[0].spilled && !sinks[0].any_distinct_spilled());
            assert!(sinks[1].any_distinct_spilled());
            let out_batches = HashAgg::merge_sinks(sinks, &spec, &schema, &ctx).unwrap();
            let mut out = std::collections::BTreeMap::new();
            for b in &out_batches {
                for r in 0..b.num_rows() {
                    let ScalarValue::Utf8(g) = b.column(0).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected Utf8");
                    };
                    let ScalarValue::I64(c) = b.column(1).unwrap().get_scalar(r).unwrap() else {
                        panic!("expected I64");
                    };
                    assert!(out.insert(g, c).is_none(), "duplicate group");
                }
            }
            assert_eq!(out.get("g1"), Some(&5));
            assert_eq!(out.get("g2"), Some(&5_000));
            assert_eq!(out.get("p1_0000"), Some(&0));
            assert_eq!(out.len(), 402);
            assert_eq!(ctx.spill.spilled_bytes(), 0);
            assert_eq!(ctx.pool.reserved(), 0);
        }
    }
}
