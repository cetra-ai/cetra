//! Row Group / Mini-Block pruning, I/O planning, and coalesced range fetching.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::column::DecodedColumn;
use crate::types::{FormatSchema, PhysicalType, TimeUnit};
use bytes::Bytes;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::dict::FileDict;
use crate::codec::nested::ShreddedSubCol;
use crate::codec::{ZonePred, ZoneValue, zone_map_always_matches, zone_map_may_match};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_HAS_NAN, BLOCK_FLAG_MIN_MAX_VALID, BLOCK_FRAME_HEADER_LEN,
    BlockEntry, COL_FLAG_HAS_FILE_DICT, COL_FLAG_HAS_TRIGRAM_INDEX, Codec, Encoding, LocalityGroup,
    MAX_BLOCK_RAW_BYTES, read_framed_block_checked_cow,
};
use crate::io::RangeReader;
use crate::payload::pack::{ChunkPackReader, PackToc};
use crate::payload::search::{
    NeedleTrigramProbes, extract_needle_trigram_probes, pack_short_circuits_all,
    pack_toc_short_circuits_all_if_cached,
};
use crate::payload::{FlatPayloadRefs, PayloadRefRow};

use super::eval::id_lookup_zone_pred;
use super::meta::ProjectedStructNode;
use super::payload::ParsedL0Payload;
use super::{
    CetraFileMeta, CetraReader, FilterExpr, IdLookup, MapReadMode, POINT_COALESCE_MAX_GAP,
    Predicate, REMOTE_POINT_COALESCE_MAX_GAP, SCAN_COALESCE_MAX_GAP, SCAN_COALESCE_MAX_SPAN,
    SubstringQuery, TimeRange, remote_scan_coalesce_max_gap, rg_pack_hints_short_circuit_query,
};

#[derive(Clone, Debug)]
pub(crate) struct ResolvedSubTarget {
    pub(crate) phys_col: usize,
    pub(crate) query: SubstringQuery,
    pub(crate) ancestor_headers: Vec<usize>,
    pub(crate) is_varlen_child: bool,
}

#[derive(Clone)]
pub(crate) enum ResolvedFilterExpr {
    Pred { cidx: usize, pred: Predicate },
    And(Vec<ResolvedFilterExpr>),
    Or(Vec<ResolvedFilterExpr>),
    Not(Box<ResolvedFilterExpr>),
}

pub(crate) struct RgIoPlan {
    pub(crate) phase1_phys_cols: Vec<usize>,
    pub(crate) phase2_only_phys_cols: Vec<usize>,
    pub(crate) phase2_phys_cols: HashSet<usize>,
    pub(crate) phase1_map_fast_path: HashSet<(usize, usize)>,
    pub(crate) phase2_map_fast_path: HashSet<(usize, usize)>,
    pub(crate) phase2_skip_subcols: HashSet<(usize, usize)>,
}

impl RgIoPlan {
    pub(crate) fn all_phys_cols(&self) -> impl Iterator<Item = &usize> {
        self.phase1_phys_cols
            .iter()
            .chain(self.phase2_only_phys_cols.iter())
    }
}

pub(crate) type ActiveMiniBlock = (usize, Bitmap, HashMap<usize, DecodedPhase1>);
pub(crate) type TouchedMbRows = (usize, Vec<usize>);
pub(crate) type TakeMiniBlock = (
    usize,
    Vec<usize>,
    Option<Bitmap>,
    HashMap<usize, DecodedPhase1>,
);
#[derive(Clone)]
pub(crate) enum BlockCacheReader {
    Map {
        primary: Arc<HashMap<(u64, u64), Bytes>>,
        fallback: Option<Arc<HashMap<(u64, u64), Bytes>>>,
        missing_reason: &'static str,
        overflow_reason: &'static str,
    },
    Slice {
        base_offset: u64,
        bytes: Bytes,
    },
}

impl BlockCacheReader {
    pub(crate) fn read_block(&self, blk: &BlockEntry) -> Result<Cow<'_, [u8]>, FormatError> {
        if blk.stored_len == 0 {
            return Ok(Cow::Borrowed(&[]));
        }
        match self {
            Self::Map {
                primary,
                fallback,
                missing_reason,
                overflow_reason,
            } => {
                let end = blk
                    .offset
                    .checked_add(BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk.stored_len))
                    .ok_or(FormatError::BoundsExceeded {
                        reason: overflow_reason,
                    })?;
                let key = (blk.offset, end);
                let frame = primary
                    .get(&key)
                    .or_else(|| fallback.as_ref().and_then(|fb| fb.get(&key)))
                    .ok_or(FormatError::Corrupt {
                        reason: missing_reason,
                    })?;
                read_framed_block_checked_cow(frame, blk, MAX_BLOCK_RAW_BYTES)
            }
            Self::Slice { base_offset, bytes } => {
                let rel = blk
                    .offset
                    .checked_sub(*base_offset)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(FormatError::Corrupt {
                        reason: "block offset before Point RG range",
                    })?;
                let total = BLOCK_FRAME_HEADER_LEN
                    .checked_add(blk.stored_len as usize)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "block total length overflow",
                    })?;
                let end = rel.checked_add(total).ok_or(FormatError::BoundsExceeded {
                    reason: "block end offset overflow",
                })?;
                let frame = bytes.get(rel..end).ok_or(FormatError::Corrupt {
                    reason: "block slice out of Point RG range",
                })?;
                read_framed_block_checked_cow(frame, blk, MAX_BLOCK_RAW_BYTES)
            }
        }
    }

    pub(super) fn read_block_bytes(&self, blk: &BlockEntry) -> Result<Bytes, FormatError> {
        if blk.stored_len == 0 {
            if blk.raw_len != 0 {
                return Err(FormatError::Corrupt {
                    reason: "zero stored_len with non-zero raw_len",
                });
            }
            return Ok(Bytes::new());
        }
        if blk.codec == Codec::None {
            return match self {
                Self::Map {
                    primary,
                    fallback,
                    missing_reason,
                    overflow_reason,
                } => {
                    let end = blk
                        .offset
                        .checked_add(BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk.stored_len))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: overflow_reason,
                        })?;
                    let key = (blk.offset, end);
                    let frame = primary
                        .get(&key)
                        .or_else(|| fallback.as_ref().and_then(|fb| fb.get(&key)))
                        .ok_or(FormatError::Corrupt {
                            reason: missing_reason,
                        })?;
                    let _ = read_framed_block_checked_cow(frame, blk, MAX_BLOCK_RAW_BYTES)?;
                    Ok(frame.slice(BLOCK_FRAME_HEADER_LEN..frame.len()))
                }
                Self::Slice { base_offset, bytes } => {
                    let rel = blk
                        .offset
                        .checked_sub(*base_offset)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or(FormatError::Corrupt {
                            reason: "block offset before Point RG range",
                        })?;
                    let total = BLOCK_FRAME_HEADER_LEN
                        .checked_add(blk.stored_len as usize)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "block total length overflow",
                        })?;
                    let end = rel.checked_add(total).ok_or(FormatError::BoundsExceeded {
                        reason: "block end offset overflow",
                    })?;
                    let payload_start = rel.checked_add(BLOCK_FRAME_HEADER_LEN).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "block payload start overflow",
                        },
                    )?;
                    let frame = bytes.get(rel..end).ok_or(FormatError::Corrupt {
                        reason: "block slice out of Point RG range",
                    })?;
                    let _ = read_framed_block_checked_cow(frame, blk, MAX_BLOCK_RAW_BYTES)?;
                    Ok(bytes.slice(payload_start..end))
                }
            };
        }
        let cow = self.read_block(blk)?;
        Ok(Bytes::from(cow.into_owned()))
    }
}

pub(crate) enum DecodedPhase1 {
    Col(DecodedColumn),
    ShreddedSub(ShreddedSubCol),
    FlatPayloadRefs(Arc<FlatPayloadRefs>),
    SelectedPayloadRefs(Vec<(usize, PayloadRefRow)>),
    OuterNulls(Option<Bitmap>),
}

impl CetraReader {
    /// Verifies that `sort_cols[0]` (`Int64` or `Timestamp`) is non-decreasing across every
    /// consecutive `(rg_idx, mb_idx)` mini-block in the file, with valid non-null inline bounds
    /// and non-`Dict` encoding. Covers all `num_rgs >= 1` (never skips small RG counts).
    pub(crate) fn is_sort_col0_mb_monotonic(&self) -> bool {
        let num_rgs = self.meta.rg_dir.len();
        if num_rgs == 0 {
            return false;
        }
        let Some(&sc0) = self.meta.schema_meta.sort_cols.first() else {
            return false;
        };
        let sc0_idx = sc0 as usize;
        let Some(field) = self.meta.schema_meta.schema.fields().get(sc0_idx) else {
            return false;
        };
        if !matches!(
            field.data_type,
            PhysicalType::Int64 | PhysicalType::Timestamp { .. }
        ) {
            return false;
        }

        let mut prev_bmax: Option<i64> = None;
        for rg_idx in 0..num_rgs {
            let blks = self.meta.rg_blocks(sc0_idx, rg_idx);
            if blks.is_empty() {
                return false;
            }
            for b in blks {
                if b.encoding == Encoding::Dict
                    || b.min_inline_len != 8
                    || b.max_inline_len != 8
                    || b.null_count != 0
                    || (b.block_flags & BLOCK_FLAG_MIN_MAX_VALID) == 0
                {
                    return false;
                }
                let bmin = i64::from_le_bytes([
                    b.min_inline[0],
                    b.min_inline[1],
                    b.min_inline[2],
                    b.min_inline[3],
                    b.min_inline[4],
                    b.min_inline[5],
                    b.min_inline[6],
                    b.min_inline[7],
                ]);
                let bmax = i64::from_le_bytes([
                    b.max_inline[0],
                    b.max_inline[1],
                    b.max_inline[2],
                    b.max_inline[3],
                    b.max_inline[4],
                    b.max_inline[5],
                    b.max_inline[6],
                    b.max_inline[7],
                ]);
                if bmin > bmax {
                    return false;
                }
                if let Some(prev) = prev_bmax
                    && bmin < prev
                {
                    return false;
                }
                prev_bmax = Some(bmax);
            }
        }
        prev_bmax.is_some()
    }

    pub(crate) fn resolve_filter_expr(
        &self,
        expr: &FilterExpr,
    ) -> Result<ResolvedFilterExpr, FormatError> {
        let schema = &self.meta.schema_meta.schema;
        match expr {
            FilterExpr::Pred(pred) => {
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
                if self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload
                    && !matches!(pred.pred, ZonePred::IsNull | ZonePred::IsNotNull)
                {
                    return Err(FormatError::SchemaMismatch {
                        reason: "value predicate not supported on ExternalPayload column",
                    });
                }
                Ok(ResolvedFilterExpr::Pred {
                    cidx,
                    pred: pred.clone(),
                })
            }
            FilterExpr::And(children) => {
                let mut out = Vec::with_capacity(children.len());
                for c in children {
                    out.push(self.resolve_filter_expr(c)?);
                }
                Ok(ResolvedFilterExpr::And(out))
            }
            FilterExpr::Or(children) => {
                let mut out = Vec::with_capacity(children.len());
                for c in children {
                    out.push(self.resolve_filter_expr(c)?);
                }
                Ok(ResolvedFilterExpr::Or(out))
            }
            FilterExpr::Not(inner) => Ok(ResolvedFilterExpr::Not(Box::new(
                self.resolve_filter_expr(inner)?,
            ))),
        }
    }

    pub(crate) fn collect_filter_expr_dict_cols(
        &self,
        expr: &ResolvedFilterExpr,
        out: &mut Vec<usize>,
    ) {
        match expr {
            ResolvedFilterExpr::Pred { cidx, pred } => {
                out.push(*cidx);
                if let Some(key) = &pred.map_key
                    && let Some((sub_pidx, _)) = self.find_shredded_subcol(*cidx, key)
                {
                    out.push(sub_pidx);
                }
            }
            ResolvedFilterExpr::And(cs) | ResolvedFilterExpr::Or(cs) => {
                for c in cs {
                    self.collect_filter_expr_dict_cols(c, out);
                }
            }
            ResolvedFilterExpr::Not(inner) => self.collect_filter_expr_dict_cols(inner, out),
        }
    }

    pub(crate) fn candidate_rg_range(
        &self,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
    ) -> Vec<usize> {
        let n = self.meta.rg_dir.len();
        if n == 0 {
            return Vec::new();
        }
        let Some(&sc0) = self.meta.schema_meta.sort_cols.first() else {
            return (0..n).collect();
        };
        let sc0_idx = sc0 as usize;
        if n <= 16 {
            return (0..n).collect();
        }

        // Binary-search RG bounds on sort_cols[0] when it is an Int64/Timestamp column
        // with strictly valid non-null min/max across every RG.
        let dt = &self.meta.schema_meta.schema.fields()[sc0_idx].data_type;
        if !matches!(dt, PhysicalType::Int64 | PhysicalType::Timestamp { .. }) {
            return (0..n).collect();
        }
        let is_ts_col = matches!(dt, PhysicalType::Timestamp { .. });
        let extract_i64 = |zv: &ZoneValue| -> Option<i64> {
            match zv {
                ZoneValue::I64(v) => Some(*v),
                ZoneValue::TimestampNs(v) if is_ts_col => Some(*v),
                _ => None,
            }
        };

        let mut lo_bound = i64::MIN;
        let mut hi_bound = i64::MAX;
        if time_col_idx == Some(sc0_idx) {
            lo_bound = lo_bound.max(time_range.min_ns_or_min());
            hi_bound = hi_bound.min(time_range.max_ns_or_max());
        }
        let mut tighten = |cidx: usize, p: &Predicate| {
            if cidx == sc0_idx && p.map_key.is_none() {
                match &p.pred {
                    ZonePred::Eq(zv) => {
                        if let Some(v) = extract_i64(zv) {
                            lo_bound = lo_bound.max(v);
                            hi_bound = hi_bound.min(v);
                        }
                    }
                    ZonePred::Between(za, zb) => {
                        if let (Some(a), Some(b)) = (extract_i64(za), extract_i64(zb)) {
                            lo_bound = lo_bound.max(a);
                            hi_bound = hi_bound.min(b);
                        }
                    }
                    ZonePred::Ge(zv) => {
                        if let Some(v) = extract_i64(zv) {
                            lo_bound = lo_bound.max(v);
                        }
                    }
                    ZonePred::Gt(zv) => {
                        if let Some(v) = extract_i64(zv) {
                            lo_bound = lo_bound.max(v.saturating_add(1));
                        }
                    }
                    ZonePred::Le(zv) => {
                        if let Some(v) = extract_i64(zv) {
                            hi_bound = hi_bound.min(v);
                        }
                    }
                    ZonePred::Lt(zv) => {
                        if let Some(v) = extract_i64(zv) {
                            hi_bound = hi_bound.min(v.saturating_sub(1));
                        }
                    }
                    _ => {}
                }
            }
        };
        for &(cidx, p) in preds {
            tighten(cidx, p);
        }
        fn tighten_expr(expr: &ResolvedFilterExpr, tighten: &mut impl FnMut(usize, &Predicate)) {
            match expr {
                ResolvedFilterExpr::Pred { cidx, pred } => tighten(*cidx, pred),
                ResolvedFilterExpr::And(cs) => {
                    for c in cs {
                        tighten_expr(c, tighten);
                    }
                }
                ResolvedFilterExpr::Or(_) | ResolvedFilterExpr::Not(_) => {}
            }
        }
        for expr in filter_exprs {
            tighten_expr(expr, &mut tighten);
        }
        if lo_bound == i64::MIN && hi_bound == i64::MAX {
            return (0..n).collect();
        }
        if lo_bound > hi_bound {
            return Vec::new();
        }

        // Verify all RGs are non-empty, have valid non-null min/max on sc0, and are
        // strictly non-decreasing non-overlapping (`rg_min >= prev_max`) before binary searching.
        let mut rg_ranges = Vec::with_capacity(n);
        for rg_idx in 0..n {
            let blks = self.meta.rg_blocks(sc0_idx, rg_idx);
            if blks.is_empty() {
                return (0..n).collect();
            }
            let mut rg_min = i64::MAX;
            let mut rg_max = i64::MIN;
            for b in blks {
                if b.null_count > 0
                    || (b.block_flags & BLOCK_FLAG_MIN_MAX_VALID) == 0
                    || b.min_inline_len < 8
                    || b.max_inline_len < 8
                {
                    return (0..n).collect();
                }
                let bmin = i64::from_le_bytes(b.min_inline[0..8].try_into().unwrap_or([0; 8]));
                let bmax = i64::from_le_bytes(b.max_inline[0..8].try_into().unwrap_or([0; 8]));
                if bmin > bmax {
                    return (0..n).collect();
                }
                rg_min = rg_min.min(bmin);
                rg_max = rg_max.max(bmax);
            }
            if rg_idx > 0 {
                let prev: (i64, i64) = rg_ranges[rg_idx - 1];
                if rg_min < prev.1 {
                    return (0..n).collect();
                }
            }
            rg_ranges.push((rg_min, rg_max));
        }

        let start = rg_ranges.partition_point(|&(_, mx)| mx < lo_bound);
        let end = rg_ranges.partition_point(|&(mn, _)| mn <= hi_bound);
        if start >= end {
            Vec::new()
        } else {
            (start..end).collect()
        }
    }

    #[inline]
    fn is_block_all_null_or_empty(blk: &BlockEntry) -> bool {
        blk.encoding == Encoding::ConstNull
            || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0
            || blk.null_count == blk.row_count
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prune_rg_mini_blocks(
        &self,
        rg_idx: usize,
        mb_count: usize,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
    ) -> Result<Vec<usize>, FormatError> {
        let fields = self.meta.schema_meta.schema.fields();
        let rg_has_no_l0_payload = self.meta.rg_dir[rg_idx].l0_payload_len == 0;
        let pack_ids = &self.meta.schema_meta.pack_ids;

        // Stage 1 (under `self.caches.lock()`): narrow pruning (`time_range`, `lookups`, `preds`,
        // `filter_exprs`) so zone-map-pruned RGs never touch `.ctpk` packs.
        let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        let mut candidates = Vec::with_capacity(mb_count);

        for mb_idx in 0..mb_count {
            let mut keep = true;

            if let Some(tc_idx) = time_col_idx {
                let blk = &self.meta.rg_blocks(tc_idx, rg_idx)[mb_idx];
                let zp = ZonePred::Between(
                    ZoneValue::TimestampNs(time_range.min_ns_or_min()),
                    ZoneValue::TimestampNs(time_range.max_ns_or_max()),
                );
                if !zone_map_may_match(
                    blk,
                    &fields[tc_idx].data_type,
                    self.meta.col_dir[tc_idx].col_flags,
                    &zp,
                    caches.dicts.get(&tc_idx).map(Arc::as_ref),
                ) {
                    keep = false;
                }
            }

            if keep {
                for &(cidx, lk) in lookups {
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    let zp = id_lookup_zone_pred(&fields[cidx].data_type, &lk.values);
                    if let Some(pred) = zp
                        && !zone_map_may_match(
                            blk,
                            &fields[cidx].data_type,
                            self.meta.col_dir[cidx].col_flags,
                            &pred,
                            caches.dicts.get(&cidx).map(Arc::as_ref),
                        )
                    {
                        keep = false;
                        break;
                    }
                }
            }

            if keep {
                for &(cidx, pred) in preds {
                    if pred.map_key.is_some() {
                        continue;
                    }
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if !zone_map_may_match(
                        blk,
                        &fields[cidx].data_type,
                        self.meta.col_dir[cidx].col_flags,
                        &pred.pred,
                        caches.dicts.get(&cidx).map(Arc::as_ref),
                    ) {
                        keep = false;
                        break;
                    }
                }
            }

            if keep {
                for expr in filter_exprs {
                    if !filter_expr_may_be_true(&self.meta, rg_idx, mb_idx, expr, &caches.dicts) {
                        keep = false;
                        break;
                    }
                }
            }

            if keep {
                candidates.push(mb_idx);
            }
        }

        if candidates.is_empty() || subs.is_empty() {
            return Ok(candidates);
        }

        let needs_pack_short_circuit = rg_has_no_l0_payload
            && !pack_ids.is_empty()
            && (self.has_pack_source() || !self.meta.schema_meta.pack_hints.is_empty())
            && subs.iter().any(|clause| {
                clause.iter().any(|target| {
                    let sq = &target.query;
                    let cidx = target.phys_col;
                    if sq.needle.len() < 3 {
                        return false;
                    }
                    let cd = &self.meta.col_dir[cidx];
                    if cd.locality_group != LocalityGroup::ExternalPayload
                        || (cd.col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) == 0
                    {
                        return false;
                    }
                    let blks = self.meta.rg_blocks(cidx, rg_idx);
                    candidates.iter().any(|&mb_idx| {
                        let blk = &blks[mb_idx];
                        blk.encoding == Encoding::PayloadRefs
                            && !Self::is_block_all_null_or_empty(blk)
                    })
                })
            });

        if !needs_pack_short_circuit {
            let empty_map: HashMap<(&[u8], bool), bool> = HashMap::new();
            return Ok(self.prune_candidates_by_subs(
                rg_idx,
                &candidates,
                subs,
                dict_sub_bitmaps,
                &empty_map,
                &caches,
            ));
        }

        drop(caches);

        // Stage 2 (only when needed): only open uncached `.ctpk` packs eagerly before Wave 1 on
        // local readers when no narrow predicates/lookups/filter_exprs could eliminate all rows in
        // Phase 1 without opening packs (preserving remote `.ctpk` prefetch overlap and
        // narrow-filter MissingPack isolation). Already-cached packs are always consulted with zero
        // extra I/O.
        enum CachedOrOpenPacks {
            Open(Vec<Arc<ChunkPackReader>>),
            Toc(Vec<Arc<PackToc>>),
        }

        let allow_open_uncached_packs = !self.staged_exact_reads
            && !self.reader.is_remote()
            && lookups.is_empty()
            && preds.is_empty()
            && filter_exprs.is_empty();
        let mut pack_short_circuit_by_query: HashMap<(&[u8], bool), bool> = HashMap::new();
        let mut resolved_packs: Option<Option<CachedOrOpenPacks>> = None;
        for clause in subs {
            for target in clause {
                let cidx = target.phys_col;
                let sq = &target.query;
                if sq.needle.len() < 3 {
                    continue;
                }
                let cd = &self.meta.col_dir[cidx];
                if cd.locality_group != LocalityGroup::ExternalPayload
                    || (cd.col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) == 0
                {
                    continue;
                }
                let blks = self.meta.rg_blocks(cidx, rg_idx);
                if !candidates.iter().any(|&mb_idx| {
                    let blk = &blks[mb_idx];
                    blk.encoding == Encoding::PayloadRefs && !Self::is_block_all_null_or_empty(blk)
                }) {
                    continue;
                }
                let key = (sq.needle.as_slice(), sq.case_insensitive);
                if pack_short_circuit_by_query.contains_key(&key) {
                    continue;
                }
                if rg_pack_hints_short_circuit_query(
                    &self.meta,
                    rg_idx,
                    &sq.needle,
                    sq.case_insensitive,
                ) {
                    pack_short_circuit_by_query.insert(key, true);
                    continue;
                }
                if !self.has_pack_source() {
                    pack_short_circuit_by_query.insert(key, false);
                    continue;
                }
                let packs_opt = match resolved_packs {
                    Some(ref opt) => opt.as_ref(),
                    None => {
                        let rg = &self.meta.rg_dir[rg_idx];
                        let loaded_opt = if allow_open_uncached_packs {
                            let mut loaded = Vec::with_capacity(pack_ids.len());
                            let mut missing = false;
                            for (pack_idx, &pack_id) in pack_ids.iter().enumerate() {
                                if !rg.may_ref_pack(pack_idx) {
                                    continue;
                                }
                                match self.resolve_pack(pack_id) {
                                    Ok(pack) => loaded.push(pack),
                                    Err(FormatError::MissingPack { .. }) => {
                                        missing = true;
                                        break;
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                            (!missing).then_some(CachedOrOpenPacks::Open(loaded))
                        } else {
                            let mut toc_slots: Vec<Option<Arc<PackToc>>> = {
                                let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
                                pack_ids
                                    .iter()
                                    .enumerate()
                                    .filter(|&(pack_idx, _)| rg.may_ref_pack(pack_idx))
                                    .map(|(_, pack_id)| {
                                        guard.packs.get(pack_id).map(|p| Arc::clone(p.toc_arc()))
                                    })
                                    .collect()
                            };
                            let mut loaded = Vec::with_capacity(toc_slots.len());
                            let mut all_cached = true;
                            for (&pack_id, slot) in pack_ids
                                .iter()
                                .enumerate()
                                .filter(|&(pack_idx, _)| rg.may_ref_pack(pack_idx))
                                .map(|(_, pack_id)| pack_id)
                                .zip(toc_slots.drain(..))
                            {
                                let toc = slot.or_else(|| {
                                    if !self.meta.has_embedded_pack() {
                                        self.packs.as_ref().and_then(|r| r.cached_toc(pack_id))
                                    } else {
                                        None
                                    }
                                });
                                if let Some(t) = toc {
                                    loaded.push(t);
                                } else {
                                    all_cached = false;
                                    break;
                                }
                            }
                            all_cached.then_some(CachedOrOpenPacks::Toc(loaded))
                        };
                        resolved_packs.insert(loaded_opt).as_ref()
                    }
                };
                let all_short_circuit = match packs_opt {
                    Some(CachedOrOpenPacks::Open(packs)) => {
                        let mut ok = true;
                        for pack in packs {
                            if !pack_short_circuits_all(pack, &sq.needle, sq.case_insensitive)? {
                                ok = false;
                                break;
                            }
                        }
                        ok
                    }
                    Some(CachedOrOpenPacks::Toc(tocs)) => tocs.iter().all(|toc| {
                        pack_toc_short_circuits_all_if_cached(toc, &sq.needle, sq.case_insensitive)
                            == Some(true)
                    }),
                    None => false,
                };
                pack_short_circuit_by_query.insert(key, all_short_circuit);
            }
        }

        let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        Ok(self.prune_candidates_by_subs(
            rg_idx,
            &candidates,
            subs,
            dict_sub_bitmaps,
            &pack_short_circuit_by_query,
            &caches,
        ))
    }

    fn prune_candidates_by_subs(
        &self,
        rg_idx: usize,
        candidates: &[usize],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        pack_short_circuit_by_query: &HashMap<(&[u8], bool), bool>,
        caches: &super::ReaderCaches,
    ) -> Vec<usize> {
        let rg_has_no_l0_payload = self.meta.rg_dir[rg_idx].l0_payload_len == 0;
        let pack_ids = &self.meta.schema_meta.pack_ids;
        let query_probes: Vec<Vec<NeedleTrigramProbes>> = subs
            .iter()
            .map(|clause| {
                clause
                    .iter()
                    .map(|target| {
                        let sq = &target.query;
                        if sq.needle.is_empty() {
                            NeedleTrigramProbes::default()
                        } else {
                            extract_needle_trigram_probes(&sq.needle, sq.case_insensitive)
                        }
                    })
                    .collect()
            })
            .collect();
        let mut surviving = Vec::with_capacity(candidates.len());

        for &mb_idx in candidates {
            let mut keep = true;
            for (cl_idx, clause) in subs.iter().enumerate() {
                // Sound CNF OR pruning: a mini-block may ONLY be pruned if EVERY disjunct
                // in this clause is pruned or provably empty/ConstNull.
                let mut any_disjunct_may_match = false;
                for (d_idx, target) in clause.iter().enumerate() {
                    let cidx = target.phys_col;
                    let sq = &target.query;
                    let blk = &self.meta.rg_blocks(cidx, rg_idx)[mb_idx];
                    if Self::is_block_all_null_or_empty(blk) {
                        continue;
                    }
                    let mut disjunct_ok = true;
                    if !sq.needle.is_empty() {
                        let dict_bm = dict_sub_bitmaps
                            .get(cl_idx)
                            .and_then(|v| v.get(d_idx))
                            .and_then(Option::as_ref);
                        if blk.encoding == Encoding::Dict
                            && let Some(code_bm) = dict_bm
                        {
                            if code_bm.all_zeros() {
                                disjunct_ok = false;
                            } else if (blk.block_flags & BLOCK_FLAG_MIN_MAX_VALID) != 0
                                && blk.min_inline_len >= 4
                                && blk.max_inline_len >= 4
                            {
                                let min_code = u32::from_le_bytes([
                                    blk.min_inline[0],
                                    blk.min_inline[1],
                                    blk.min_inline[2],
                                    blk.min_inline[3],
                                ]) as usize;
                                let max_code = u32::from_le_bytes([
                                    blk.max_inline[0],
                                    blk.max_inline[1],
                                    blk.max_inline[2],
                                    blk.max_inline[3],
                                ]) as usize;
                                let hi = max_code.min(code_bm.len().saturating_sub(1));
                                let any_in_range =
                                    min_code <= hi && (min_code..=hi).any(|c| code_bm.get(c));
                                if !any_in_range {
                                    disjunct_ok = false;
                                }
                            }
                        } else if let Some(tri_vec) = caches.narrow_trigrams.get(&cidx) {
                            let allow_trigram_prune = blk.encoding != Encoding::PayloadRefs
                                || (rg_has_no_l0_payload
                                    && !pack_ids.is_empty()
                                    && pack_short_circuit_by_query
                                        .get(&(sq.needle.as_slice(), sq.case_insensitive))
                                        .copied()
                                        .unwrap_or(false));
                            if allow_trigram_prune {
                                let global_mb_idx = self.global_mb_idx(cidx, rg_idx, mb_idx);
                                if let Some(Some(bloom)) = tri_vec.get(global_mb_idx) {
                                    let probes = &query_probes[cl_idx][d_idx];
                                    if !probes.is_empty() && !probes.may_match(bloom) {
                                        disjunct_ok = false;
                                    }
                                }
                            }
                        }
                    }
                    if disjunct_ok {
                        any_disjunct_may_match = true;
                        break;
                    }
                }
                if !any_disjunct_may_match {
                    keep = false;
                    break;
                }
            }
            if keep {
                surviving.push(mb_idx);
            }
        }
        surviving
    }

    pub(super) fn global_mb_idx(&self, pidx: usize, rg_idx: usize, mb_in_rg: usize) -> usize {
        let cd = &self.meta.col_dir[pidx];
        let rg = &self.meta.rg_dir[rg_idx];
        let col_blocks = &self.meta.block_dir
            [cd.first_block_idx as usize..(cd.first_block_idx + cd.num_blocks) as usize];
        let lo = col_blocks.partition_point(|b| b.first_row < rg.first_row);
        lo + mb_in_rg
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_rg_io_plan(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        proj_indices: &[usize],
        projected_structs: &HashMap<usize, ProjectedStructNode>,
        map_proj_by_col: &HashMap<usize, MapReadMode>,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
    ) -> RgIoPlan {
        let fields = self.meta.schema_meta.schema.fields();
        let mut phase1_set = BTreeSet::new();
        let mut phase2_set = BTreeSet::new();
        let mut phase1_map_fast_path = HashSet::new();
        let mut phase1_needs_residual = HashSet::new();
        let mut phase2_map_fast_path = HashSet::new();
        let mut phase2_skip_subcols = HashSet::new();

        if let Some(tc) = time_col_idx {
            let time_pred = ZonePred::Between(
                ZoneValue::TimestampNs(time_range.min_ns_or_min()),
                ZoneValue::TimestampNs(time_range.max_ns_or_max()),
            );
            let blks = self.meta.rg_blocks(tc, rg_idx);
            let dt = &fields[tc].data_type;
            if surviving_mbs
                .iter()
                .any(|&mb| !zone_map_always_matches(&blks[mb], dt, &time_pred))
            {
                phase1_set.insert(tc);
            }
        }
        for &(cidx, _) in lookups {
            phase1_set.insert(cidx);
        }
        let mut register_pred_p1 =
            |cidx: usize, pred: &Predicate, allow_always_match_skip: bool| {
                if let Some(key) = &pred.map_key {
                    if let Some((sub_pidx, res_count)) = self.find_shredded_subcol(cidx, key) {
                        phase1_set.insert(sub_pidx);
                        if res_count == 0 {
                            let mut any_p1_needs_res = false;
                            for &mb in surviving_mbs {
                                if self.meta.rg_blocks(cidx, rg_idx)[mb].null_count == 0 {
                                    phase1_map_fast_path.insert((mb, cidx));
                                } else {
                                    phase1_needs_residual.insert((mb, cidx));
                                    any_p1_needs_res = true;
                                }
                            }
                            if any_p1_needs_res {
                                phase1_set.insert(cidx);
                            }
                        } else {
                            for &mb in surviving_mbs {
                                phase1_needs_residual.insert((mb, cidx));
                            }
                            phase1_set.insert(cidx);
                        }
                    } else {
                        for &mb in surviving_mbs {
                            phase1_needs_residual.insert((mb, cidx));
                        }
                        phase1_set.insert(cidx);
                    }
                } else {
                    let blks = self.meta.rg_blocks(cidx, rg_idx);
                    let dt = &fields[cidx].data_type;
                    let mut any_needed = false;
                    for &mb in surviving_mbs {
                        if !allow_always_match_skip
                            || !zone_map_always_matches(&blks[mb], dt, &pred.pred)
                        {
                            any_needed = true;
                            if dt.is_map_utf8() {
                                if matches!(map_proj_by_col.get(&cidx), Some(MapReadMode::KeysOnly))
                                    && blks[mb].encoding == Encoding::ConstNull
                                {
                                    continue;
                                }
                                phase1_needs_residual.insert((mb, cidx));
                            }
                        }
                    }
                    if any_needed {
                        phase1_set.insert(cidx);
                    }
                }
            };
        for &(cidx, pred) in preds {
            register_pred_p1(cidx, pred, true);
        }
        fn walk_filter_expr_p1(
            expr: &ResolvedFilterExpr,
            register: &mut impl FnMut(usize, &Predicate, bool),
        ) {
            match expr {
                ResolvedFilterExpr::Pred { cidx, pred } => register(*cidx, pred, false),
                ResolvedFilterExpr::And(cs) | ResolvedFilterExpr::Or(cs) => {
                    for c in cs {
                        walk_filter_expr_p1(c, register);
                    }
                }
                ResolvedFilterExpr::Not(inner) => walk_filter_expr_p1(inner, register),
            }
        }
        for expr in filter_exprs {
            walk_filter_expr_p1(expr, &mut register_pred_p1);
        }
        phase1_map_fast_path.retain(|k| !phase1_needs_residual.contains(k));
        for clause in subs {
            for target in clause {
                phase1_set.insert(target.phys_col);
                for &h in &target.ancestor_headers {
                    phase1_set.insert(h);
                }
            }
        }

        for &cidx in proj_indices {
            let dt = &self.meta.schema_meta.schema.fields()[cidx].data_type;
            if dt.is_map_utf8()
                && let Some(sm) = self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
            {
                match map_proj_by_col.get(&cidx) {
                    Some(MapReadMode::Keys(req_keys)) => {
                        let mut all_shredded_zero_res = !req_keys.is_empty();
                        for rk in req_keys {
                            if let Some(ke) = sm.keys.iter().find(|k| &k.key == rk) {
                                phase2_set.insert(ke.sub_col_idx as usize);
                                if ke.residual_count != 0 {
                                    all_shredded_zero_res = false;
                                }
                            } else {
                                all_shredded_zero_res = false;
                            }
                        }
                        if all_shredded_zero_res {
                            let mut any_needs_residual = false;
                            for &mb in surviving_mbs {
                                if self.meta.rg_blocks(cidx, rg_idx)[mb].null_count == 0 {
                                    phase2_map_fast_path.insert((mb, cidx));
                                } else {
                                    any_needs_residual = true;
                                }
                            }
                            if any_needs_residual {
                                phase2_set.insert(cidx);
                            }
                        } else {
                            phase2_set.insert(cidx);
                        }
                    }
                    Some(MapReadMode::KeysOnly) => {
                        // Always schedule residual (stored_len == 0 for Const/ConstNull so 0 I/O
                        // when empty/all-null; carries rare keys, duplicate spills, and row_nulls).
                        phase2_set.insert(cidx);
                        for ke in &sm.keys {
                            let sub_pidx = ke.sub_col_idx as usize;
                            let mut any_mb_needs_sub = false;
                            for &mb in surviving_mbs {
                                let res_blk = &self.meta.rg_blocks(cidx, rg_idx)[mb];
                                let sblk = &self.meta.rg_blocks(sub_pidx, rg_idx)[mb];
                                // 0-byte skip: all-null map row OR key present on every row
                                // (null_count == 0) OR key absent on every row (null_count == row_count).
                                if res_blk.encoding == Encoding::ConstNull
                                    || sblk.null_count == 0
                                    || sblk.null_count == sblk.row_count
                                {
                                    phase2_skip_subcols.insert((mb, sub_pidx));
                                } else {
                                    any_mb_needs_sub = true;
                                }
                            }
                            if any_mb_needs_sub {
                                phase2_set.insert(sub_pidx);
                            }
                        }
                    }
                    None | Some(MapReadMode::Full) => {
                        phase2_set.insert(cidx);
                        for ke in &sm.keys {
                            phase2_set.insert(ke.sub_col_idx as usize);
                        }
                    }
                }
            } else if let Some(node) = projected_structs.get(&cidx) {
                node.collect_phys_cols(&mut phase2_set);
            } else if let Some(dir) = self
                .meta
                .schema_meta
                .shredded_structs
                .iter()
                .find(|d| d.logical_col_idx as usize == cidx)
            {
                phase2_set.insert(cidx);
                collect_shredded_struct_pidxs(&dir.children, &mut phase2_set);
            } else {
                phase2_set.insert(cidx);
            }
        }

        let phase1_phys_cols: Vec<usize> = phase1_set.iter().copied().collect();
        let phase2_only_phys_cols: Vec<usize> = phase2_set
            .iter()
            .filter(|c| !phase1_set.contains(c))
            .copied()
            .collect();
        let phase2_phys_cols: HashSet<usize> = phase2_set.into_iter().collect();

        RgIoPlan {
            phase1_phys_cols,
            phase2_only_phys_cols,
            phase2_phys_cols,
            phase1_map_fast_path,
            phase2_map_fast_path,
            phase2_skip_subcols,
        }
    }

    pub(crate) fn find_shredded_subcol(
        &self,
        logical_col: usize,
        key: &str,
    ) -> Option<(usize, u32)> {
        find_shredded_subcol_in_meta(&self.meta, logical_col, key)
    }
}

fn collect_shredded_struct_pidxs(
    children: &[crate::format::ShreddedStructField],
    out: &mut BTreeSet<usize>,
) {
    for sf in children {
        out.insert(sf.phys_col_id as usize);
        if !sf.children.is_empty() {
            collect_shredded_struct_pidxs(&sf.children, out);
        }
    }
}

pub(super) fn find_shredded_subcol_in_meta(
    meta: &CetraFileMeta,
    logical_col: usize,
    key: &str,
) -> Option<(usize, u32)> {
    let sm = meta
        .schema_meta
        .shredded_maps
        .iter()
        .find(|s| s.logical_col_idx as usize == logical_col)?;
    let ke = sm.keys.iter().find(|k| k.key == key)?;
    Some((ke.sub_col_idx as usize, ke.residual_count))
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

fn zone_pred_has_nan(pred: &ZonePred) -> bool {
    match pred {
        ZonePred::Eq(ZoneValue::F64(v))
        | ZonePred::Ne(ZoneValue::F64(v))
        | ZonePred::Lt(ZoneValue::F64(v))
        | ZonePred::Le(ZoneValue::F64(v))
        | ZonePred::Gt(ZoneValue::F64(v))
        | ZonePred::Ge(ZoneValue::F64(v)) => v.is_nan(),
        _ => false,
    }
}

/// Sound 3VL zone-map check: returns `false` ONLY if no row in `(rg_idx, mb_idx)` can
/// evaluate `expr` to SQL `TRUE`.
pub(super) fn filter_expr_may_be_true(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    expr: &ResolvedFilterExpr,
    dicts: &HashMap<usize, Arc<FileDict>>,
) -> bool {
    match expr {
        ResolvedFilterExpr::Pred { cidx, pred } => {
            if pred.map_key.is_some() {
                return true;
            }
            let blk = &meta.rg_blocks(*cidx, rg_idx)[mb_idx];
            let dt = &meta.schema_meta.schema.fields()[*cidx].data_type;
            zone_map_may_match(
                blk,
                dt,
                meta.col_dir[*cidx].col_flags,
                &pred.pred,
                dicts.get(cidx).map(Arc::as_ref),
            )
        }
        ResolvedFilterExpr::And(cs) => cs
            .iter()
            .all(|c| filter_expr_may_be_true(meta, rg_idx, mb_idx, c, dicts)),
        ResolvedFilterExpr::Or(cs) => cs
            .iter()
            .any(|c| filter_expr_may_be_true(meta, rg_idx, mb_idx, c, dicts)),
        ResolvedFilterExpr::Not(inner) => {
            filter_expr_may_be_false(meta, rg_idx, mb_idx, inner, dicts)
        }
    }
}

/// Sound 3VL zone-map check: returns `false` ONLY if no row in `(rg_idx, mb_idx)` can
/// evaluate `expr` to SQL `FALSE` (so `NOT expr` can never evaluate to SQL `TRUE`).
fn filter_expr_may_be_false(
    meta: &CetraFileMeta,
    rg_idx: usize,
    mb_idx: usize,
    expr: &ResolvedFilterExpr,
    dicts: &HashMap<usize, Arc<FileDict>>,
) -> bool {
    match expr {
        ResolvedFilterExpr::Pred { cidx, pred } => {
            if pred.map_key.is_some() {
                return true;
            }
            let Some(inv) = invert_zone_pred_for_3vl(&pred.pred) else {
                return true;
            };
            let blk = &meta.rg_blocks(*cidx, rg_idx)[mb_idx];
            let dt = &meta.schema_meta.schema.fields()[*cidx].data_type;
            if matches!(
                dt,
                PhysicalType::Float16 | PhysicalType::Float32 | PhysicalType::Float64
            ) && ((blk.block_flags & BLOCK_FLAG_HAS_NAN) != 0 || zone_pred_has_nan(&pred.pred))
            {
                return true;
            }
            zone_map_may_match(
                blk,
                dt,
                meta.col_dir[*cidx].col_flags,
                &inv,
                dicts.get(cidx).map(Arc::as_ref),
            )
        }
        ResolvedFilterExpr::And(cs) => cs
            .iter()
            .any(|c| filter_expr_may_be_false(meta, rg_idx, mb_idx, c, dicts)),
        ResolvedFilterExpr::Or(cs) => cs
            .iter()
            .all(|c| filter_expr_may_be_false(meta, rg_idx, mb_idx, c, dicts)),
        ResolvedFilterExpr::Not(inner) => {
            filter_expr_may_be_true(meta, rg_idx, mb_idx, inner, dicts)
        }
    }
}

/// Coalesced spans in wire order, and for each span the `(s, e)` ranges it serves.
type CoalescedPlan = (Vec<Range<u64>>, Vec<Vec<(u64, u64)>>);

/// Planning loop of `fetch_coalesced_blocks`: copy, sort, dedup, reject `start > end`, then merge members into
/// spans with the `crosses_tail` / `within_span` / `within_gap` rule. `is_remote` is passed in, not read from a reader.
/// Empty input yields empty spans and groups. Returns `(coalesced spans, per-span member (s, e) lists)`.
pub(crate) fn plan_coalesced_blocks(
    raw_ranges: &[(u64, u64)],
    is_remote: bool,
    retained_tail_start: Option<u64>,
) -> Result<CoalescedPlan, FormatError> {
    let mut sorted: Vec<(u64, u64)> = raw_ranges.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut coalesced: Vec<Range<u64>> = Vec::new();
    let mut groups: Vec<Vec<(u64, u64)>> = Vec::new();
    let mut span_useful: u64 = 0;
    for &(s, e) in &sorted {
        if s > e {
            return Err(FormatError::Corrupt {
                reason: "invalid block range with start > end",
            });
        }
        if let Some(last_r) = coalesced.last_mut() {
            let crosses_tail = retained_tail_start.is_some_and(|ts| last_r.start < ts && s >= ts);
            let gap = s.saturating_sub(last_r.end);
            let merged_end = last_r.end.max(e);
            let new_span_len = merged_end.saturating_sub(last_r.start);
            let added_useful = e.saturating_sub(s.max(last_r.end));
            let new_useful = span_useful.saturating_add(added_useful);
            let new_wasted = new_span_len.saturating_sub(new_useful);
            let within_span = e <= last_r.end || new_span_len <= SCAN_COALESCE_MAX_SPAN;
            let within_gap = gap <= SCAN_COALESCE_MAX_GAP
                || (is_remote
                    && gap <= remote_scan_coalesce_max_gap()
                    && added_useful > 0
                    && new_wasted <= new_useful);
            if !crosses_tail && within_span && within_gap {
                last_r.end = merged_end;
                span_useful = new_useful;
                if let Some(g) = groups.last_mut() {
                    g.push((s, e));
                }
                continue;
            }
        }
        coalesced.push(s..e);
        groups.push(vec![(s, e)]);
        span_useful = e - s;
    }
    Ok((coalesced, groups))
}

/// Planned `.cetra` reads for one `CoalesceMode::Point` row group.
pub(crate) struct PointRgPlan {
    /// Coalesced spans in wire order (each `(s, e)` with `s < e`).
    pub(crate) spans: Vec<Range<u64>>,
    /// For each span in `spans`, the exact `(s, e)` block / L0 ranges inside it.
    pub(crate) groups: Vec<Vec<(u64, u64)>>,
    /// Exact `(l0_payload_offset, l0_payload_end)` span if L0 payload is needed.
    pub(crate) l0_span: Option<(u64, u64)>,
    /// Physical columns needing lazy file dictionaries for `Encoding::Dict` blocks.
    pub(crate) dict_cols: Vec<usize>,
}

/// Coalesces `raw_ranges` for `CoalesceMode::Point` using bounded gap thresholds:
/// `POINT_COALESCE_MAX_GAP` (`64 KiB`) on local readers and `REMOTE_POINT_COALESCE_MAX_GAP`
/// (`256 KiB`, unconditional) on remote readers, capped at `SCAN_COALESCE_MAX_SPAN` (`4 MiB`),
/// and never crossing `retained_tail_start`.
pub(crate) fn plan_point_blocks(
    raw_ranges: &[(u64, u64)],
    is_remote: bool,
    retained_tail_start: Option<u64>,
) -> Result<CoalescedPlan, FormatError> {
    let mut sorted: Vec<(u64, u64)> = raw_ranges.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let max_gap = if is_remote {
        REMOTE_POINT_COALESCE_MAX_GAP
    } else {
        POINT_COALESCE_MAX_GAP
    };
    let mut coalesced: Vec<Range<u64>> = Vec::new();
    let mut groups: Vec<Vec<(u64, u64)>> = Vec::new();
    for &(s, e) in &sorted {
        if s > e {
            return Err(FormatError::Corrupt {
                reason: "invalid block range with start > end",
            });
        }
        if s == e {
            continue;
        }
        if let Some(last_r) = coalesced.last_mut() {
            let crosses_tail = retained_tail_start.is_some_and(|ts| last_r.start < ts && s >= ts);
            let gap = s.saturating_sub(last_r.end);
            let merged_end = last_r.end.max(e);
            let new_span_len = merged_end.saturating_sub(last_r.start);
            let within_span = e <= last_r.end || new_span_len <= SCAN_COALESCE_MAX_SPAN;
            if !crosses_tail && within_span && gap <= max_gap {
                last_r.end = merged_end;
                if let Some(g) = groups.last_mut() {
                    g.push((s, e));
                }
                continue;
            }
        }
        coalesced.push(s..e);
        groups.push(vec![(s, e)]);
    }
    Ok((coalesced, groups))
}

/// Plans all `.cetra` block and L0 payload reads for a `CoalesceMode::Point` row group.
pub(crate) fn plan_point_rg(
    meta: &CetraFileMeta,
    rg_idx: usize,
    surviving_mbs: &[usize],
    plan: &RgIoPlan,
    is_remote: bool,
    retained_tail_start: Option<u64>,
) -> Result<PointRgPlan, FormatError> {
    let rg = meta.rg_dir.get(rg_idx).ok_or(FormatError::Corrupt {
        reason: "scan row group index out of bounds",
    })?;

    let mut need_l0_payload = false;
    let mut raw_ranges: Vec<(u64, u64)> = Vec::new();
    for &pidx in plan.all_phys_cols() {
        if meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload
            && rg.l0_payload_len > 0
        {
            need_l0_payload = true;
        }
        let blks = meta.rg_blocks(pidx, rg_idx);
        let is_map = meta
            .schema_meta
            .schema
            .fields()
            .get(pidx)
            .is_some_and(|f| f.data_type.is_map_utf8());
        let in_phase1 = plan.phase1_phys_cols.contains(&pidx);
        for &mb_idx in surviving_mbs {
            if !in_phase1 && plan.phase2_skip_subcols.contains(&(mb_idx, pidx)) {
                continue;
            }
            if is_map
                && plan.phase2_map_fast_path.contains(&(mb_idx, pidx))
                && (!in_phase1 || plan.phase1_map_fast_path.contains(&(mb_idx, pidx)))
            {
                continue;
            }
            let blk = blks.get(mb_idx).ok_or(FormatError::Corrupt {
                reason: "scan mini-block index out of bounds",
            })?;
            if blk.stored_len > 0 {
                let total = (BLOCK_FRAME_HEADER_LEN as u64)
                    .checked_add(u64::from(blk.stored_len))
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "point block length overflow",
                    })?;
                let end = blk
                    .offset
                    .checked_add(total)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "point block end overflow",
                    })?;
                raw_ranges.push((blk.offset, end));
            }
        }
    }

    let l0_span = if need_l0_payload {
        let l0_end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "point RG l0_payload end overflow",
            })?;
        raw_ranges.push((rg.l0_payload_offset, l0_end));
        Some((rg.l0_payload_offset, l0_end))
    } else {
        None
    };

    let dict_cols: Vec<usize> = plan
        .all_phys_cols()
        .copied()
        .filter(|&pidx| {
            (meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                && surviving_mbs.iter().any(|&mb| {
                    meta.rg_blocks(pidx, rg_idx)
                        .get(mb)
                        .is_some_and(|b| b.encoding == Encoding::Dict)
                })
        })
        .collect();

    let (spans, groups) = plan_point_blocks(&raw_ranges, is_remote, retained_tail_start)?;
    Ok(PointRgPlan {
        spans,
        groups,
        l0_span,
        dict_cols,
    })
}

/// Builds the [`BlockCacheReader`] and optional parsed L0 payload from fetched Point RG spans.
pub(crate) fn build_point_block_reader_and_l0(
    point_plan: &PointRgPlan,
    fetched: &HashMap<(u64, u64), Bytes>,
) -> Result<(BlockCacheReader, Option<Arc<ParsedL0Payload>>), FormatError> {
    if point_plan.spans.is_empty() {
        return Ok((
            BlockCacheReader::Slice {
                base_offset: 0,
                bytes: Bytes::new(),
            },
            None,
        ));
    }

    if point_plan.spans.len() == 1 {
        let span = &point_plan.spans[0];
        let expected_range_len = span
            .end
            .checked_sub(span.start)
            .ok_or(FormatError::Corrupt {
                reason: "invalid Point RG byte range",
            })?;
        let bytes = fetched
            .get(&(span.start, span.end))
            .cloned()
            .ok_or(FormatError::Corrupt {
                reason: "missing Point RG range",
            })?;
        if bytes.len() as u64 != expected_range_len {
            return Err(FormatError::Corrupt {
                reason: "short read on Point RG range",
            });
        }

        let l0_parsed = if let Some((l0_start, l0_end)) = point_plan.l0_span {
            let rel_start = l0_start
                .checked_sub(span.start)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "L0 payload offset before Point RG range",
                })?;
            let l0_len = l0_end
                .checked_sub(l0_start)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload end overflows usize",
                })?;
            let rel_end = rel_start
                .checked_add(l0_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload end overflows usize",
                })?;
            if rel_start > rel_end || rel_end > bytes.len() {
                return Err(FormatError::Corrupt {
                    reason: "L0 payload slice out of Point RG range",
                });
            }
            Some(Arc::new(ParsedL0Payload::parse(
                bytes.slice(rel_start..rel_end),
            )?))
        } else {
            None
        };

        return Ok((
            BlockCacheReader::Slice {
                base_offset: span.start,
                bytes,
            },
            l0_parsed,
        ));
    }

    let mut fetched_vec = Vec::with_capacity(point_plan.spans.len());
    for span in &point_plan.spans {
        let expected_range_len = span
            .end
            .checked_sub(span.start)
            .ok_or(FormatError::Corrupt {
                reason: "invalid Point RG byte range",
            })?;
        let bytes = fetched
            .get(&(span.start, span.end))
            .cloned()
            .ok_or(FormatError::Corrupt {
                reason: "missing Point RG range",
            })?;
        if bytes.len() as u64 != expected_range_len {
            return Err(FormatError::Corrupt {
                reason: "short read on Point RG range",
            });
        }
        fetched_vec.push(bytes);
    }

    let block_map = unpack_coalesced_blocks(&point_plan.spans, &point_plan.groups, fetched_vec)?;
    let l0_parsed = if let Some(l0_key) = point_plan.l0_span {
        let l0_bytes = block_map
            .get(&l0_key)
            .cloned()
            .ok_or(FormatError::Corrupt {
                reason: "L0 payload slice out of Point RG range",
            })?;
        Some(Arc::new(ParsedL0Payload::parse(l0_bytes)?))
    } else {
        None
    };

    Ok((
        BlockCacheReader::Map {
            primary: Arc::new(block_map),
            fallback: None,
            missing_reason: "missing Point RG block",
            overflow_reason: "point block range overflow",
        },
        l0_parsed,
    ))
}

/// Unpack loop of `fetch_coalesced_blocks`: checks the span count, then slices each member out of its span.
pub(crate) fn unpack_coalesced_blocks(
    coalesced: &[Range<u64>],
    groups: &[Vec<(u64, u64)>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
    if fetched.len() != coalesced.len() {
        return Err(FormatError::Corrupt {
            reason: "read_ranges returned unexpected span count",
        });
    }
    if groups.len() != coalesced.len() {
        return Err(FormatError::Corrupt {
            reason: "coalesced block groups and spans differ in count",
        });
    }

    let mut map = HashMap::with_capacity(groups.iter().map(Vec::len).sum());
    for ((span, items), bytes) in coalesced.iter().zip(groups).zip(fetched) {
        let expected_span_len = span
            .end
            .checked_sub(span.start)
            .ok_or(FormatError::Corrupt {
                reason: "invalid coalesced span",
            })?;
        if bytes.len() as u64 != expected_span_len {
            return Err(FormatError::Corrupt {
                reason: "short read on coalesced block range",
            });
        }
        for &(s, e) in items {
            let rel_s = s
                .checked_sub(span.start)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "coalesced subrange start out of bounds",
                })?;
            let rel_e = e
                .checked_sub(span.start)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "coalesced subrange end out of bounds",
                })?;
            if rel_s > rel_e || rel_e > bytes.len() {
                return Err(FormatError::Corrupt {
                    reason: "coalesced subrange slice out of bounds",
                });
            }
            map.insert((s, e), bytes.slice(rel_s..rel_e));
        }
    }
    Ok(map)
}

pub(crate) fn fetch_coalesced_blocks(
    reader: &dyn RangeReader,
    raw_ranges: &[(u64, u64)],
    retained_tail_start: Option<u64>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
    if raw_ranges.is_empty() {
        return Ok(HashMap::new());
    }
    let (coalesced, groups) =
        plan_coalesced_blocks(raw_ranges, reader.is_remote(), retained_tail_start)?;
    let fetched = reader.read_ranges(&coalesced)?;
    unpack_coalesced_blocks(&coalesced, &groups, fetched)
}

/// Planning step of `fetch_exact_blocks`: copies, sorts, and deduplicates `raw_ranges`, rejects `start > end`,
/// and returns the exact ranges to read in sorted order. Empty input yields no ranges. Performs no I/O.
pub(crate) fn plan_exact_blocks(raw_ranges: &[(u64, u64)]) -> Result<Vec<Range<u64>>, FormatError> {
    let mut sorted: Vec<(u64, u64)> = raw_ranges.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.iter().any(|&(s, e)| s > e) {
        return Err(FormatError::Corrupt {
            reason: "invalid block range with start > end",
        });
    }
    Ok(sorted.iter().map(|&(s, e)| s..e).collect())
}

/// Unpack step of `fetch_exact_blocks`: checks the span count, then the exact length of every range, and
/// builds the `(start, end) -> bytes` map. Performs no I/O.
pub(crate) fn unpack_exact_blocks(
    ranges: &[Range<u64>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
    if fetched.len() != ranges.len() {
        return Err(FormatError::Corrupt {
            reason: "read_ranges returned unexpected span count",
        });
    }
    let mut map = HashMap::with_capacity(ranges.len());
    for (range, bytes) in ranges.iter().zip(fetched) {
        let Some(len) = range.end.checked_sub(range.start) else {
            return Err(FormatError::Corrupt {
                reason: "invalid block range with start > end",
            });
        };
        if bytes.len() as u64 != len {
            return Err(FormatError::Corrupt {
                reason: "short read on exact block range",
            });
        }
        map.insert((range.start, range.end), bytes);
    }
    Ok(map)
}

/// Exact-range reads (used when `staged_exact_reads == true`): one `read_ranges` call over the sorted, deduped
/// ranges, with no gap-coalescing. Empty input performs no read.
pub(crate) fn fetch_exact_blocks(
    reader: &dyn RangeReader,
    raw_ranges: &[(u64, u64)],
) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
    if raw_ranges.is_empty() {
        return Ok(HashMap::new());
    }
    let ranges = plan_exact_blocks(raw_ranges)?;
    let fetched = reader.read_ranges(&ranges)?;
    unpack_exact_blocks(&ranges, fetched)
}

pub(crate) fn resolve_time_column(
    schema: &FormatSchema,
    time_range: &TimeRange,
) -> Result<Option<usize>, FormatError> {
    if time_range.is_all() {
        return Ok(None);
    }
    let Some(col_name) = time_range.column.as_deref() else {
        return Err(FormatError::SchemaMismatch {
            reason: "time_range bounds require a column name",
        });
    };
    let Some(cidx) = schema.index_of(col_name) else {
        return Ok(None);
    };
    if !matches!(
        schema.fields()[cidx].data_type,
        PhysicalType::Timestamp {
            unit: TimeUnit::Nanosecond,
            ..
        }
    ) {
        return Err(FormatError::SchemaMismatch {
            reason: "time_range column is not nanosecond Timestamp",
        });
    }
    Ok(Some(cidx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_coalesced_blocks_rejects_group_span_count_mismatch() {
        let coalesced = std::slice::from_ref(&(0u64..4));
        let groups: Vec<Vec<(u64, u64)>> = Vec::new();
        assert!(matches!(
            unpack_coalesced_blocks(coalesced, &groups, vec![Bytes::from_static(b"abcd")]),
            Err(FormatError::Corrupt {
                reason: "coalesced block groups and spans differ in count"
            })
        ));
    }

    #[test]
    fn plan_and_unpack_exact_blocks_validation() {
        let reversed = Range {
            start: 5u64,
            end: 3,
        };
        assert_eq!(
            plan_exact_blocks(&[]).expect("empty plan"),
            Vec::<Range<u64>>::new()
        );
        assert_eq!(
            plan_exact_blocks(&[(4, 8), (0, 4), (0, 4)]).expect("sorted plan"),
            vec![0..4, 4..8]
        );
        assert!(matches!(
            plan_exact_blocks(&[(5, 3)]),
            Err(FormatError::Corrupt {
                reason: "invalid block range with start > end"
            })
        ));
        assert!(matches!(
            unpack_exact_blocks(std::slice::from_ref(&(0u64..4)), Vec::new()),
            Err(FormatError::Corrupt {
                reason: "read_ranges returned unexpected span count"
            })
        ));
        assert!(matches!(
            unpack_exact_blocks(
                std::slice::from_ref(&reversed),
                vec![Bytes::from_static(b"abc")]
            ),
            Err(FormatError::Corrupt {
                reason: "invalid block range with start > end"
            })
        ));
        assert!(matches!(
            unpack_exact_blocks(
                std::slice::from_ref(&(0u64..4)),
                vec![Bytes::from_static(b"abc")]
            ),
            Err(FormatError::Corrupt {
                reason: "short read on exact block range"
            })
        ));
        let map = unpack_exact_blocks(
            &[0..4, 4..6],
            vec![Bytes::from_static(b"abcd"), Bytes::from_static(b"ef")],
        )
        .expect("exact map");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&(0, 4)).map(|b| b.as_ref()), Some(&b"abcd"[..]));
        assert_eq!(map.get(&(4, 6)).map(|b| b.as_ref()), Some(&b"ef"[..]));
    }
}
