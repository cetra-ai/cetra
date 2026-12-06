//! Bounded LRU cache for decoded Statam file metadata (`CetraFileMeta`) and
//! `.ctpk` chunk pack TOCs (`PackToc`), weighted by `memory_bytes()`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use cetra_format::{CetraFileMeta, PackToc};

use crate::catalog::FileId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MetaCacheKey {
    File(FileId),
    Pack([u8; 16]),
}

#[derive(Debug, Clone)]
enum MetaCacheValue {
    Statam(Arc<CetraFileMeta>),
    Pack(Arc<PackToc>),
}

impl MetaCacheValue {
    fn memory_bytes(&self) -> usize {
        match self {
            Self::Statam(meta) => meta.memory_bytes(),
            Self::Pack(toc) => toc.memory_bytes(),
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    value: MetaCacheValue,
    bytes: usize,
    tick: u64,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<MetaCacheKey, CacheEntry>,
    order: BTreeMap<u64, MetaCacheKey>,
    next_tick: u64,
    bytes: usize,
    evictions: u64,
}

impl CacheState {
    fn next_tick(&mut self) -> u64 {
        let tick = self.next_tick;
        self.next_tick = self.next_tick.wrapping_add(1);
        tick
    }

    fn remove_entry(&mut self, key: MetaCacheKey) {
        if let Some(old) = self.entries.remove(&key) {
            self.order.remove(&old.tick);
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }
}

/// Counters of the in-memory metadata cache (Hot Tails and `.ctpk` Pack TOCs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataCacheStats {
    /// Metadata lookups served from cache.
    pub hits: u64,
    /// Metadata lookups that missed the cache.
    pub misses: u64,
    /// Entries currently resident in the cache.
    pub entries: u64,
    /// Estimated heap bytes currently resident in the cache.
    pub bytes: u64,
    /// Configured cache capacity in bytes (`0` when disabled).
    pub max_bytes: u64,
    /// Entries evicted due to capacity pressure (LRU or weight-refresh overflow).
    pub evictions: u64,
}

/// Bounded LRU cache of Statam file Hot Tails and `.ctpk` Pack TOCs, weighted by
/// `memory_bytes()`. `max_bytes == 0` disables caching.
#[derive(Debug)]
pub(crate) struct MetadataCache {
    max_bytes: usize,
    state: Mutex<CacheState>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl MetadataCache {
    /// Creates a metadata cache bounded at `max_bytes` (`0` disables caching).
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            state: Mutex::new(CacheState::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get_raw(&self, key: MetaCacheKey) -> Option<MetaCacheValue> {
        if self.max_bytes == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let mut state = self.lock();
        if !state.entries.contains_key(&key) {
            drop(state);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let new_tick = state.next_tick();
        let entry = state.entries.get_mut(&key)?;
        let old_tick = entry.tick;
        entry.tick = new_tick;
        let value = entry.value.clone();
        state.order.remove(&old_tick);
        state.order.insert(new_tick, key);
        drop(state);
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(value)
    }

    fn insert_raw(&self, key: MetaCacheKey, value: MetaCacheValue) {
        if self.max_bytes == 0 {
            return;
        }
        let weight = value.memory_bytes().max(1);
        let mut state = self.lock();
        state.remove_entry(key);
        if weight > self.max_bytes {
            return;
        }
        while state.bytes.saturating_add(weight) > self.max_bytes {
            let Some((_, oldest_key)) = state.order.pop_first() else {
                break;
            };
            if let Some(old) = state.entries.remove(&oldest_key) {
                state.bytes = state.bytes.saturating_sub(old.bytes);
                state.evictions = state.evictions.saturating_add(1);
            }
        }
        let tick = state.next_tick();
        state.order.insert(tick, key);
        state.entries.insert(
            key,
            CacheEntry {
                value,
                bytes: weight,
                tick,
            },
        );
        state.bytes = state.bytes.saturating_add(weight);
    }

    /// Looks up cached `.cetra` metadata for `id`, refreshing its LRU recency on hit.
    pub(crate) fn get_cetra(&self, id: FileId) -> Option<Arc<CetraFileMeta>> {
        match self.get_raw(MetaCacheKey::File(id))? {
            MetaCacheValue::Statam(meta) => Some(meta),
            MetaCacheValue::Pack(_) => None,
        }
    }

    /// Inserts or replaces `.cetra` metadata for `id`.
    pub(crate) fn insert_cetra(&self, id: FileId, meta: Arc<CetraFileMeta>) {
        self.insert_raw(MetaCacheKey::File(id), MetaCacheValue::Statam(meta));
    }

    /// Looks up cached `.ctpk` pack TOC for `pack_id`, refreshing its LRU recency on hit.
    pub(crate) fn get_pack(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
        match self.get_raw(MetaCacheKey::Pack(pack_id))? {
            MetaCacheValue::Pack(toc) => Some(toc),
            MetaCacheValue::Statam(_) => None,
        }
    }

    /// Inserts or replaces `.ctpk` pack TOC for `pack_id`.
    pub(crate) fn insert_pack(&self, pack_id: [u8; 16], toc: Arc<PackToc>) {
        self.insert_raw(MetaCacheKey::Pack(pack_id), MetaCacheValue::Pack(toc));
    }

    /// Removes `.cetra` metadata for `id` from the cache if present.
    pub(crate) fn invalidate_file(&self, id: FileId) {
        let mut state = self.lock();
        state.remove_entry(MetaCacheKey::File(id));
    }

    /// Removes `.ctpk` pack TOC for `pack_id` from the cache if present.
    pub(crate) fn invalidate_pack(&self, pack_id: [u8; 16]) {
        let mut state = self.lock();
        state.remove_entry(MetaCacheKey::Pack(pack_id));
    }

    fn refresh_entry_weight(&self, key: MetaCacheKey) {
        if self.max_bytes == 0 {
            return;
        }
        let mut state = self.lock();
        let Some((old_weight, new_weight, old_tick)) = state
            .entries
            .get(&key)
            .map(|entry| (entry.bytes, entry.value.memory_bytes().max(1), entry.tick))
        else {
            return;
        };
        if new_weight == old_weight {
            return;
        }
        state.bytes = state
            .bytes
            .saturating_sub(old_weight)
            .saturating_add(new_weight);
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.bytes = new_weight;
        }
        if new_weight > self.max_bytes {
            state.remove_entry(key);
            state.evictions = state.evictions.saturating_add(1);
            return;
        }
        state.order.remove(&old_tick);
        let new_tick = state.next_tick();
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.tick = new_tick;
        }
        state.order.insert(new_tick, key);
        while state.bytes > self.max_bytes {
            let Some((oldest_tick, oldest_key)) = state.order.pop_first() else {
                break;
            };
            if oldest_key == key {
                state.order.insert(oldest_tick, oldest_key);
                break;
            }
            if let Some(old) = state.entries.remove(&oldest_key) {
                state.bytes = state.bytes.saturating_sub(old.bytes);
                state.evictions = state.evictions.saturating_add(1);
            }
        }
    }

    /// Recomputes and accounts for lazy heap growth on cached `.ctpk` pack TOC `pack_id`.
    pub(crate) fn refresh_pack_weight(&self, pack_id: [u8; 16]) {
        self.refresh_entry_weight(MetaCacheKey::Pack(pack_id));
    }

    /// Recomputes and accounts for lazy heap growth on cached `.cetra` metadata `file_id`.
    pub(crate) fn refresh_cetra_weight(&self, file_id: FileId) {
        self.refresh_entry_weight(MetaCacheKey::File(file_id));
    }

    #[cfg(test)]
    fn insert_with_weight_for_test(&self, key: MetaCacheKey, value: MetaCacheValue, weight: usize) {
        let mut state = self.lock();
        state.remove_entry(key);
        let tick = state.next_tick();
        state.order.insert(tick, key);
        state.entries.insert(
            key,
            CacheEntry {
                value,
                bytes: weight,
                tick,
            },
        );
        state.bytes = state.bytes.saturating_add(weight);
    }

    /// Snapshot of cache hit/miss, occupancy, capacity, and eviction counters.
    pub(crate) fn stats(&self) -> MetadataCacheStats {
        let state = self.lock();
        MetadataCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries: state.entries.len() as u64,
            bytes: state.bytes as u64,
            max_bytes: self.max_bytes as u64,
            evictions: state.evictions,
        }
    }

    /// Currently cached metadata bytes.
    pub(crate) fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Total cache hits.
    #[cfg(test)]
    pub(crate) fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Total cache misses.
    #[cfg(test)]
    pub(crate) fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use cetra_format::{
        CetraFileMeta, CetraWriter, ChunkPackBuilder, ChunkPackReader, DecodedBatch, DecodedColumn,
        DecodedFlat, DecodedFlatColumn, FormatField, FormatSchema, PackToc, PackWriteOptions,
        PhysicalType, SliceReader, TimeUnit, WriteOptions, WriteProfile,
    };
    use uuid::Uuid;

    use super::*;

    fn sample_statam_meta_with_col(num_rows: usize, col_name: &str) -> Arc<CetraFileMeta> {
        let schema = FormatSchema::try_new_arc(vec![FormatField::new(
            col_name,
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some("UTC".to_owned()),
            },
            false,
        )])
        .unwrap();
        let values: Vec<i64> = (0..num_rows as i64).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values,
                        unit: TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            )],
            num_rows,
        )
        .unwrap();
        let mut buf = Cursor::new(Vec::new());
        let opts = WriteOptions::new(WriteProfile::L0Fast);
        let mut w = CetraWriter::new(&mut buf, schema, opts, None).unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        let rr = SliceReader::new(buf.into_inner());
        Arc::new(CetraFileMeta::read_from(&rr, None).unwrap())
    }

    fn sample_statam_meta(num_rows: usize) -> Arc<CetraFileMeta> {
        sample_statam_meta_with_col(num_rows, "start_time")
    }

    fn sample_pack_toc(pack_id: [u8; 16]) -> Arc<PackToc> {
        let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        builder
            .intern_chunk(b"hello statam payload chunk data")
            .unwrap();
        let mut buf = Cursor::new(Vec::new());
        builder.finish(&mut buf).unwrap();
        let rr = SliceReader::new(buf.into_inner());
        PackToc::read_from_with_hint(&rr, None).unwrap().0
    }

    fn id(n: u128) -> FileId {
        FileId(Uuid::from_u128(n))
    }

    #[test]
    fn lru_eviction_and_zero_disables_cache() {
        let m1 = sample_statam_meta(10);
        let m2 = sample_statam_meta(20);
        let m3 = sample_statam_meta(30);
        let single_size = m1.memory_bytes();
        assert!(single_size > 0);
        assert_eq!(single_size, m2.memory_bytes());
        assert_eq!(single_size, m3.memory_bytes());

        // Zero capacity disables caching completely.
        let disabled = MetadataCache::new(0);
        disabled.insert_cetra(id(1), Arc::clone(&m1));
        assert_eq!(disabled.bytes(), 0);
        assert!(disabled.get_cetra(id(1)).is_none());
        assert_eq!(disabled.hits(), 0);
        assert_eq!(disabled.misses(), 1);

        // Capacity for 2 entries: inserting 3 evicts the least-recently-used.
        let cache = MetadataCache::new(single_size * 2);
        cache.insert_cetra(id(1), Arc::clone(&m1));
        cache.insert_cetra(id(2), Arc::clone(&m2));
        assert_eq!(cache.bytes(), single_size * 2);

        // Touch id(1) so id(2) becomes the LRU entry.
        assert_eq!(cache.get_cetra(id(1)).unwrap().postscript.row_count, 10);
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 0);

        // Inserting id(3) evicts id(2), keeping id(1) and id(3).
        cache.insert_cetra(id(3), Arc::clone(&m3));
        assert_eq!(cache.bytes(), single_size * 2);
        assert!(cache.get_cetra(id(2)).is_none());
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.get_cetra(id(1)).unwrap().postscript.row_count, 10);
        assert_eq!(cache.get_cetra(id(3)).unwrap().postscript.row_count, 30);
        assert_eq!(cache.hits(), 3);

        cache.invalidate_file(id(1));
        assert_eq!(cache.bytes(), single_size);
        assert!(cache.get_cetra(id(1)).is_none());
        assert_eq!(cache.misses(), 2);
    }

    #[test]
    fn caches_and_invalidates_pack_tocs_alongside_statam_meta() {
        let m1 = sample_statam_meta(5);
        let p1 = sample_pack_toc([1u8; 16]);
        let total = m1.memory_bytes() + p1.memory_bytes();
        let cache = MetadataCache::new(total);

        cache.insert_cetra(id(1), Arc::clone(&m1));
        cache.insert_pack([1u8; 16], Arc::clone(&p1));
        assert_eq!(cache.bytes(), total);
        assert_eq!(cache.get_cetra(id(1)).unwrap().postscript.row_count, 5);
        assert_eq!(
            cache.get_pack([1u8; 16]).unwrap().postscript.pack_id,
            [1u8; 16]
        );

        cache.invalidate_pack([1u8; 16]);
        assert!(cache.get_pack([1u8; 16]).is_none());
        assert_eq!(cache.bytes(), m1.memory_bytes());
        assert!(cache.get_cetra(id(1)).is_some());
    }

    fn build_pack_bytes(pack_id: [u8; 16], chunks: usize) -> Vec<u8> {
        let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        for i in 0..chunks {
            let payload =
                format!("pack-chunk-{i:04}-payload-trigram-data-abcdefghijklmnopqrstuvwxyz-{i}");
            builder.intern_chunk(payload.as_bytes()).unwrap();
        }
        let mut buf = Cursor::new(Vec::new());
        builder.finish(&mut buf).unwrap();
        buf.into_inner()
    }

    #[test]
    fn refresh_pack_weight_and_statam_weight_evict_older_entries_when_lazy_cache_grows() {
        // 1. Real lazy PackToc growth: trigger trigram_cache load and verify MRU bump + eviction.
        let pack_id = [9u8; 16];
        let pack_bytes = build_pack_bytes(pack_id, 64);
        let toc = PackToc::read_from_with_hint(&SliceReader::new(pack_bytes.clone()), Some(64))
            .unwrap()
            .0;
        let initial_pack_bytes = toc.memory_bytes();

        // Populate lazy trigram section on a throwaway reader first to measure exact grown size.
        let probe_toc =
            PackToc::read_from_with_hint(&SliceReader::new(pack_bytes.clone()), Some(64))
                .unwrap()
                .0;
        let _ = ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(pack_bytes.clone())),
            Arc::clone(&probe_toc),
        )
        .unwrap()
        .read_pack_trigram_bloom()
        .unwrap();
        let grown_pack_bytes = probe_toc.memory_bytes();
        assert!(
            grown_pack_bytes > initial_pack_bytes,
            "expected lazy trigram load to grow PackToc::memory_bytes() ({initial_pack_bytes} -> {grown_pack_bytes})"
        );

        let m_old = sample_statam_meta(1);
        let m_mid = sample_statam_meta(2);
        let m_size = m_old.memory_bytes();

        // Capacity fits `grown_pack_bytes + m_size` (tight enough that keeping both m_old and m_mid overflows).
        let cap = grown_pack_bytes + m_size;
        assert!(initial_pack_bytes + m_size * 2 <= cap || grown_pack_bytes > initial_pack_bytes);
        // Ensure initial_pack_bytes + m_size <= cap, and test with m_old + pack + m_mid:
        // Use capacity = grown_pack_bytes + m_size, where m_old is inserted BEFORE pack, or
        // touch m_mid after pack so m_old is oldest, pack is refreshed (becomes MRU), and m_old is evicted!
        let cache = MetadataCache::new(cap);
        cache.insert_cetra(id(10), Arc::clone(&m_old));
        cache.insert_pack(pack_id, Arc::clone(&toc));
        // If `initial_pack_bytes + 2 * m_size <= cap`, insert m_mid too so all 3 initially fit.
        let inserted_mid = if initial_pack_bytes + m_size * 2 <= cap {
            cache.insert_cetra(id(11), Arc::clone(&m_mid));
            assert_eq!(cache.bytes(), initial_pack_bytes + m_size * 2);
            true
        } else {
            assert_eq!(cache.bytes(), initial_pack_bytes + m_size);
            false
        };

        // Load lazy trigram section on the cached `toc`, then refresh weight.
        let reader = ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(pack_bytes)),
            Arc::clone(&toc),
        )
        .unwrap();
        let _ = reader.read_pack_trigram_bloom().unwrap();
        assert_eq!(toc.memory_bytes(), grown_pack_bytes);

        cache.refresh_pack_weight(pack_id);
        assert!(cache.bytes() <= cap);
        // `pack_id` was bumped to MRU and fits (`grown_pack_bytes <= cap`), so it MUST remain.
        assert!(cache.get_pack(pack_id).is_some());
        if inserted_mid {
            // `id(10)` (oldest) was evicted, `id(11)` (newer) survived.
            assert!(cache.get_cetra(id(10)).is_none());
            assert!(cache.get_cetra(id(11)).is_some());
            assert_eq!(cache.bytes(), grown_pack_bytes + m_size);
        } else {
            // Even if only `id(10)` was present and `grown_pack_bytes + m_size == cap`, `id(10)` fits.
            assert!(cache.get_cetra(id(10)).is_some());
        }

        // Exact-fit test: `max_bytes == grown_pack_bytes`: refreshing when self alone fits MUST NOT evict self.
        let exact_cache = MetadataCache::new(grown_pack_bytes);
        let toc_exact = PackToc::read_from_with_hint(
            &SliceReader::new(build_pack_bytes([7u8; 16], 64)),
            Some(64),
        )
        .unwrap()
        .0;
        exact_cache.insert_cetra(id(20), Arc::clone(&m_old));
        exact_cache.insert_pack([7u8; 16], Arc::clone(&toc_exact));
        let exact_reader = ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(build_pack_bytes([7u8; 16], 64))),
            Arc::clone(&toc_exact),
        )
        .unwrap();
        let _ = exact_reader.read_pack_trigram_bloom().unwrap();
        exact_cache.refresh_pack_weight([7u8; 16]);
        assert!(exact_cache.get_cetra(id(20)).is_none());
        assert!(exact_cache.get_pack([7u8; 16]).is_some());
        assert_eq!(exact_cache.bytes(), grown_pack_bytes);

        // Oversized self test: when grown weight > max_bytes, refresh removes self cleanly.
        let tiny_cache = MetadataCache::new(grown_pack_bytes - 1);
        let toc_tiny = PackToc::read_from_with_hint(
            &SliceReader::new(build_pack_bytes([8u8; 16], 64)),
            Some(64),
        )
        .unwrap()
        .0;
        tiny_cache.insert_pack([8u8; 16], Arc::clone(&toc_tiny));
        let tiny_reader = ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(build_pack_bytes([8u8; 16], 64))),
            Arc::clone(&toc_tiny),
        )
        .unwrap();
        let _ = tiny_reader.read_pack_trigram_bloom().unwrap();
        tiny_cache.refresh_pack_weight([8u8; 16]);
        assert!(tiny_cache.get_pack([8u8; 16]).is_none());
        assert_eq!(tiny_cache.bytes(), 0);

        // 2. CetraFileMeta weight refresh: MRU bump, older eviction, exact fit, and oversized removal.
        let long_col = "s".repeat(2048);
        let sm_big = sample_statam_meta_with_col(10, &long_col);
        let sm_weight = sm_big.memory_bytes();
        assert!(sm_weight > m_size);
        let statam_cache = MetadataCache::new(sm_weight);
        statam_cache.insert_cetra(id(30), Arc::clone(&m_old));
        // Simulate smaller pre-lazy-load weight on id(31) so id(30) and id(31) initially coexist.
        statam_cache.insert_with_weight_for_test(
            MetaCacheKey::File(id(31)),
            MetaCacheValue::Statam(Arc::clone(&sm_big)),
            1,
        );
        assert_eq!(statam_cache.bytes(), m_size + 1);
        // Touch id(30) so id(31) would be LRU if refresh did not bump id(31) to MRU.
        assert!(statam_cache.get_cetra(id(30)).is_some());
        statam_cache.refresh_cetra_weight(id(31));
        assert!(statam_cache.get_cetra(id(30)).is_none());
        assert!(statam_cache.get_cetra(id(31)).is_some());
        assert_eq!(statam_cache.bytes(), sm_weight);

        // Oversized CetraFileMeta removes self and keeps other entry intact.
        let small_statam_cache = MetadataCache::new(sm_weight - 1);
        small_statam_cache.insert_cetra(id(40), Arc::clone(&m_old));
        small_statam_cache.insert_with_weight_for_test(
            MetaCacheKey::File(id(41)),
            MetaCacheValue::Statam(Arc::clone(&sm_big)),
            1,
        );
        assert_eq!(small_statam_cache.bytes(), m_size + 1);
        small_statam_cache.refresh_cetra_weight(id(41));
        assert!(small_statam_cache.get_cetra(id(41)).is_none());
        assert!(small_statam_cache.get_cetra(id(40)).is_some());
        assert_eq!(small_statam_cache.bytes(), m_size);

        // Absent-key and zero-capacity no-ops.
        small_statam_cache.refresh_cetra_weight(id(999));
        let zero_cache = MetadataCache::new(0);
        zero_cache.refresh_pack_weight(pack_id);
        zero_cache.refresh_cetra_weight(id(1));
        assert_eq!(zero_cache.bytes(), 0);
    }

    #[test]
    fn metadata_cache_stats_evictions_distinguish_capacity_evictions_from_rejections_and_invalidations()
     {
        let m1 = sample_statam_meta(1);
        let m2 = sample_statam_meta(2);
        let m3 = sample_statam_meta(3);
        let single_size = m1.memory_bytes();
        let cap = single_size * 2;
        let cache = MetadataCache::new(cap);

        // (a) Initial oversized rejection does not count as an eviction.
        let oversized = sample_statam_meta_with_col(1, &"x".repeat(cap + 1024));
        assert!(oversized.memory_bytes() > cap);
        cache.insert_cetra(id(100), oversized);
        assert_eq!(
            cache.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 0,
                entries: 0,
                bytes: 0,
                max_bytes: cap as u64,
                evictions: 0,
            }
        );
        assert!(cache.get_cetra(id(100)).is_none());

        // (b) Explicit invalidations and (c) same-key overwrites do not count as evictions.
        cache.insert_cetra(id(1), Arc::clone(&m1));
        cache.insert_cetra(id(1), Arc::clone(&m2));
        assert_eq!(
            cache.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 1,
                entries: 1,
                bytes: single_size as u64,
                max_bytes: cap as u64,
                evictions: 0,
            }
        );
        cache.invalidate_file(id(1));
        assert_eq!(
            cache.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 1,
                entries: 0,
                bytes: 0,
                max_bytes: cap as u64,
                evictions: 0,
            }
        );

        let p1 = sample_pack_toc([1u8; 16]);
        let p1_size = p1.memory_bytes();
        let pack_cache = MetadataCache::new(p1_size);
        pack_cache.insert_pack([1u8; 16], p1);
        pack_cache.invalidate_pack([1u8; 16]);
        assert_eq!(
            pack_cache.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 0,
                entries: 0,
                bytes: 0,
                max_bytes: p1_size as u64,
                evictions: 0,
            }
        );

        // (d) LRU eviction increments `evictions`.
        cache.insert_cetra(id(1), Arc::clone(&m1));
        cache.insert_cetra(id(2), Arc::clone(&m2));
        assert!(cache.get_cetra(id(1)).is_some());
        cache.insert_cetra(id(3), Arc::clone(&m3));
        assert!(cache.get_cetra(id(2)).is_none());
        assert_eq!(
            cache.stats(),
            MetadataCacheStats {
                hits: 1,
                misses: 2,
                entries: 2,
                bytes: (single_size * 2) as u64,
                max_bytes: cap as u64,
                evictions: 1,
            }
        );

        // (e) `refresh_entry_weight` LRU eviction and oversized-self removal increment `evictions`.
        let sm_big = sample_statam_meta_with_col(10, &"s".repeat(2048));
        let sm_weight = sm_big.memory_bytes();
        assert!(sm_weight > single_size);

        let refresh_lru = MetadataCache::new(sm_weight);
        refresh_lru.insert_cetra(id(10), Arc::clone(&m1));
        refresh_lru.insert_with_weight_for_test(
            MetaCacheKey::File(id(11)),
            MetaCacheValue::Statam(Arc::clone(&sm_big)),
            1,
        );
        refresh_lru.refresh_cetra_weight(id(11));
        assert_eq!(
            refresh_lru.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 0,
                entries: 1,
                bytes: sm_weight as u64,
                max_bytes: sm_weight as u64,
                evictions: 1,
            }
        );

        let refresh_oversized = MetadataCache::new(sm_weight - 1);
        refresh_oversized.insert_cetra(id(20), Arc::clone(&m1));
        refresh_oversized.insert_with_weight_for_test(
            MetaCacheKey::File(id(21)),
            MetaCacheValue::Statam(Arc::clone(&sm_big)),
            1,
        );
        refresh_oversized.refresh_cetra_weight(id(21));
        assert_eq!(
            refresh_oversized.stats(),
            MetadataCacheStats {
                hits: 0,
                misses: 0,
                entries: 1,
                bytes: single_size as u64,
                max_bytes: (sm_weight - 1) as u64,
                evictions: 1,
            }
        );
    }

    #[test]
    fn metadata_cache_concurrent_eviction_stress_maintains_bounds_and_stats() {
        let metas: Vec<Arc<CetraFileMeta>> = (0..16)
            .map(|i| {
                if i % 4 == 0 {
                    sample_statam_meta_with_col(i + 1, &"k".repeat(512))
                } else {
                    sample_statam_meta(i + 1)
                }
            })
            .collect();
        let packs: Vec<([u8; 16], Arc<PackToc>)> = (0..4_u8)
            .map(|i| {
                let pack_id = [i + 1; 16];
                (pack_id, sample_pack_toc(pack_id))
            })
            .collect();
        let single_size = metas[1].memory_bytes();
        let cap = single_size.max(packs[0].1.memory_bytes()) * 3;
        let cache = Arc::new(MetadataCache::new(cap));

        let handles: Vec<_> = (0..8)
            .map(|tid| {
                let cache = Arc::clone(&cache);
                let metas = metas.clone();
                let packs = packs.clone();
                std::thread::spawn(move || {
                    for iter in 0..250_usize {
                        let key_idx = ((tid * 37 + iter * 13) % metas.len()) as u128 + 1;
                        let meta = Arc::clone(&metas[(tid + iter) % metas.len()]);
                        let (pack_id, pack_toc) = &packs[(tid + iter) % packs.len()];
                        match (tid + iter) % 6 {
                            0 | 1 => cache.insert_cetra(id(key_idx), meta),
                            2 => {
                                let _ = cache.get_cetra(id(key_idx));
                                cache.refresh_cetra_weight(id(key_idx));
                            }
                            3 => cache.insert_pack(*pack_id, Arc::clone(pack_toc)),
                            4 => {
                                let _ = cache.get_pack(*pack_id);
                                cache.refresh_pack_weight(*pack_id);
                            }
                            _ => {
                                cache.invalidate_file(id(key_idx));
                                cache.invalidate_pack(*pack_id);
                            }
                        }
                        let stats = cache.stats();
                        assert!(
                            stats.bytes <= stats.max_bytes,
                            "cache bytes {} exceeded max_bytes {}",
                            stats.bytes,
                            stats.max_bytes
                        );
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }

        let final_stats = cache.stats();
        let state = cache.lock();
        assert!(final_stats.bytes <= final_stats.max_bytes);
        assert_eq!(final_stats.entries, state.entries.len() as u64);
        assert_eq!(final_stats.bytes, state.bytes as u64);
        assert!(final_stats.evictions > 0);
        assert!(final_stats.hits + final_stats.misses > 0);
    }
}
