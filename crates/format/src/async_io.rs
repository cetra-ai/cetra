//! Runtime-agnostic asynchronous `.cetra` readers.
//!
//! [`AsyncRangeReader`] and [`AsyncPackResolver`] are the I/O boundary. The readers in this module
//! drive the pure Sans-I/O machines ([`OpenMachine`], [`PackOpenMachine`], [`ScanMachine`],
//! [`TakeRowsMachine`]) by awaiting the byte ranges they request. Nothing here blocks or spawns:
//! there is no `block_on`, and no runtime dependency.
//!
//! On native targets the futures and the reader types are `Send` (so they can run on
//! `tokio::spawn` or DataFusion). On `wasm32` the traits and futures are `!Send`.

use std::collections::{HashMap, hash_map::Entry};
use std::fmt;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use bytes::Bytes;

use crate::column::DecodedBatch;
use crate::error::FormatError;
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::{MAX_RETAINED_TAIL_BYTES, validate_range};
use crate::payload::pack::opened_pack_toc_from_external_hint;
use crate::reader::{CetraFileMeta, ScanRequest};
use crate::sans_io::{
    IoTarget, OpenMachine, OpenStep, OpenedCetraMeta, OpenedPackToc, PackOpenMachine,
    PackOpenRequest, PackOpenStep, ScanMachine, ScanStep, TakeRowsMachine, TargetRangeRequest,
};

/// Target-gated boxed future (`Send` on native for `tokio::spawn` / DataFusion; `!Send` on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Target-gated boxed future (`!Send` on `wasm32`).
#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Target-gated [`MemoryBudget`] trait object used by the async drivers. `Send` on native so the
/// futures stay `Send`; `!Send` on `wasm32`.
#[cfg(not(target_arch = "wasm32"))]
pub type AsyncMemoryBudget<'a> = dyn MemoryBudget + Send + 'a;
/// Target-gated [`MemoryBudget`] trait object used by the async drivers (`!Send` on `wasm32`).
#[cfg(target_arch = "wasm32")]
pub type AsyncMemoryBudget<'a> = dyn MemoryBudget + 'a;

/// Asynchronous byte-range reader (`Send + Sync` on native; `!Send` on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub trait AsyncRangeReader: Send + Sync {
    /// Total length of the underlying file/object in bytes.
    fn file_len(&self) -> u64;

    /// Reads an exact byte range `[range.start .. range.end)`.
    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>>;

    /// Reads a batch of byte ranges in order. Defaults to sequential [`Self::read_range`] calls.
    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
    ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(ranges.len());
            for range in ranges {
                out.push(self.read_range(range.clone()).await?);
            }
            Ok(out)
        })
    }

    /// Returns `true` when backed by a high-latency remote store (default: `true`).
    fn is_remote(&self) -> bool {
        true
    }

    /// If this reader already fetched and cached a trailing byte slice during open (e.g., via
    /// an HTTP suffix-range GET), returns its length in bytes so [`AsyncCetraReader`] and
    /// [`open_pack_async`] can align their initial tail request to hit it with 0 extra I/O.
    /// Defaults to `None`.
    fn cached_tail_len(&self) -> Option<u32> {
        None
    }
}

/// Asynchronous byte-range reader (`!Send` on `wasm32`).
#[cfg(target_arch = "wasm32")]
pub trait AsyncRangeReader {
    /// Total length of the underlying file/object in bytes.
    fn file_len(&self) -> u64;

    /// Reads an exact byte range `[range.start .. range.end)`.
    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>>;

    /// Reads a batch of byte ranges in order. Defaults to sequential [`Self::read_range`] calls.
    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
    ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(ranges.len());
            for range in ranges {
                out.push(self.read_range(range.clone()).await?);
            }
            Ok(out)
        })
    }

    /// Returns `true` when backed by a high-latency remote store (default: `true`).
    fn is_remote(&self) -> bool {
        true
    }

    /// If this reader already fetched and cached a trailing byte slice during open (e.g., via
    /// an HTTP suffix-range GET), returns its length in bytes so [`AsyncCetraReader`] and
    /// [`open_pack_async`] can align their initial tail request to hit it with 0 extra I/O.
    /// Defaults to `None`.
    fn cached_tail_len(&self) -> Option<u32> {
        None
    }
}

/// Maximum byte span fetched by a hinted pack open (`1 MiB`, matching `MAX_RETAINED_TAIL_BYTES`).
pub(crate) const MAX_HINTED_PACK_TAIL_BYTES: u64 = MAX_RETAINED_TAIL_BYTES as u64;

/// Computes the start offset of the single bounded tail GET covering `TOC` plus (when they fit
/// within [`MAX_HINTED_PACK_TAIL_BYTES`]) `Dict` and `TS03`. Returns `None` if `hint` cannot be
/// satisfied within the cap or has an empty `toc_stored_len`.
pub(crate) fn hinted_pack_tail_start(hint: &crate::format::ExternalPackHint) -> Option<u64> {
    if hint.toc_stored_len == 0 || u64::from(hint.toc_stored_len) > MAX_HINTED_PACK_TAIL_BYTES {
        return None;
    }
    let data_end = hint.file_len.checked_sub(u64::from(hint.toc_stored_len))?;
    let mut start = data_end;
    if hint.dict_len > 0 && hint.dict_off < start {
        let cand = hint.dict_off;
        if hint.file_len.saturating_sub(cand) <= MAX_HINTED_PACK_TAIL_BYTES {
            start = cand;
        }
    }
    if hint.ts03_len > 0 && hint.ts03_off < start {
        let cand = hint.ts03_off;
        if hint.file_len.saturating_sub(cand) <= MAX_HINTED_PACK_TAIL_BYTES {
            start = cand;
        }
    }
    (start < hint.file_len).then_some(start)
}

/// Asynchronous resolver for external `.ctpk` chunk packs (`Send + Sync` on native).
#[cfg(not(target_arch = "wasm32"))]
pub trait AsyncPackResolver: Send + Sync {
    /// Opens the pack for `pack_id` at `relative_path`, or returns `FormatError::MissingPack { pack_id }`.
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>>;

    /// Opens `pack_id` at `relative_path`, optionally using a 1:1 [`ExternalPackHint`] from the
    /// `.cetra` file to issue one exact bounded tail GET covering `TOC + Dict + TS03` with zero
    /// `HEAD` requests. Falls back to [`Self::open_pack`] by default.
    fn open_pack_with_hint<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
        _hint: Option<&'a crate::format::ExternalPackHint>,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        self.open_pack(pack_id, relative_path)
    }
}

/// Asynchronous resolver for external `.ctpk` chunk packs (`!Send` on `wasm32`).
#[cfg(target_arch = "wasm32")]
pub trait AsyncPackResolver {
    /// Opens the pack for `pack_id` at `relative_path`, or returns `FormatError::MissingPack { pack_id }`.
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>>;

    /// Opens `pack_id` at `relative_path`, optionally using a 1:1 [`ExternalPackHint`] from the
    /// `.cetra` file to issue one exact bounded tail GET covering `TOC + Dict + TS03` with zero
    /// `HEAD` requests. Falls back to [`Self::open_pack`] by default.
    fn open_pack_with_hint<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
        _hint: Option<&'a crate::format::ExternalPackHint>,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        self.open_pack(pack_id, relative_path)
    }
}

/// Zero-copy in-memory [`AsyncRangeReader`] backed by [`Bytes`].
/// Manual privacy-safe `fmt::Debug` (logs `len` and `remote` only, never bytes).
#[derive(Clone)]
pub struct AsyncSliceReader {
    data: Bytes,
    remote: bool,
}

impl AsyncSliceReader {
    /// Creates a new [`AsyncSliceReader`] with `is_remote() == false`.
    pub fn new(data: impl Into<Bytes>) -> Self {
        Self {
            data: data.into(),
            remote: false,
        }
    }

    /// Sets the `is_remote()` hint (builder pattern).
    #[must_use]
    pub fn with_remote_hint(mut self, is_remote: bool) -> Self {
        self.remote = is_remote;
        self
    }

    /// Returns the underlying byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    fn slice(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.data.len() as u64)?;
        let start = usize::try_from(range.start).map_err(|_| FormatError::BoundsExceeded {
            reason: "slice range overflows usize",
        })?;
        let end = usize::try_from(range.end).map_err(|_| FormatError::BoundsExceeded {
            reason: "slice range overflows usize",
        })?;
        Ok(self.data.slice(start..end))
    }
}

impl fmt::Debug for AsyncSliceReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncSliceReader")
            .field("len", &self.data.len())
            .field("remote", &self.remote)
            .finish()
    }
}

impl AsyncRangeReader for AsyncSliceReader {
    fn file_len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
        Box::pin(std::future::ready(self.slice(range)))
    }

    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
    ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
        Box::pin(std::future::ready(
            ranges
                .iter()
                .map(|range| self.slice(range.clone()))
                .collect::<Result<Vec<Bytes>, FormatError>>(),
        ))
    }

    fn is_remote(&self) -> bool {
        self.remote
    }
}

/// Simple in-memory [`AsyncPackResolver`] backed by `HashMap<[u8; 16], Arc<dyn AsyncRangeReader>>`.
/// Manual privacy-safe `fmt::Debug` (logs `packs_len` only).
#[derive(Default, Clone)]
pub struct AsyncInMemoryPackResolver {
    packs: HashMap<[u8; 16], Arc<dyn AsyncRangeReader>>,
}

impl AsyncInMemoryPackResolver {
    /// Creates an empty resolver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `reader` as the pack for `pack_id`, replacing any previous entry.
    pub fn insert(&mut self, pack_id: [u8; 16], reader: Arc<dyn AsyncRangeReader>) {
        self.packs.insert(pack_id, reader);
    }

    /// Registers the `.ctpk` bytes for `pack_id` as an in-memory reader.
    pub fn insert_bytes(&mut self, pack_id: [u8; 16], bytes: impl Into<Bytes>) {
        self.packs
            .insert(pack_id, Arc::new(AsyncSliceReader::new(bytes)));
    }
}

impl fmt::Debug for AsyncInMemoryPackResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncInMemoryPackResolver")
            .field("packs_len", &self.packs.len())
            .finish()
    }
}

impl AsyncPackResolver for AsyncInMemoryPackResolver {
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        _relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        Box::pin(std::future::ready(match self.packs.get(&pack_id) {
            Some(reader) => Ok(Arc::clone(reader)),
            None => Err(FormatError::MissingPack { pack_id }),
        }))
    }
}

/// An opened external pack, shared by every reader and scan stream using the same [`AsyncPackCache`].
struct CachedAsyncPack {
    reader: Arc<dyn AsyncRangeReader>,
    opened: OpenedPackToc,
}

type OwnedPackOpenRawFuture = BoxFuture<'static, Result<Option<CachedAsyncPack>, FormatError>>;

struct WakerState {
    waiters: Vec<Waker>,
    woken: bool,
}

/// Pure-`std` fan-out waker for single-flight pack opens. Holds only `Waker`s (never `fut`),
/// so it is `Send + Sync + 'static` on both native and `wasm32`.
/// Lock ordering: ALWAYS Lock A (`AsyncPackCache`) -> Lock B (`InflightWaker`).
/// `Wake::wake` / `wake_by_ref` acquires ONLY Lock B and drops it BEFORE waking.
struct InflightWaker {
    state: Mutex<WakerState>,
}

impl InflightWaker {
    fn new() -> Self {
        Self {
            state: Mutex::new(WakerState {
                waiters: Vec::new(),
                woken: false,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WakerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn clear_woken(&self) {
        self.lock().woken = false;
    }

    fn register_waker(&self, waker: &Waker) {
        let mut state = self.lock();
        if !state.waiters.iter().any(|w| w.will_wake(waker)) {
            state.waiters.push(waker.clone());
        }
    }

    /// Drains all waiters under Lock B (caller MUST drop Lock A and Lock B before waking).
    fn take_waiters(&self) -> Vec<Waker> {
        std::mem::take(&mut self.lock().waiters)
    }

    /// Checks `woken` under Lock B: if `true`, clears `woken` and returns `Some(drained_waiters)`
    /// (caller MUST drop Lock A before waking them); if `false`, registers `waker` (when
    /// `register` is `true`) and returns `None`.
    fn on_pending(&self, waker: &Waker, register: bool) -> Option<Vec<Waker>> {
        let mut state = self.lock();
        if state.woken {
            state.woken = false;
            return Some(std::mem::take(&mut state.waiters));
        }
        if register && !state.waiters.iter().any(|w| w.will_wake(waker)) {
            state.waiters.push(waker.clone());
        }
        None
    }
}

impl Wake for InflightWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let waiters = {
            let mut state = self.lock();
            state.woken = true;
            std::mem::take(&mut state.waiters)
        };
        for w in waiters {
            w.wake();
        }
    }
}

struct InflightPackEntry {
    fut: Option<OwnedPackOpenRawFuture>,
    waker: Arc<InflightWaker>,
    active_callers: usize,
}

#[derive(Default)]
struct AsyncPackCacheInner {
    packs: HashMap<[u8; 16], CachedAsyncPack>,
    inflight: HashMap<[u8; 16], InflightPackEntry>,
}

/// Thread-safe cache of opened external `.ctpk` packs shared across [`AsyncCetraReader`]
/// and [`crate::AsyncArrowCetraReader`] instances.
///
/// Manual privacy-safe `fmt::Debug` (logs `cached_packs_len` only, never paths or bytes).
#[derive(Default)]
pub struct AsyncPackCache {
    inner: Mutex<AsyncPackCacheInner>,
}

impl fmt::Debug for AsyncPackCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncPackCache")
            .field("cached_packs_len", &self.len())
            .finish()
    }
}

impl AsyncPackCache {
    /// Creates an empty pack cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of opened packs currently cached.
    pub fn len(&self) -> usize {
        self.lock().packs.len()
    }

    /// Returns `true` when no packs are cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops all cached pack entries (leaving any in-flight single-flight opens intact).
    pub fn clear(&self) {
        self.lock().packs.clear();
    }

    /// Locks the pack cache. A poisoned lock still holds consistent entries (inserts are atomic), so
    /// the guard is recovered instead of panicking. Never hold the guard across an `.await`.
    fn lock(&self) -> MutexGuard<'_, AsyncPackCacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Tracks one live `open_pack_async` caller attached to an `InflightPackEntry`.
/// On `Drop` (return, cancel, or dropped prefetch future), decrements `active_callers` under
/// Lock A; if zero callers remain and `entry.fut` is parked in the map, removes `inflight[pack_id]`
/// and drops the abandoned future AFTER releasing Lock A and Lock B.
struct InflightCallerGuard<'a> {
    cache: &'a AsyncPackCache,
    pack_id: [u8; 16],
    waker: Option<Arc<InflightWaker>>,
}

impl Drop for InflightCallerGuard<'_> {
    fn drop(&mut self) {
        let Some(waker) = self.waker.take() else {
            return;
        };
        let (dropped_fut, waiters) = {
            let mut guard = self.cache.lock();
            let Some(entry) = guard.inflight.get_mut(&self.pack_id) else {
                return;
            };
            if !Arc::ptr_eq(&entry.waker, &waker) {
                return;
            }
            entry.active_callers = entry.active_callers.saturating_sub(1);
            if entry.active_callers == 0 && entry.fut.is_some() {
                let removed = guard.inflight.remove(&self.pack_id);
                let fut = removed.and_then(|mut e| e.fut.take());
                (fut, waker.take_waiters())
            } else {
                (None, Vec::new())
            }
        };
        drop(dropped_fut);
        for w in waiters {
            w.wake();
        }
    }
}

/// Owns the stolen future while `fut.as_mut().poll(&mut waker_cx)` runs on the stack.
/// Normal `Ready`/`Pending` paths take `fut` back and disarm it. If `fut.poll()` panics and
/// unwinds, `Drop` drops the panicked `fut` FIRST, then removes `inflight[pack_id]` (if
/// matching `waker`), drops Lock A and Lock B, and wakes all drained waiters cleanly.
struct PollStealGuard<'a> {
    cache: &'a AsyncPackCache,
    pack_id: [u8; 16],
    waker: Arc<InflightWaker>,
    fut: Option<OwnedPackOpenRawFuture>,
    armed: bool,
}

impl Drop for PollStealGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Drop the panicked future BEFORE acquiring Lock A or waking any waiter.
        drop(self.fut.take());
        let waiters = {
            let mut guard = self.cache.lock();
            if guard
                .inflight
                .get(&self.pack_id)
                .is_some_and(|e| Arc::ptr_eq(&e.waker, &self.waker))
            {
                guard.inflight.remove(&self.pack_id);
            }
            self.waker.take_waiters()
        };
        for w in waiters {
            w.wake();
        }
    }
}

fn is_cached(cache: &AsyncPackCache, pack_id: [u8; 16]) -> bool {
    cache.lock().packs.contains_key(&pack_id)
}

fn cached_opened(cache: &AsyncPackCache, pack_id: [u8; 16]) -> Option<OpenedPackToc> {
    cache
        .lock()
        .packs
        .get(&pack_id)
        .map(|entry| entry.opened.clone())
}

fn cached_reader(cache: &AsyncPackCache, pack_id: [u8; 16]) -> Option<Arc<dyn AsyncRangeReader>> {
    cache
        .lock()
        .packs
        .get(&pack_id)
        .map(|entry| Arc::clone(&entry.reader))
}

fn check_cancel(cancel: Option<&Arc<dyn CancelFlag>>) -> Result<(), FormatError> {
    if cancel.is_some_and(|flag| flag.is_cancelled()) {
        Err(FormatError::Cancelled)
    } else {
        Ok(())
    }
}

#[inline]
fn as_sync_budget<'a, 'b>(b: &'a mut AsyncMemoryBudget<'b>) -> &'a mut (dyn MemoryBudget + 'b) {
    b
}

/// Shrinks `budget` back to `before` after a failed drive, so a failed call leaves no reservation.
fn shrink_to(budget: Option<&mut AsyncMemoryBudget<'_>>, before: Option<usize>) {
    if let (Some(b), Some(before)) = (budget, before)
        && b.size() > before
    {
        b.shrink(b.size() - before);
    }
}

/// Rolls a budget back to its size at construction when a call returns an error or its future is
/// dropped while still armed, so an abandoned call leaves no reservation. Declare it before the
/// values it protects so they drop first, and call [`Self::disarm`] right before an `Ok` return.
/// Its `Drop` never panics and holds no `Send`-breaking state, so the futures stay `Send`.
pub(crate) struct BudgetRollbackGuard<'a, 'b> {
    budget: Option<&'a mut AsyncMemoryBudget<'b>>,
    before: Option<usize>,
    armed: bool,
}

impl<'a, 'b> BudgetRollbackGuard<'a, 'b> {
    /// Records the budget's current size as the size to roll back to.
    pub(crate) fn new(budget: Option<&'a mut AsyncMemoryBudget<'b>>) -> Self {
        let before = budget.as_ref().map(|b| b.size());
        Self {
            budget,
            before,
            armed: true,
        }
    }

    /// Reborrows the budget for one driver call.
    pub(crate) fn budget(&mut self) -> Option<&mut AsyncMemoryBudget<'b>> {
        self.budget.as_deref_mut()
    }

    /// Keeps the reservation: the call succeeded, so its batches own it now.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BudgetRollbackGuard<'_, '_> {
    fn drop(&mut self) {
        if self.armed {
            shrink_to(self.budget.as_deref_mut(), self.before);
        }
    }
}

/// Guards one streaming step (`next_batch_with_row_ids`). The machine keeps its reservations
/// between steps, so a step that fails, or is dropped after the budget grew, marks the stream
/// `failed` and shrinks the budget back to `before`. A step dropped before it reserved anything
/// leaves `failed` unchanged, so ordinary `select!`-style cancellation keeps the stream usable.
/// Declare it before the values it protects so they drop first.
pub(crate) struct StreamStepGuard<'a, 'b, 'c> {
    failed: &'a mut bool,
    budget: Option<&'b mut AsyncMemoryBudget<'c>>,
    before: Option<usize>,
    armed: bool,
}

impl<'a, 'b, 'c> StreamStepGuard<'a, 'b, 'c> {
    /// Records the budget's current size and borrows the stream's `failed` flag.
    pub(crate) fn new(failed: &'a mut bool, budget: Option<&'b mut AsyncMemoryBudget<'c>>) -> Self {
        let before = budget.as_ref().map(|b| b.size());
        Self {
            failed,
            budget,
            before,
            armed: true,
        }
    }

    /// Reborrows the budget for the step's driver call.
    pub(crate) fn budget(&mut self) -> Option<&mut AsyncMemoryBudget<'c>> {
        self.budget.as_deref_mut()
    }

    /// Ends the step successfully: the stream and its reservation stay as they are.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Marks the stream failed and rolls the budget back to `before`.
    pub(crate) fn poison(&mut self) {
        *self.failed = true;
        shrink_to(self.budget.as_deref_mut(), self.before);
        self.armed = false;
    }
}

impl Drop for StreamStepGuard<'_, '_, '_> {
    fn drop(&mut self) {
        let grew = match (self.budget.as_ref(), self.before) {
            (Some(b), Some(before)) => b.size() > before,
            _ => false,
        };
        if self.armed && grew {
            self.poison();
        }
    }
}

/// Default upper bound on concurrent in-flight async I/O operations per multi-target step.
pub(crate) const DEFAULT_ASYNC_IO_CONCURRENCY: usize = 64;

/// Drives `tasks` with at most `max_concurrency` in-flight futures at once using pure `std`
/// polling (zero runtime or `futures` dependency, `Send` on native and `!Send` on `wasm32`).
/// Preserves exact input order in the returned `Vec<T>`. Checks `cancel` on every poll and
/// fail-fast drops all remaining active futures on the first error.
pub(crate) async fn run_bounded_concurrent<'a, T, F>(
    tasks: Vec<F>,
    max_concurrency: usize,
    cancel: Option<&'a Arc<dyn CancelFlag>>,
) -> Result<Vec<T>, FormatError>
where
    F: FnOnce() -> BoxFuture<'a, Result<T, FormatError>>,
{
    let total = tasks.len();
    if total == 0 {
        check_cancel(cancel)?;
        return Ok(Vec::new());
    }
    let limit = max_concurrency.max(1).min(total);
    let mut pending = tasks.into_iter().enumerate();
    let mut active: Vec<(usize, BoxFuture<'a, Result<T, FormatError>>)> = Vec::with_capacity(limit);
    let mut results: Vec<Option<T>> = (0..total).map(|_| None).collect();

    std::future::poll_fn(move |cx| {
        loop {
            if cancel.is_some_and(|flag| flag.is_cancelled()) {
                active.clear();
                return Poll::Ready(Err(FormatError::Cancelled));
            }
            while active.len() < limit {
                let Some((idx, make_fut)) = pending.next() else {
                    break;
                };
                active.push((idx, make_fut()));
            }
            let mut made_progress = false;
            let mut i = 0;
            while i < active.len() {
                match active[i].1.as_mut().poll(cx) {
                    Poll::Ready(Ok(val)) => {
                        let (idx, _) = active.swap_remove(i);
                        results[idx] = Some(val);
                        made_progress = true;
                    }
                    Poll::Ready(Err(err)) => {
                        active.clear();
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending => {
                        i += 1;
                    }
                }
            }
            if active.is_empty() && pending.len() == 0 {
                let mut out = Vec::with_capacity(total);
                for slot in &mut results {
                    let Some(val) = slot.take() else {
                        return Poll::Ready(Err(FormatError::Corrupt {
                            reason: "missing concurrent async I/O result",
                        }));
                    };
                    out.push(val);
                }
                return Poll::Ready(Ok(out));
            }
            if !made_progress {
                return Poll::Pending;
            }
        }
    })
    .await
}

fn open_pack_raw_uncancellable(
    pack_id: [u8; 16],
    relative_path: String,
    packs: Arc<dyn AsyncPackResolver>,
    meta: Option<Arc<CetraFileMeta>>,
) -> OwnedPackOpenRawFuture {
    Box::pin(async move {
        let hint = meta.as_deref().and_then(|m| m.pack_hint(pack_id));
        let pack_reader = match packs
            .open_pack_with_hint(pack_id, &relative_path, hint)
            .await
        {
            Ok(reader) => reader,
            Err(FormatError::MissingPack { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
        let opened = if let Some(h) = hint
            && pack_reader.file_len() == h.file_len
            && let Some(opened) = opened_pack_toc_from_external_hint(pack_id, h)?
        {
            opened
        } else {
            let tail_hint = pack_reader.cached_tail_len().or_else(|| {
                hint.filter(|h| h.file_len == pack_reader.file_len())
                    .and_then(|h| {
                        hinted_pack_tail_start(h)
                            .and_then(|start| u32::try_from(h.file_len - start).ok())
                    })
            });
            let mut machine = Box::new(PackOpenMachine::new(
                pack_reader.file_len(),
                pack_reader.is_remote(),
                tail_hint,
            )?);
            let opened = loop {
                match machine.poll()? {
                    PackOpenStep::NeedRange(range) => {
                        let bytes = pack_reader.read_range(range).await?;
                        machine.feed(bytes)?;
                    }
                    PackOpenStep::Done(opened) => break opened,
                }
            };
            if opened.toc.postscript.pack_id != pack_id {
                return Err(FormatError::Corrupt {
                    reason: "pack_id header mismatch",
                });
            }
            opened
        };
        Ok(Some(CachedAsyncPack {
            reader: pack_reader,
            opened,
        }))
    })
}

/// Opens an external pack through `packs` and caches it via cooperative poll-stealing single-flight
/// deduplication. Returns `Ok(None)` when no resolver is configured or the pack is missing. Opens
/// are only cached after their `pack_id` is verified, so a bad pack never poisons the cache.
async fn open_pack_async(
    pack_id: [u8; 16],
    relative_path: &str,
    packs: Option<&Arc<dyn AsyncPackResolver>>,
    pack_cache: &AsyncPackCache,
    meta: Option<&Arc<CetraFileMeta>>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Option<OpenedPackToc>, FormatError> {
    let mut caller_guard = InflightCallerGuard {
        cache: pack_cache,
        pack_id,
        waker: None,
    };
    std::future::poll_fn(move |cx| {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Poll::Ready(Err(FormatError::Cancelled));
        }
        let mut guard = pack_cache.lock();
        if let Some(entry) = guard.packs.get(&pack_id) {
            caller_guard.waker = None;
            return Poll::Ready(Ok(Some(entry.opened.clone())));
        }
        let entry = match guard.inflight.entry(pack_id) {
            Entry::Occupied(e) => {
                let entry = e.into_mut();
                if !caller_guard
                    .waker
                    .as_ref()
                    .is_some_and(|w| Arc::ptr_eq(w, &entry.waker))
                {
                    entry.active_callers += 1;
                    caller_guard.waker = Some(Arc::clone(&entry.waker));
                }
                entry
            }
            Entry::Vacant(e) => {
                let Some(packs) = packs else {
                    return Poll::Ready(Ok(None));
                };
                let waker = Arc::new(InflightWaker::new());
                caller_guard.waker = Some(Arc::clone(&waker));
                e.insert(InflightPackEntry {
                    fut: Some(open_pack_raw_uncancellable(
                        pack_id,
                        relative_path.to_owned(),
                        Arc::clone(packs),
                        meta.cloned(),
                    )),
                    waker,
                    active_callers: 1,
                })
            }
        };
        if let Some(fut) = entry.fut.take() {
            let waker = Arc::clone(&entry.waker);
            waker.clear_woken();
            drop(guard);
            let shared_waker = Waker::from(Arc::clone(&waker));
            let mut waker_cx = Context::from_waker(&shared_waker);
            let mut steal_guard = PollStealGuard {
                cache: pack_cache,
                pack_id,
                waker: Arc::clone(&waker),
                fut: Some(fut),
                armed: true,
            };
            let Some(fut_ref) = steal_guard.fut.as_mut() else {
                steal_guard.armed = false;
                return Poll::Ready(Err(FormatError::Corrupt {
                    reason: "missing stolen pack open future",
                }));
            };
            let poll_res = fut_ref.as_mut().poll(&mut waker_cx);
            match poll_res {
                Poll::Ready(res) => {
                    drop(steal_guard.fut.take());
                    let (waiters, out) = {
                        let mut guard = pack_cache.lock();
                        let out = match res {
                            Ok(Some(cached)) => {
                                let entry = guard.packs.entry(pack_id).or_insert(cached);
                                Ok(Some(entry.opened.clone()))
                            }
                            Ok(None) => Ok(None),
                            Err(err) => Err(err),
                        };
                        if guard
                            .inflight
                            .get(&pack_id)
                            .is_some_and(|e| Arc::ptr_eq(&e.waker, &waker))
                        {
                            guard.inflight.remove(&pack_id);
                        }
                        steal_guard.armed = false;
                        caller_guard.waker = None;
                        (waker.take_waiters(), out)
                    };
                    for w in waiters {
                        w.wake();
                    }
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        Poll::Ready(Err(FormatError::Cancelled))
                    } else {
                        Poll::Ready(out)
                    }
                }
                Poll::Pending => {
                    let cancelled_mid_poll = cancel.is_some_and(|c| c.is_cancelled());
                    let woken_waiters = {
                        let mut guard = pack_cache.lock();
                        if let Some(entry) = guard.inflight.get_mut(&pack_id)
                            && Arc::ptr_eq(&entry.waker, &waker)
                        {
                            entry.fut = steal_guard.fut.take();
                        }
                        steal_guard.armed = false;
                        waker.on_pending(cx.waker(), !cancelled_mid_poll)
                    };
                    drop(steal_guard.fut.take());
                    if let Some(waiters) = woken_waiters {
                        for w in waiters {
                            w.wake();
                        }
                        if cancelled_mid_poll {
                            Poll::Ready(Err(FormatError::Cancelled))
                        } else {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    } else if cancelled_mid_poll {
                        Poll::Ready(Err(FormatError::Cancelled))
                    } else {
                        Poll::Pending
                    }
                }
            }
        } else {
            entry.waker.register_waker(cx.waker());
            drop(guard);
            Poll::Pending
        }
    })
    .await
}

/// Fetches `ranges` from `target`. An external pack is read through its cached reader, which
/// must have been opened by this machine's earlier `NeedPackOpen` step.
async fn fetch_ranges_for_target(
    reader: &dyn AsyncRangeReader,
    pack_cache: &AsyncPackCache,
    target: IoTarget,
    ranges: &[Range<u64>],
) -> Result<Vec<Bytes>, FormatError> {
    match target {
        IoTarget::Cetra => reader.read_ranges(ranges).await,
        IoTarget::Pack(pack_id) => {
            // The machines only request pack ranges after a `NeedPackOpen` answered with `Some`,
            // so this is unreachable from them.
            let Some(pack_reader) = cached_reader(pack_cache, pack_id) else {
                return Err(FormatError::Corrupt {
                    reason: "ranges requested for unopened pack",
                });
            };
            pack_reader.read_ranges(ranges).await
        }
    }
}

type PackOpenResult = ([u8; 16], Option<OpenedPackToc>);
type OwnedPackOpenFuture = BoxFuture<'static, Result<Option<OpenedPackToc>, FormatError>>;

/// In-flight speculative external pack opens owned by an async scan or take driver.
/// Manual privacy-safe `fmt::Debug` (logs only `in_flight_len`).
#[derive(Default)]
struct PendingPrefetches {
    in_flight: Vec<([u8; 16], OwnedPackOpenFuture)>,
}

impl fmt::Debug for PendingPrefetches {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingPrefetches")
            .field("in_flight_len", &self.in_flight.len())
            .finish()
    }
}

impl PendingPrefetches {
    fn contains(&self, pack_id: [u8; 16]) -> bool {
        self.in_flight.iter().any(|(id, _)| *id == pack_id)
    }

    fn take(&mut self, pack_id: [u8; 16]) -> Option<OwnedPackOpenFuture> {
        let pos = self.in_flight.iter().position(|(id, _)| *id == pack_id)?;
        Some(self.in_flight.swap_remove(pos).1)
    }

    /// Polls every in-flight speculative open once without blocking. Completed (or failed)
    /// futures are dropped; successful opens have already inserted into `AsyncPackCache`.
    fn poll_nonblocking(&mut self, cx: &mut Context<'_>) {
        self.in_flight
            .retain_mut(|(_, fut)| fut.as_mut().poll(cx).is_pending());
    }

    fn clear(&mut self) {
        self.in_flight.clear();
    }
}

/// One-wave speculative `.cetra` lookahead fetch owned by [`AsyncCetraScanStream`].
/// Manual privacy-safe `fmt::Debug` (logs only `ranges_len` and `is_ready`).
struct LookaheadCetraFetch {
    ranges: Vec<Range<u64>>,
    fut: Option<BoxFuture<'static, Result<Vec<Bytes>, FormatError>>>,
    ready: Option<Result<Vec<Bytes>, FormatError>>,
}

impl fmt::Debug for LookaheadCetraFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LookaheadCetraFetch")
            .field("ranges_len", &self.ranges.len())
            .field("is_ready", &self.ready.is_some())
            .finish()
    }
}

impl LookaheadCetraFetch {
    fn spawn(reader: Arc<dyn AsyncRangeReader>, ranges: Vec<Range<u64>>) -> Self {
        let ranges_for_fut = ranges.clone();
        let fut = Box::pin(async move { reader.read_ranges(&ranges_for_fut).await });
        Self {
            ranges,
            fut: Some(fut),
            ready: None,
        }
    }

    fn poll_nonblocking(&mut self, cx: &mut Context<'_>) {
        if self.ready.is_some() {
            return;
        }
        if let Some(fut) = self.fut.as_mut()
            && let Poll::Ready(res) = fut.as_mut().poll(cx)
        {
            self.fut = None;
            self.ready = Some(res);
        }
    }
}

async fn poll_background_once(
    pending_prefetches: &mut PendingPrefetches,
    lookahead: &mut Option<LookaheadCetraFetch>,
) {
    std::future::poll_fn(|cx| {
        pending_prefetches.poll_nonblocking(cx);
        if let Some(la) = lookahead.as_mut() {
            la.poll_nonblocking(cx);
        }
        Poll::Ready(())
    })
    .await;
}

fn enqueue_prefetch_packs(
    packs: Option<&Arc<dyn AsyncPackResolver>>,
    pack_cache: &Arc<AsyncPackCache>,
    meta: Option<&Arc<CetraFileMeta>>,
    prefetch_packs: Vec<PackOpenRequest>,
    pending_prefetches: &mut PendingPrefetches,
) {
    if let Some(packs) = packs {
        for req in prefetch_packs {
            if !is_cached(pack_cache, req.pack_id) && !pending_prefetches.contains(req.pack_id) {
                pending_prefetches.in_flight.push((
                    req.pack_id,
                    spawn_open_pack_owned(
                        req.pack_id,
                        req.relative_path,
                        Arc::clone(packs),
                        Arc::clone(pack_cache),
                        meta.map(Arc::clone),
                    ),
                ));
            }
        }
    }
}

fn maybe_start_lookahead(
    machine: &ScanMachine,
    reader: &Arc<dyn AsyncRangeReader>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    lookahead: &mut Option<LookaheadCetraFetch>,
) {
    if reader.is_remote()
        && lookahead.is_none()
        && cancel.is_none_or(|c| !c.is_cancelled())
        && let Some(ranges) = machine.peek_next_wave_ranges()
    {
        *lookahead = Some(LookaheadCetraFetch::spawn(Arc::clone(reader), ranges));
    }
}

fn spawn_open_pack_owned(
    pack_id: [u8; 16],
    relative_path: String,
    packs: Arc<dyn AsyncPackResolver>,
    pack_cache: Arc<AsyncPackCache>,
    meta: Option<Arc<CetraFileMeta>>,
) -> OwnedPackOpenFuture {
    Box::pin(async move {
        open_pack_async(
            pack_id,
            &relative_path,
            Some(&packs),
            pack_cache.as_ref(),
            meta.as_ref(),
            None,
        )
        .await
    })
}

/// Awaits an adopted speculative pack-open future while checking `cancel` on every poll.
/// Returns `Err(FormatError::Cancelled)` if cancelled (never retried), `Ok(Ok(opened))` on
/// success, or `Ok(Err(speculative_err))` so the caller can fall back to a fresh open.
async fn await_cancellable_pack_open(
    mut fut: OwnedPackOpenFuture,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Result<Option<OpenedPackToc>, FormatError>, FormatError> {
    std::future::poll_fn(move |cx| {
        if cancel.is_some_and(|flag| flag.is_cancelled()) {
            return Poll::Ready(Err(FormatError::Cancelled));
        }
        match fut.as_mut().poll(cx) {
            Poll::Ready(res) => {
                if cancel.is_some_and(|flag| flag.is_cancelled()) {
                    return Poll::Ready(Err(FormatError::Cancelled));
                }
                Poll::Ready(Ok(res))
            }
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// Returns a cached pack TOC if available, adopts any matching in-flight speculative open (falling
/// back to a fresh open on speculative non-cancellation errors), or opens the pack directly.
async fn open_or_adopt_pack_async(
    req: &PackOpenRequest,
    adopted: Option<OwnedPackOpenFuture>,
    packs: Option<&Arc<dyn AsyncPackResolver>>,
    pack_cache: &AsyncPackCache,
    meta: Option<&Arc<CetraFileMeta>>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Option<OpenedPackToc>, FormatError> {
    if let Some(opened) = cached_opened(pack_cache, req.pack_id) {
        return Ok(Some(opened));
    }
    if let Some(fut) = adopted {
        match await_cancellable_pack_open(fut, cancel).await? {
            Ok(opened) => return Ok(opened),
            Err(_speculative_err) => {}
        }
    }
    open_pack_async(
        req.pack_id,
        &req.relative_path,
        packs,
        pack_cache,
        meta,
        cancel,
    )
    .await
}

/// Opens every pack in `packs_to_open` (concurrently up to [`DEFAULT_ASYNC_IO_CONCURRENCY`] when
/// `packs_to_open.len() > 1`), adopting matching in-flight prefetches and preserving exact input
/// order. Missing packs map to `Ok(None)` and do not abort sibling opens; other errors fail fast.
async fn open_packs_async<'a>(
    packs_to_open: &'a [PackOpenRequest],
    packs: Option<&'a Arc<dyn AsyncPackResolver>>,
    pack_cache: &'a AsyncPackCache,
    meta: Option<&'a Arc<CetraFileMeta>>,
    pending_prefetches: &mut PendingPrefetches,
    cancel: Option<&'a Arc<dyn CancelFlag>>,
) -> Result<Vec<PackOpenResult>, FormatError> {
    check_cancel(cancel)?;
    if packs_to_open.is_empty() {
        return Ok(Vec::new());
    }
    if packs_to_open.len() == 1 {
        let req = &packs_to_open[0];
        let adopted = pending_prefetches.take(req.pack_id);
        let opened =
            open_or_adopt_pack_async(req, adopted, packs, pack_cache, meta, cancel).await?;
        return Ok(vec![(req.pack_id, opened)]);
    }
    let items: Vec<(&'a PackOpenRequest, Option<OwnedPackOpenFuture>)> = packs_to_open
        .iter()
        .map(|req| (req, pending_prefetches.take(req.pack_id)))
        .collect();
    let tasks: Vec<_> = items
        .into_iter()
        .map(|(req, adopted)| {
            move || -> BoxFuture<'a, Result<PackOpenResult, FormatError>> {
                Box::pin(async move {
                    let opened =
                        open_or_adopt_pack_async(req, adopted, packs, pack_cache, meta, cancel)
                            .await?;
                    Ok((req.pack_id, opened))
                })
            }
        })
        .collect();
    run_bounded_concurrent(tasks, DEFAULT_ASYNC_IO_CONCURRENCY, cancel).await
}

type TargetRangeResponses = Vec<(IoTarget, Vec<Bytes>)>;

/// Fetches `requests` concurrently across targets up to [`DEFAULT_ASYNC_IO_CONCURRENCY`],
/// preserving exact input order. Single-target requests bypass `run_bounded_concurrent`.
async fn fetch_all_targets<'a>(
    reader: &'a dyn AsyncRangeReader,
    pack_cache: &'a AsyncPackCache,
    requests: &'a [TargetRangeRequest],
    cancel: Option<&'a Arc<dyn CancelFlag>>,
) -> Result<TargetRangeResponses, FormatError> {
    if requests.len() == 1 {
        let req = &requests[0];
        let bufs = fetch_ranges_for_target(reader, pack_cache, req.target, &req.ranges).await?;
        return Ok(vec![(req.target, bufs)]);
    }
    let tasks: Vec<_> = requests
        .iter()
        .map(|req| {
            move || -> BoxFuture<'a, Result<(IoTarget, Vec<Bytes>), FormatError>> {
                Box::pin(async move {
                    let bufs = fetch_ranges_for_target(reader, pack_cache, req.target, &req.ranges)
                        .await?;
                    Ok((req.target, bufs))
                })
            }
        })
        .collect();
    run_bounded_concurrent(tasks, DEFAULT_ASYNC_IO_CONCURRENCY, cancel).await
}

/// Runs the requested ranges while driving speculative opens of `prefetch_packs` and any active
/// next-wave `.cetra` `lookahead` non-blockingly. When the range request completes, still-pending
/// prefetches remain in `pending_prefetches` and lookahead stays in `lookahead` so neither stalls
/// the active wave. Cancellation or range failure clears both.
#[allow(clippy::too_many_arguments)]
async fn fetch_ranges_and_prefetch<'a>(
    reader: &'a dyn AsyncRangeReader,
    packs: Option<&'a Arc<dyn AsyncPackResolver>>,
    pack_cache: &'a Arc<AsyncPackCache>,
    meta: Option<&'a Arc<CetraFileMeta>>,
    requests: &'a [TargetRangeRequest],
    prefetch_packs: Vec<PackOpenRequest>,
    pending_prefetches: &mut PendingPrefetches,
    lookahead: &mut Option<LookaheadCetraFetch>,
    cancel: Option<&'a Arc<dyn CancelFlag>>,
) -> Result<TargetRangeResponses, FormatError> {
    if check_cancel(cancel).is_err() {
        pending_prefetches.clear();
        *lookahead = None;
        return Err(FormatError::Cancelled);
    }
    enqueue_prefetch_packs(packs, pack_cache, meta, prefetch_packs, pending_prefetches);
    if pending_prefetches.in_flight.is_empty() && lookahead.is_none() {
        return fetch_all_targets(reader, pack_cache, requests, cancel).await;
    }

    let mut range_fut: BoxFuture<'a, Result<TargetRangeResponses, FormatError>> =
        Box::pin(fetch_all_targets(reader, pack_cache, requests, cancel));

    std::future::poll_fn(move |cx| {
        if cancel.is_some_and(|flag| flag.is_cancelled()) {
            pending_prefetches.clear();
            *lookahead = None;
            return Poll::Ready(Err(FormatError::Cancelled));
        }
        match range_fut.as_mut().poll(cx) {
            Poll::Ready(Ok(responses)) => {
                pending_prefetches.poll_nonblocking(cx);
                if let Some(la) = lookahead.as_mut() {
                    la.poll_nonblocking(cx);
                }
                Poll::Ready(Ok(responses))
            }
            Poll::Ready(Err(err)) => {
                pending_prefetches.clear();
                *lookahead = None;
                Poll::Ready(Err(err))
            }
            Poll::Pending => {
                pending_prefetches.poll_nonblocking(cx);
                if let Some(la) = lookahead.as_mut() {
                    la.poll_nonblocking(cx);
                }
                Poll::Pending
            }
        }
    })
    .await
}

/// The I/O a driver performed for one machine step, ready to feed back to that machine.
enum Fulfilled {
    PackOpens(Vec<([u8; 16], Option<OpenedPackToc>)>),
    Ranges(Vec<(IoTarget, Vec<Bytes>)>),
}

/// Performs the I/O requested by a [`ScanStep::NeedPackOpen`] or [`ScanStep::NeedRanges`] step.
/// Cancellation is checked before and after every await, so a cancelled call never feeds the
/// machine.
#[allow(clippy::too_many_arguments)]
async fn fulfill(
    reader: &dyn AsyncRangeReader,
    packs: Option<&Arc<dyn AsyncPackResolver>>,
    pack_cache: &Arc<AsyncPackCache>,
    meta: Option<&Arc<CetraFileMeta>>,
    pending_prefetches: &mut PendingPrefetches,
    in_active_wave: bool,
    lookahead: &mut Option<LookaheadCetraFetch>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    step: ScanStep,
) -> Result<Fulfilled, FormatError> {
    match step {
        ScanStep::NeedPackOpen { packs: to_open } => {
            if check_cancel(cancel).is_err() {
                pending_prefetches.clear();
                *lookahead = None;
                return Err(FormatError::Cancelled);
            }
            let open_res = if lookahead.is_none() {
                open_packs_async(
                    &to_open,
                    packs,
                    pack_cache,
                    meta,
                    pending_prefetches,
                    cancel,
                )
                .await
            } else {
                let mut open_fut = Box::pin(open_packs_async(
                    &to_open,
                    packs,
                    pack_cache,
                    meta,
                    pending_prefetches,
                    cancel,
                ));
                std::future::poll_fn(|cx| {
                    if cancel.is_some_and(|flag| flag.is_cancelled()) {
                        *lookahead = None;
                        return Poll::Ready(Err(FormatError::Cancelled));
                    }
                    match open_fut.as_mut().poll(cx) {
                        Poll::Ready(Ok(val)) => {
                            if let Some(la) = lookahead.as_mut() {
                                la.poll_nonblocking(cx);
                            }
                            Poll::Ready(Ok(val))
                        }
                        Poll::Ready(Err(err)) => {
                            *lookahead = None;
                            Poll::Ready(Err(err))
                        }
                        Poll::Pending => {
                            if let Some(la) = lookahead.as_mut() {
                                la.poll_nonblocking(cx);
                            }
                            Poll::Pending
                        }
                    }
                })
                .await
            };
            let opened = match open_res {
                Ok(opened) => opened,
                Err(err) => {
                    pending_prefetches.clear();
                    *lookahead = None;
                    return Err(err);
                }
            };
            if check_cancel(cancel).is_err() {
                pending_prefetches.clear();
                *lookahead = None;
                return Err(FormatError::Cancelled);
            }
            Ok(Fulfilled::PackOpens(opened))
        }
        ScanStep::NeedRanges {
            requests,
            prefetch_packs,
        } => {
            if check_cancel(cancel).is_err() {
                pending_prefetches.clear();
                *lookahead = None;
                return Err(FormatError::Cancelled);
            }
            let responses = if requests.len() == 1
                && requests[0].target == IoTarget::Cetra
                && lookahead
                    .as_ref()
                    .is_some_and(|la| la.ranges == requests[0].ranges)
                && let Some(mut la) = lookahead.take()
            {
                enqueue_prefetch_packs(packs, pack_cache, meta, prefetch_packs, pending_prefetches);
                if let Some(res) = la.ready.take() {
                    match res {
                        Ok(bufs) => {
                            if !pending_prefetches.in_flight.is_empty() {
                                poll_background_once(pending_prefetches, &mut None).await;
                            }
                            if check_cancel(cancel).is_err() {
                                pending_prefetches.clear();
                                return Err(FormatError::Cancelled);
                            }
                            vec![(IoTarget::Cetra, bufs)]
                        }
                        Err(_speculative) => {
                            fetch_ranges_and_prefetch(
                                reader,
                                packs,
                                pack_cache,
                                meta,
                                &requests,
                                Vec::new(),
                                pending_prefetches,
                                lookahead,
                                cancel,
                            )
                            .await?
                        }
                    }
                } else if let Some(mut fut) = la.fut.take() {
                    let res = std::future::poll_fn(|cx| {
                        if cancel.is_some_and(|flag| flag.is_cancelled()) {
                            pending_prefetches.clear();
                            return Poll::Ready(Err(FormatError::Cancelled));
                        }
                        match fut.as_mut().poll(cx) {
                            Poll::Ready(res) => {
                                if cancel.is_some_and(|flag| flag.is_cancelled()) {
                                    pending_prefetches.clear();
                                    return Poll::Ready(Err(FormatError::Cancelled));
                                }
                                pending_prefetches.poll_nonblocking(cx);
                                Poll::Ready(Ok(res))
                            }
                            Poll::Pending => {
                                pending_prefetches.poll_nonblocking(cx);
                                Poll::Pending
                            }
                        }
                    })
                    .await?;
                    match res {
                        Ok(bufs) => vec![(IoTarget::Cetra, bufs)],
                        Err(_speculative) => {
                            fetch_ranges_and_prefetch(
                                reader,
                                packs,
                                pack_cache,
                                meta,
                                &requests,
                                Vec::new(),
                                pending_prefetches,
                                lookahead,
                                cancel,
                            )
                            .await?
                        }
                    }
                } else {
                    fetch_ranges_and_prefetch(
                        reader,
                        packs,
                        pack_cache,
                        meta,
                        &requests,
                        Vec::new(),
                        pending_prefetches,
                        lookahead,
                        cancel,
                    )
                    .await?
                }
            } else {
                if !in_active_wave && requests.iter().any(|r| r.target == IoTarget::Cetra) {
                    *lookahead = None;
                }
                fetch_ranges_and_prefetch(
                    reader,
                    packs,
                    pack_cache,
                    meta,
                    &requests,
                    prefetch_packs,
                    pending_prefetches,
                    lookahead,
                    cancel,
                )
                .await?
            };
            if check_cancel(cancel).is_err() {
                pending_prefetches.clear();
                *lookahead = None;
                return Err(FormatError::Cancelled);
            }
            Ok(Fulfilled::Ranges(responses))
        }
        ScanStep::Batch { .. } | ScanStep::Done => Err(FormatError::Corrupt {
            reason: "driver fulfilled a step that needs no I/O",
        }),
    }
}

/// Asynchronous `.cetra` reader driving [`OpenMachine`], [`PackOpenMachine`], [`ScanMachine`],
/// and [`TakeRowsMachine`] with zero `block_on`.
/// Manual privacy-safe `fmt::Debug` (logs `meta`, `is_remote`, `has_pack_resolver`, `cached_packs_len`).
pub struct AsyncCetraReader {
    meta: Arc<CetraFileMeta>,
    reader: Arc<dyn AsyncRangeReader>,
    packs: Option<Arc<dyn AsyncPackResolver>>,
    retained_tail: Option<(u64, Bytes)>,
    pack_cache: Arc<AsyncPackCache>,
}

impl fmt::Debug for AsyncCetraReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncCetraReader")
            .field("meta", &self.meta)
            .field("is_remote", &self.reader.is_remote())
            .field("has_pack_resolver", &self.packs.is_some())
            .field("cached_packs_len", &self.pack_cache.len())
            .finish()
    }
}

impl AsyncCetraReader {
    /// Opens a `.cetra` file by fetching its hot tail (one read, or two when the default tail
    /// hint is too small).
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
        Self::open_with_pack_cache(reader, packs, tail_hint, Arc::new(AsyncPackCache::new())).await
    }

    /// Like [`Self::open_with_tail_hint`], sharing an [`AsyncPackCache`] across readers so
    /// external `.ctpk` packs referenced by multiple `.cetra` files are opened once.
    pub async fn open_with_pack_cache(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
        pack_cache: Arc<AsyncPackCache>,
    ) -> Result<Self, FormatError> {
        let effective_hint = tail_hint.or_else(|| reader.cached_tail_len());
        let mut machine = Box::new(OpenMachine::new(reader.file_len(), effective_hint)?);
        let opened = loop {
            match machine.poll()? {
                OpenStep::NeedRange(range) => {
                    let bytes = reader.read_range(range).await?;
                    machine.feed(bytes)?;
                }
                OpenStep::Done(opened) => break opened,
            }
        };
        let OpenedCetraMeta {
            meta,
            tail_start,
            tail,
        } = *opened;
        // Same retention rule as `CetraReader::open`: keep the tail only for remote readers.
        let retained_tail = (reader.is_remote()
            && tail_start < meta.hot_tail_start
            && tail.len() <= MAX_RETAINED_TAIL_BYTES)
            .then_some((tail_start, tail));
        Ok(Self {
            meta: Arc::new(meta),
            reader,
            packs,
            retained_tail,
            pack_cache,
        })
    }

    /// Opens multiple `.cetra` files concurrently (bounded by `max_concurrency`, clamped `>= 1`),
    /// sharing `pack_cache` across all opened readers and returning them in exact input order.
    pub async fn open_many_with_pack_cache(
        readers: Vec<Arc<dyn AsyncRangeReader>>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
        pack_cache: Arc<AsyncPackCache>,
        max_concurrency: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<Self>, FormatError> {
        let tasks: Vec<_> = readers
            .into_iter()
            .map(|reader| {
                let packs = packs.clone();
                let pack_cache = Arc::clone(&pack_cache);
                move || -> BoxFuture<'_, Result<Self, FormatError>> {
                    Box::pin(Self::open_with_pack_cache(
                        reader, packs, tail_hint, pack_cache,
                    ))
                }
            })
            .collect();
        run_bounded_concurrent(tasks, max_concurrency.max(1), cancel).await
    }

    /// Scans `readers` concurrently (bounded by `max_concurrency`, clamped `>= 1`) with `req`,
    /// returning per-file `Vec<DecodedBatch>` results in exact input reader order.
    pub async fn scan_many(
        readers: &[Self],
        req: ScanRequest,
        max_concurrency: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<Vec<DecodedBatch>>, FormatError> {
        let tasks: Vec<_> = readers
            .iter()
            .map(|reader| {
                let req = req.clone();
                move || -> BoxFuture<'_, Result<Vec<DecodedBatch>, FormatError>> {
                    Box::pin(reader.scan_with_hooks(req, cancel, None))
                }
            })
            .collect();
        run_bounded_concurrent(tasks, max_concurrency.max(1), cancel).await
    }

    /// The shared external pack cache used by this reader.
    pub fn pack_cache(&self) -> &Arc<AsyncPackCache> {
        &self.pack_cache
    }

    /// The file's decoded metadata.
    pub fn meta(&self) -> &Arc<CetraFileMeta> {
        &self.meta
    }

    /// Scans the file and returns every batch.
    pub async fn scan(&self, req: ScanRequest) -> Result<Vec<DecodedBatch>, FormatError> {
        self.scan_with_hooks(req, None, None).await
    }

    /// Scans the file with cooperative cancellation and an optional memory budget. On error the
    /// budget is rolled back to its size before the call.
    pub async fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let mut guard = BudgetRollbackGuard::new(budget);
        // Row IDs are not needed here, so the stream does not build them.
        let mut stream = self.scan_stream_inner(req, false)?;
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

    /// Creates a streaming [`AsyncCetraScanStream`]. The stream also returns row IDs, so both
    /// `next_batch` and `next_batch_with_row_ids` work.
    pub fn scan_stream(&self, req: ScanRequest) -> Result<AsyncCetraScanStream, FormatError> {
        self.scan_stream_inner(req, true)
    }

    fn scan_stream_inner(
        &self,
        req: ScanRequest,
        include_row_ids: bool,
    ) -> Result<AsyncCetraScanStream, FormatError> {
        let machine = Box::new(ScanMachine::new(
            Arc::clone(&self.meta),
            self.reader.is_remote(),
            self.retained_tail.clone(),
            req,
            include_row_ids,
        )?);
        Ok(AsyncCetraScanStream {
            machine,
            reader: Arc::clone(&self.reader),
            packs: self.packs.clone(),
            pack_cache: Arc::clone(&self.pack_cache),
            pending_prefetches: PendingPrefetches::default(),
            lookahead: None,
            failed: false,
        })
    }

    /// Reads the rows at `row_ids` (file-global, 0-based) under the projection in `req`.
    pub async fn take_rows(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        self.take_rows_with_hooks(row_ids, req, None, None).await
    }

    /// [`Self::take_rows`] with cooperative cancellation and an optional memory budget. On error
    /// the budget is rolled back to its size before the call.
    pub async fn take_rows_with_hooks(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let mut guard = BudgetRollbackGuard::new(budget);
        let outcome = self.drive_take(row_ids, req, cancel, guard.budget()).await;
        if outcome.is_ok() {
            guard.disarm();
        }
        outcome
    }

    async fn drive_take(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let mut machine = Box::new(TakeRowsMachine::new(
            Arc::clone(&self.meta),
            self.reader.is_remote(),
            self.retained_tail.clone(),
            row_ids,
            req,
        )?);
        let mut pending_prefetches = PendingPrefetches::default();
        let mut out = Vec::new();
        loop {
            match machine.poll(cancel, budget.as_deref_mut().map(as_sync_budget))? {
                ScanStep::Batch { batch, .. } => out.push(batch),
                ScanStep::Done => return Ok(out),
                step => {
                    let fulfilled = fulfill(
                        self.reader.as_ref(),
                        self.packs.as_ref(),
                        &self.pack_cache,
                        Some(&self.meta),
                        &mut pending_prefetches,
                        false,
                        &mut None,
                        cancel,
                        step,
                    )
                    .await?;
                    match fulfilled {
                        Fulfilled::PackOpens(opened) => machine.feed_pack_opens(opened)?,
                        Fulfilled::Ranges(responses) => machine.feed_ranges(responses)?,
                    }
                }
            }
        }
    }
}

/// Streaming asynchronous scan cursor yielding one materialized [`DecodedBatch`] at a time.
/// Sticky-failed on any error (subsequent polls return `FormatError::Corrupt { reason: "async scan stream polled after failure" }`).
/// Manual privacy-safe `fmt::Debug` (logs `machine`, `has_pack_resolver`, `pending_prefetches`,
/// `lookahead`, and `failed` only).
pub struct AsyncCetraScanStream {
    machine: Box<ScanMachine>,
    reader: Arc<dyn AsyncRangeReader>,
    packs: Option<Arc<dyn AsyncPackResolver>>,
    pack_cache: Arc<AsyncPackCache>,
    pending_prefetches: PendingPrefetches,
    lookahead: Option<LookaheadCetraFetch>,
    failed: bool,
}

impl fmt::Debug for AsyncCetraScanStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncCetraScanStream")
            .field("machine", &self.machine)
            .field("has_pack_resolver", &self.packs.is_some())
            .field("pending_prefetches", &self.pending_prefetches)
            .field("lookahead", &self.lookahead)
            .field("failed", &self.failed)
            .finish()
    }
}

impl AsyncCetraScanStream {
    /// Projected schema of the batches this stream yields.
    pub fn proj_schema(&self) -> &Arc<crate::types::FormatSchema> {
        self.machine.proj_schema()
    }

    /// Yields the next batch, or `Ok(None)` when the scan is complete.
    pub async fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<DecodedBatch>, FormatError> {
        Ok(self
            .next_batch_with_row_ids(cancel, budget)
            .await?
            .map(|(batch, _)| batch))
    }

    /// Yields the next batch with the file-global row IDs of its active rows.
    pub async fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<(DecodedBatch, Vec<u64>)>, FormatError> {
        if self.failed {
            return Err(FormatError::Corrupt {
                reason: "async scan stream polled after failure",
            });
        }
        let mut guard = StreamStepGuard::new(&mut self.failed, budget);
        let step = advance(
            &mut self.machine,
            &self.reader,
            self.packs.as_ref(),
            &self.pack_cache,
            &mut self.pending_prefetches,
            &mut self.lookahead,
            cancel,
            guard.budget(),
        )
        .await;
        match step {
            Ok(Some(next)) => {
                guard.disarm();
                Ok(Some(next))
            }
            Ok(None) => {
                self.pending_prefetches.clear();
                self.lookahead = None;
                guard.disarm();
                Ok(None)
            }
            Err(err) => {
                self.pending_prefetches.clear();
                self.lookahead = None;
                guard.poison();
                Err(err)
            }
        }
    }
}

/// Drives `machine` until it yields a batch or is done, fulfilling its I/O requests. Split out of
/// [`AsyncCetraScanStream`] so the caller can borrow the stream's `failed` flag beside it.
#[allow(clippy::too_many_arguments)]
async fn advance(
    machine: &mut ScanMachine,
    reader: &Arc<dyn AsyncRangeReader>,
    packs: Option<&Arc<dyn AsyncPackResolver>>,
    pack_cache: &Arc<AsyncPackCache>,
    pending_prefetches: &mut PendingPrefetches,
    lookahead: &mut Option<LookaheadCetraFetch>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    mut budget: Option<&mut AsyncMemoryBudget<'_>>,
) -> Result<Option<(DecodedBatch, Vec<u64>)>, FormatError> {
    loop {
        match machine.poll(cancel, budget.as_deref_mut().map(as_sync_budget))? {
            ScanStep::Batch { batch, row_ids } => {
                maybe_start_lookahead(machine, reader, cancel, lookahead);
                poll_background_once(pending_prefetches, lookahead).await;
                return Ok(Some((batch, row_ids.unwrap_or_default())));
            }
            ScanStep::Done => return Ok(None),
            step => {
                if matches!(&step, ScanStep::NeedPackOpen { .. })
                    || matches!(
                        &step,
                        ScanStep::NeedRanges { requests, .. }
                        if !requests.iter().any(|r| r.target == IoTarget::Cetra)
                    )
                {
                    maybe_start_lookahead(machine, reader, cancel, lookahead);
                }
                let in_active_wave = machine.is_active();
                let fulfilled = fulfill(
                    reader.as_ref(),
                    packs,
                    pack_cache,
                    Some(machine.meta()),
                    pending_prefetches,
                    in_active_wave,
                    lookahead,
                    cancel,
                    step,
                )
                .await?;
                match fulfilled {
                    Fulfilled::PackOpens(opened) => machine.feed_pack_opens(opened)?,
                    Fulfilled::Ranges(responses) => machine.feed_ranges(responses)?,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::{AtomicCancelFlag, FixedMemoryBudget};
    use crate::reader::{
        CetraReader, IdLookup, InMemoryPackResolver, PackResolver, SubstringQuery, TopKSpec,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[cfg(not(target_arch = "wasm32"))]
    fn assert_send<T: Send>(_: T) {}

    fn is_corrupt(err: &FormatError) -> bool {
        matches!(err, FormatError::Corrupt { .. })
    }

    #[tokio::test]
    async fn async_slice_reader_and_in_memory_pack_resolver_bounds() {
        let reader = AsyncSliceReader::new(Bytes::from_static(b"0123456789"));
        assert_eq!(reader.file_len(), 10);
        assert!(!reader.is_remote());
        assert!(
            AsyncSliceReader::new(Bytes::new())
                .with_remote_hint(true)
                .is_remote()
        );
        assert_eq!(reader.as_bytes(), b"0123456789");

        assert_eq!(&reader.read_range(2..5).await.unwrap()[..], b"234");
        assert!(reader.read_range(4..4).await.unwrap().is_empty());
        assert!(is_corrupt(&reader.read_range(5..11).await.unwrap_err()));
        assert!(is_corrupt(
            &reader
                .read_range(Range { start: 5, end: 3 })
                .await
                .unwrap_err()
        ));
        let batch = reader.read_ranges(&[0..2, 8..10]).await.unwrap();
        assert_eq!(&batch[0][..], b"01");
        assert_eq!(&batch[1][..], b"89");
        assert!(is_corrupt(
            &reader.read_ranges(&[0..1, 9..12]).await.unwrap_err()
        ));

        let debug = format!("{reader:?}");
        assert!(debug.contains("len") && !debug.contains("0123"));

        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert_bytes([1; 16], Bytes::from_static(b"pack"));
        let found = packs.open_pack([1; 16], "p.ctpk").await.ok().unwrap();
        assert_eq!(found.file_len(), 4);
        assert!(matches!(
            packs.open_pack([2; 16], "q.ctpk").await,
            Err(FormatError::MissingPack { pack_id }) if pack_id == [2; 16]
        ));
        assert!(format!("{packs:?}").contains("packs_len: 1"));
    }

    /// Counts the reads and the pack opens made through the async I/O boundary.
    struct CountingReader {
        inner: AsyncSliceReader,
        reads: AtomicUsize,
    }

    impl AsyncRangeReader for CountingReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    struct CountingPacks {
        inner: AsyncInMemoryPackResolver,
        opens: AtomicUsize,
    }

    impl AsyncPackResolver for CountingPacks {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.inner.open_pack(pack_id, relative_path)
        }
    }

    #[tokio::test]
    async fn prefetch_failures_are_isolated_from_the_range_read() {
        let reader = AsyncSliceReader::new(Bytes::from_static(b"0123456789"));
        let mut packs = AsyncInMemoryPackResolver::new();
        // An unparseable pack: its bytes are not a `.ctpk` at all, so `PackOpenMachine` fails.
        packs.insert_bytes([3; 16], Bytes::from_static(b"not a pack"));
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let cache = Arc::new(AsyncPackCache::new());
        let prefetch = vec![
            PackOpenRequest {
                pack_id: [4; 16],
                relative_path: "missing.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: [3; 16],
                relative_path: "bad.ctpk".to_owned(),
            },
        ];
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(1..3)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            prefetch,
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].0, IoTarget::Cetra);
        assert_eq!(&responses[0].1[0][..], b"12");
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn cancelled_fetch_returns_cancelled_without_reading() {
        let reader = CountingReader {
            inner: AsyncSliceReader::new(Bytes::from_static(b"0123456789")),
            reads: AtomicUsize::new(0),
        };
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(AsyncInMemoryPackResolver::new());
        let cache = Arc::new(AsyncPackCache::new());
        let flag = Arc::new(AtomicCancelFlag::default());
        flag.cancel();
        let dyn_flag: Arc<dyn CancelFlag> = flag;
        let prefetch = vec![PackOpenRequest {
            pack_id: [4; 16],
            relative_path: "x.ctpk".to_owned(),
        }];
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(1..3)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let err = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            prefetch,
            &mut pending,
            &mut lookahead,
            Some(&dyn_flag),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
        assert_eq!(reader.reads.load(Ordering::SeqCst), 0);
        assert!(cache.is_empty());
    }

    /// Completes each read only after returning `Pending` `yields` times, waking the waker each
    /// time, so the drivers must poll their futures more than once.
    struct YieldingReader {
        inner: AsyncSliceReader,
        yields: usize,
    }

    /// Returns `Pending` `0` more times, then `Ready`.
    struct YieldN(usize);

    impl Future for YieldN {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 == 0 {
                Poll::Ready(())
            } else {
                self.0 -= 1;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    impl AsyncRangeReader for YieldingReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            let yields = self.yields;
            let read = self.inner.read_range(range);
            Box::pin(async move {
                YieldN(yields).await;
                read.await
            })
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    #[tokio::test]
    async fn prefetch_failure_while_the_range_read_is_pending_still_returns_ok() {
        let reader = YieldingReader {
            inner: AsyncSliceReader::new(Bytes::from_static(b"0123456789")),
            yields: 3,
        };
        let mut packs = AsyncInMemoryPackResolver::new();
        // The unparseable pack fails after one yield, while the range read is still pending.
        packs.insert(
            [3; 16],
            Arc::new(YieldingReader {
                inner: AsyncSliceReader::new(Bytes::from_static(b"not a pack")),
                yields: 1,
            }),
        );
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(1..3)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: [3; 16],
                relative_path: "bad.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(&responses[0].1[0][..], b"12");
        assert!(cache.is_empty());
    }

    #[cfg(feature = "write")]
    mod write_fixtures {
        use super::*;
        use crate::writer::test_spans_write_options;
        use crate::{
            CetraWriter, ChunkPackBuilder, DecodedColumn, DecodedFlat, DecodedFlatColumn,
            EmbeddedPackOptions, FixedBinaryBuffer, FormatField, FormatSchema, PackMode,
            PackWriteOptions, PhysicalType, ScalarValue, TimeUnit, Utf8Buffer, WriteOptions,
            WriteProfile,
        };
        use std::io::Cursor;

        pub(super) const PACK_ID: [u8; 16] = [0x42; 16];

        /// A `.cetra` file with 300 span rows (sorted by `start_time`, 96 rows per row group) and
        /// its external pack when `external_pack` is set.
        pub(super) struct Fixture {
            pub bytes: Vec<u8>,
            pub pack: Option<([u8; 16], Vec<u8>)>,
        }

        pub(super) fn fixture(external_pack: Option<[u8; 16]>) -> Fixture {
            fixture_with_blooms(external_pack, false, true)
        }

        /// [`fixture`]; with `mixed`, every 16th row holds a short (inline) input.
        pub(super) fn fixture_with(external_pack: Option<[u8; 16]>, mixed: bool) -> Fixture {
            fixture_with_blooms(external_pack, mixed, true)
        }

        /// [`fixture`] without bloom filters so `IdLookup` enters `Point` wave without bloom pruning.
        pub(super) fn fixture_no_bloom(external_pack: [u8; 16]) -> Fixture {
            fixture_with_blooms(Some(external_pack), false, false)
        }

        fn fixture_with_blooms(
            external_pack: Option<[u8; 16]>,
            mixed: bool,
            blooms: bool,
        ) -> Fixture {
            let n = 300usize;
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
                FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                FormatField::new("status", PhysicalType::Utf8, false),
                FormatField::new("name", PhysicalType::Utf8, false),
                FormatField::new("input", PhysicalType::Utf8, false),
            ])
            .unwrap();
            let mut starts = Vec::with_capacity(n);
            let mut trace_ids: Vec<[u8; 16]> = Vec::with_capacity(n);
            let mut statuses = Vec::with_capacity(n);
            let mut names = Vec::with_capacity(n);
            let mut inputs = Vec::with_capacity(n);
            for i in 0..n {
                starts.push(10_000 + i as i64 * 100);
                let mut id = [0u8; 16];
                id[..8].copy_from_slice(&(i as u64).to_be_bytes());
                trace_ids.push(id);
                statuses.push(if i % 3 == 0 { "ERROR" } else { "OK" });
                names.push(format!("span-op-{}", i % 10));
                let filler = "p".repeat(2_000);
                inputs.push(if mixed && i % 16 == 0 {
                    format!("in_{i:05}")
                } else if i % 15 == 0 {
                    format!("NEEDLE_HIT_{i}_{filler}")
                } else {
                    format!("row_{i}_{filler}")
                });
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(
                                FixedBinaryBuffer::try_new(16, trace_ids.into_flattened()).unwrap(),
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
                                Utf8Buffer::try_from_slices(names.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();

            let mut opts = test_spans_write_options(WriteProfile::L1Compact);
            opts.sort_cols = vec![0];
            opts.row_group_size = 96;
            opts.mini_block_size = 32;
            if !blooms {
                opts.bloom_cols.clear();
                opts.hot_bloom_col = None;
            }
            match external_pack {
                None => {
                    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
                    let mut out = Vec::new();
                    let mut writer =
                        CetraWriter::new(Cursor::new(&mut out), schema, opts, None).unwrap();
                    writer.write_batch(&batch).unwrap();
                    writer.finish().unwrap();
                    Fixture {
                        bytes: out,
                        pack: None,
                    }
                }
                Some(pack_id) => {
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
                    let mut writer = CetraWriter::new_with_owned_pack(
                        Cursor::new(Vec::new()),
                        schema,
                        opts,
                        Some(pb),
                    )
                    .unwrap();
                    writer.write_batch(&batch).unwrap();
                    let (cetra, _stats, owned_pack) = writer.finish_into_inner().unwrap();
                    let (pack, _pack_stats) = owned_pack.unwrap();
                    Fixture {
                        bytes: cetra.into_inner(),
                        pack: Some((pack_id, pack.into_inner())),
                    }
                }
            }
        }

        /// 6 RGs × 1,500 rows × 16 KiB repetitive `FixedSizeBinary` (`blob`) + `id` + payload
        /// `input` (> 128 MiB `P1_WAVE_MAX_RAW_BYTES`, < 2 MiB compressed), splitting filtered
        /// scans on `blob` into Wave 0 (RGs 0..=4) and Wave 1 (RG 5).
        pub(super) fn multi_wave_filtered_fixture(external_pack: Option<[u8; 16]>) -> Fixture {
            const BLOB_WIDTH: usize = 16 * 1024;
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new(
                    "blob",
                    PhysicalType::FixedSizeBinary(BLOB_WIDTH as u32),
                    false,
                ),
                FormatField::new("input", PhysicalType::Utf8, false),
            ])
            .unwrap();
            let n_rgs = 6usize;
            let rows_per_rg = 1_500usize;
            let mut opts = WriteOptions::new(WriteProfile::L1Compact);
            opts.row_group_size = rows_per_rg;
            opts.mini_block_size = rows_per_rg;
            opts.payload_cols = vec!["input".to_owned()];

            let write_all = |writer: &mut CetraWriter<Cursor<Vec<u8>>>| {
                for rg in 0..n_rgs {
                    let start = (rg * rows_per_rg) as i64;
                    let ids: Vec<i64> = (start..start + rows_per_rg as i64).collect();
                    let mut blobs = vec![b'A'; rows_per_rg * BLOB_WIDTH];
                    let mut inputs: Vec<String> = Vec::with_capacity(rows_per_rg);
                    for local in 0..rows_per_rg {
                        let global = start + local as i64;
                        let off = local * BLOB_WIDTH;
                        blobs[off + 32..off + 40].copy_from_slice(&global.to_le_bytes());
                        // Keep ~60:1 Zstd compression ratio (<< MAX_DECOMPRESS_RATIO=1024) so
                        // `L1Compact` stores compressed frames (< 2 MiB total) while `raw_len`
                        // remains 24 MiB/RG (> 128 MiB `P1_WAVE_MAX_RAW_BYTES` across 6 RGs).
                        let mut x = (global as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
                        for idx in 0..32 {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                            let dst = off + 64 + idx * 8;
                            blobs[dst..dst + 8].copy_from_slice(&x.to_le_bytes());
                        }
                        // Deterministic incompressible 512-char payload so an embedded pack exceeds
                        // `MAX_RETAINED_TAIL_BYTES` (1 MiB) and each RG reads its own frames.
                        let mut pay = format!("row_{global:05}_");
                        let mut px = (global as u64).wrapping_add(0xd1b5_4a32_d192_ed03);
                        for _ in 0..512 {
                            px ^= px << 13;
                            px ^= px >> 7;
                            px ^= px << 17;
                            pay.push((b'a' + (px as u8 & 0x0f)) as char);
                        }
                        inputs.push(pay);
                    }
                    let batch = DecodedBatch::try_new_all(
                        Arc::clone(&schema),
                        vec![
                            DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                            ),
                            DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::FixedSizeBinary(
                                        FixedBinaryBuffer::try_new(BLOB_WIDTH as u32, blobs)
                                            .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                            DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Utf8(
                                        Utf8Buffer::try_from_slices(
                                            inputs.iter().map(String::as_str),
                                        )
                                        .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            ),
                        ],
                        rows_per_rg,
                    )
                    .unwrap();
                    writer.write_batch(&batch).unwrap();
                }
            };

            match external_pack {
                None => {
                    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
                    let mut writer =
                        CetraWriter::new(Cursor::new(Vec::new()), Arc::clone(&schema), opts, None)
                            .unwrap();
                    write_all(&mut writer);
                    let (cetra, _stats, _owned_pack) = writer.finish_into_inner().unwrap();
                    Fixture {
                        bytes: cetra.into_inner(),
                        pack: None,
                    }
                }
                Some(pack_id) => {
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
                    let mut writer = CetraWriter::new_with_owned_pack(
                        Cursor::new(Vec::new()),
                        Arc::clone(&schema),
                        opts,
                        Some(pb),
                    )
                    .unwrap();
                    write_all(&mut writer);
                    let (cetra, _stats, owned_pack) = writer.finish_into_inner().unwrap();
                    let (pack, _pack_stats) = owned_pack.unwrap();
                    Fixture {
                        bytes: cetra.into_inner(),
                        pack: Some((pack_id, pack.into_inner())),
                    }
                }
            }
        }

        pub(super) fn rows(batches: &[DecodedBatch]) -> Vec<Vec<ScalarValue>> {
            let mut out = Vec::new();
            for batch in batches {
                let compact = batch.compact().unwrap();
                for r in 0..compact.num_rows() {
                    out.push(
                        compact
                            .columns()
                            .iter()
                            .map(|c| c.get_scalar(r).unwrap())
                            .collect(),
                    );
                }
            }
            out
        }

        pub(super) fn sync_reader(fx: &Fixture) -> Arc<CetraReader> {
            let packs = fx.pack.as_ref().map(|(id, bytes)| {
                let mut resolver = InMemoryPackResolver::new();
                resolver.insert_bytes(*id, bytes.clone()).unwrap();
                Arc::new(resolver) as Arc<dyn PackResolver>
            });
            Arc::new(
                CetraReader::open(Arc::new(crate::SliceReader::new(fx.bytes.clone())), packs)
                    .unwrap(),
            )
        }

        pub(super) fn async_packs(fx: &Fixture) -> Option<Arc<CountingPacks>> {
            fx.pack.as_ref().map(|(id, bytes)| {
                let mut inner = AsyncInMemoryPackResolver::new();
                inner.insert_bytes(*id, bytes.clone());
                Arc::new(CountingPacks {
                    inner,
                    opens: AtomicUsize::new(0),
                })
            })
        }

        pub(super) fn async_file(fx: &Fixture, remote: bool) -> Arc<CountingReader> {
            Arc::new(CountingReader {
                inner: AsyncSliceReader::new(fx.bytes.clone()).with_remote_hint(remote),
                reads: AtomicUsize::new(0),
            })
        }
    }

    #[cfg(feature = "write")]
    use write_fixtures::{
        PACK_ID, async_file, async_packs, fixture, fixture_no_bloom, fixture_with,
        multi_wave_filtered_fixture, rows, sync_reader,
    };

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_cetra_reader_matches_sync_reader_for_embedded_and_external_packs() {
        for external in [None, Some(PACK_ID)] {
            let fx = fixture(external);
            let file = async_file(&fx, true);
            let packs = async_packs(&fx);
            let packs_dyn: Option<Arc<dyn AsyncPackResolver>> =
                packs.clone().map(|p| p as Arc<dyn AsyncPackResolver>);
            let reader =
                AsyncCetraReader::open(Arc::clone(&file) as Arc<dyn AsyncRangeReader>, packs_dyn)
                    .await
                    .unwrap();
            assert_eq!(reader.meta().file_len, fx.bytes.len() as u64);

            let sync = sync_reader(&fx);
            let req = ScanRequest {
                projection: Some(vec![0, 2, 4]),
                ..ScanRequest::default()
            };
            let expected = rows(&sync.scan(&req).unwrap());
            assert_eq!(expected.len(), 300);

            // `scan` matches the reference.
            assert_eq!(rows(&reader.scan(req.clone()).await.unwrap()), expected);

            // The streaming cursor matches `next_batch` and `next_batch_with_row_ids`.
            let mut stream = reader.scan_stream(req.clone()).unwrap();
            let mut ids = Vec::new();
            let mut streamed = Vec::new();
            while let Some((batch, row_ids)) =
                stream.next_batch_with_row_ids(None, None).await.unwrap()
            {
                streamed.extend(rows(std::slice::from_ref(&batch)));
                ids.extend(row_ids);
            }
            assert_eq!(streamed, expected);
            let mut sync_iter = sync.scan_iter(req.clone()).unwrap();
            let mut sync_ids = Vec::new();
            while let Some((_, row_ids)) = sync_iter.next_batch_with_row_ids(None, None).unwrap() {
                sync_ids.extend(row_ids);
            }
            assert_eq!(ids, sync_ids);
            assert_eq!(ids.len(), 300);

            // Post-Done idempotence, even when cancel is set after `Done`.
            let flag = Arc::new(AtomicCancelFlag::default());
            let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
            flag.cancel();
            assert!(
                stream
                    .next_batch(Some(&dyn_flag), None)
                    .await
                    .unwrap()
                    .is_none()
            );

            // `top_k` matches the reference.
            let topk = ScanRequest {
                projection: Some(vec![0, 4]),
                top_k: Some(TopKSpec {
                    col_idx: 0,
                    descending: true,
                    limit: 7,
                }),
                ..ScanRequest::default()
            };
            assert_eq!(
                rows(&reader.scan(topk.clone()).await.unwrap()),
                rows(&sync.scan(&topk).unwrap())
            );

            // `take_rows` matches the reference, with and without hooks.
            let take_ids = [0u64, 17, 150, 299];
            let take_expected = rows(
                &sync
                    .take_rows(&take_ids, Some(&[0usize, 2, 4][..]), 1)
                    .unwrap(),
            );
            assert_eq!(
                rows(&reader.take_rows(&take_ids, req.clone()).await.unwrap()),
                take_expected
            );
            assert_eq!(
                rows(
                    &reader
                        .take_rows_with_hooks(&take_ids, req.clone(), None, None)
                        .await
                        .unwrap()
                ),
                take_expected
            );

            // The pack is opened once per reader: a second scan reuses the cache.
            if let Some(packs) = &packs {
                let opens = packs.opens.load(Ordering::SeqCst);
                assert!(opens >= 1, "external scan must open the pack");
                let _ = reader.scan(req.clone()).await.unwrap();
                assert_eq!(packs.opens.load(Ordering::SeqCst), opens);
            }
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_open_tail_hint_reads_and_send_bounds() {
        let fx = fixture(Some(PACK_ID));

        // A default tail hint reads the file's tail in one request.
        let file = async_file(&fx, true);
        let reader = AsyncCetraReader::open(Arc::clone(&file) as Arc<dyn AsyncRangeReader>, None)
            .await
            .unwrap();
        assert_eq!(file.reads.load(Ordering::SeqCst), 1);
        drop(reader);

        // A tail hint smaller than the metadata needs a second read.
        let file = async_file(&fx, true);
        let reader = AsyncCetraReader::open_with_tail_hint(
            Arc::clone(&file) as Arc<dyn AsyncRangeReader>,
            None,
            Some(1),
        )
        .await
        .unwrap();
        assert_eq!(file.reads.load(Ordering::SeqCst), 2);

        // Futures from the public API are `Send` on native targets.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let file: Arc<dyn AsyncRangeReader> = Arc::clone(&file) as Arc<dyn AsyncRangeReader>;
            assert_send(AsyncCetraReader::open(Arc::clone(&file), None));
            assert_send(AsyncCetraReader::open_with_tail_hint(
                Arc::clone(&file),
                None,
                Some(1),
            ));
            assert_send(AsyncCetraReader::open_with_pack_cache(
                Arc::clone(&file),
                None,
                None,
                Arc::new(AsyncPackCache::new()),
            ));
            assert_send(reader.scan(ScanRequest::default()));
            assert_send(reader.take_rows(&[0], ScanRequest::default()));
            let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
            assert_send(stream.next_batch(None, None));
            assert_send(stream.next_batch_with_row_ids(None, None));
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_scan_failures_are_sticky_pack_errors_are_not_cached_and_budgets_roll_back() {
        let fx = fixture(Some(PACK_ID));
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };

        // Without a pack resolver the external pack is missing.
        let reader = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let err = reader.scan(req.clone()).await.unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { .. }));

        // A pack whose header names another id is rejected, and the cache stays empty.
        let other = fixture(Some([0x55; 16]));
        let mut wrong = AsyncInMemoryPackResolver::new();
        wrong.insert_bytes(PACK_ID, other.pack.as_ref().unwrap().1.clone());
        let reader = AsyncCetraReader::open(
            async_file(&fx, false),
            Some(Arc::new(wrong) as Arc<dyn AsyncPackResolver>),
        )
        .await
        .unwrap();
        let err = reader.scan(req.clone()).await.unwrap_err();
        assert!(is_corrupt(&err));
        assert!(reader.pack_cache().is_empty());

        // A cancelled scan fails, and the stream stays failed afterwards.
        let good = async_packs(&fx);
        let good_dyn: Option<Arc<dyn AsyncPackResolver>> =
            good.map(|p| p as Arc<dyn AsyncPackResolver>);
        let reader = AsyncCetraReader::open(async_file(&fx, false), good_dyn)
            .await
            .unwrap();
        let flag = Arc::new(AtomicCancelFlag::default());
        flag.cancel();
        let dyn_flag: Arc<dyn CancelFlag> = flag;
        let err = reader
            .scan_with_hooks(req.clone(), Some(&dyn_flag), None)
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
        let mut stream = reader.scan_stream(req.clone()).unwrap();
        assert!(matches!(
            stream.next_batch(Some(&dyn_flag), None).await,
            Err(FormatError::Cancelled)
        ));
        assert!(is_corrupt(
            &stream.next_batch(None, None).await.unwrap_err()
        ));

        // A budget too small for one batch fails the scan, and it is rolled back to zero.
        let reader = AsyncCetraReader::open(
            async_file(&fx, false),
            async_packs(&fx).map(|p| p as Arc<dyn AsyncPackResolver>),
        )
        .await
        .unwrap();
        let mut budget = FixedMemoryBudget::new(64);
        assert!(
            reader
                .scan_with_hooks(req.clone(), None, Some(&mut budget))
                .await
                .is_err()
        );
        assert_eq!(budget.size(), 0);
        let mut budget = FixedMemoryBudget::new(64);
        assert!(
            reader
                .take_rows_with_hooks(&[0, 1], req.clone(), None, Some(&mut budget))
                .await
                .is_err()
        );
        assert_eq!(budget.size(), 0);

        // A generous budget passes, and its reservation covers the returned batches.
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        let batches = reader
            .scan_with_hooks(req, None, Some(&mut budget))
            .await
            .unwrap();
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 300);
        assert!(budget.size() > 0);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn speculative_prefetch_caches_a_verified_pack_before_it_is_needed() {
        let fx = fixture(Some(PACK_ID));
        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let cache = Arc::new(AsyncPackCache::new());
        let reader = AsyncSliceReader::new(fx.bytes.clone());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(0..4)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: PACK_ID,
                relative_path: "x.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].1.len(), 1);
        assert!(is_cached(&cache, PACK_ID));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_cetra_reader_uses_the_remote_tail_retention_rule() {
        let fx = fixture(None);
        // Remote readers keep the tail; local readers do not. Results match either way.
        let local = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let remote = AsyncCetraReader::open(async_file(&fx, true), None)
            .await
            .unwrap();
        assert!(local.retained_tail.is_none());
        assert!(remote.retained_tail.is_some());
        let req = ScanRequest::default();
        assert_eq!(
            rows(&local.scan(req.clone()).await.unwrap()),
            rows(&remote.scan(req).await.unwrap())
        );
    }

    /// Cancels the scan from inside a read: the read numbered `cancel_at` (counted from 1) sets
    /// the flag, then returns its bytes. A cancel during I/O must still fail the call, not feed
    /// the machine.
    #[cfg(feature = "write")]
    struct CancelOnRead {
        inner: AsyncSliceReader,
        flag: Arc<AtomicCancelFlag>,
        reads: AtomicUsize,
        cancel_at: AtomicUsize,
    }

    #[cfg(feature = "write")]
    impl CancelOnRead {
        /// Arms the cancel to fire on the `extra_reads`-th read from now.
        fn arm_after(&self, extra_reads: usize) {
            let next = self.reads.load(Ordering::SeqCst) + extra_reads;
            self.cancel_at.store(next, Ordering::SeqCst);
        }
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for CancelOnRead {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            let seen = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if self.cancel_at.load(Ordering::SeqCst) == seen {
                self.flag.cancel();
            }
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    #[cfg(feature = "write")]
    fn cancel_on_read_file(
        fx: &write_fixtures::Fixture,
    ) -> (Arc<CancelOnRead>, Arc<dyn CancelFlag>) {
        let flag = Arc::new(AtomicCancelFlag::default());
        let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
        let file = Arc::new(CancelOnRead {
            inner: AsyncSliceReader::new(fx.bytes.clone()),
            flag,
            reads: AtomicUsize::new(0),
            cancel_at: AtomicUsize::new(0),
        });
        (file, dyn_flag)
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn cancel_during_io_fails_the_call_and_rolls_the_budget_back() {
        let fx = fixture(None);
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };

        // scan_stream: some batches succeed, then the cancel lands during a later read.
        let (file, dyn_flag) = cancel_on_read_file(&fx);
        let reader = AsyncCetraReader::open(Arc::clone(&file) as Arc<dyn AsyncRangeReader>, None)
            .await
            .unwrap();
        let mut stream = reader.scan_stream(req.clone()).unwrap();
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        file.arm_after(2);
        let mut batches = 0usize;
        loop {
            let before = budget.size();
            match stream
                .next_batch_with_row_ids(Some(&dyn_flag), Some(&mut budget))
                .await
            {
                Ok(Some(_)) => batches += 1,
                Ok(None) => panic!("scan finished without observing the cancel"),
                Err(err) => {
                    assert!(matches!(err, FormatError::Cancelled), "got {err:?}");
                    assert_eq!(budget.size(), before, "a failed call must roll back");
                    break;
                }
            }
        }
        assert!(batches <= 4, "the scan has 4 row groups");
        // The failed stream stays failed.
        assert!(is_corrupt(
            &stream.next_batch(None, None).await.unwrap_err()
        ));

        // take_rows_with_hooks: the cancel lands on the first read, so the budget returns to zero.
        let (file, dyn_flag) = cancel_on_read_file(&fx);
        let reader = AsyncCetraReader::open(Arc::clone(&file) as Arc<dyn AsyncRangeReader>, None)
            .await
            .unwrap();
        file.arm_after(1);
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        let err = reader
            .take_rows_with_hooks(&[0, 150], req.clone(), Some(&dyn_flag), Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled), "got {err:?}");
        assert_eq!(budget.size(), 0);

        // scan_with_hooks: the same rollback guarantee for the whole scan.
        let (file, dyn_flag) = cancel_on_read_file(&fx);
        let reader = AsyncCetraReader::open(Arc::clone(&file) as Arc<dyn AsyncRangeReader>, None)
            .await
            .unwrap();
        file.arm_after(1);
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        let err = reader
            .scan_with_hooks(req, Some(&dyn_flag), Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled), "got {err:?}");
        assert_eq!(budget.size(), 0);
    }

    /// A valid pack registered under an id it does not carry: the header check fails, the
    /// prefetch is dropped, and the range read still succeeds with no cache entry.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn prefetch_of_a_pack_registered_under_the_wrong_id_is_isolated() {
        let fx = fixture(Some(PACK_ID));
        let (_, pack_bytes) = fx.pack.clone().unwrap();
        let wrong_id = [9; 16];
        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert_bytes(wrong_id, pack_bytes);
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let reader = AsyncSliceReader::new(fx.bytes.clone());
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(1..3)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: wrong_id,
                relative_path: "wrong.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(&responses[0].1[0][..], &fx.bytes[1..3]);
        assert!(cache.is_empty());
    }

    /// The prefetch and the range read both yield `Pending` before completing; while the range read
    /// yields more times than the prefetch, both make progress across shared polls without blocking
    /// on slower prefetches, so the pack is cached when the range read finishes.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn range_read_and_prefetch_that_yield_are_both_awaited() {
        let fx = fixture(Some(PACK_ID));
        let (_, pack_bytes) = fx.pack.clone().unwrap();
        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert(
            PACK_ID,
            Arc::new(YieldingReader {
                inner: AsyncSliceReader::new(pack_bytes),
                yields: 1,
            }),
        );
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let reader = YieldingReader {
            inner: AsyncSliceReader::new(fx.bytes.clone()),
            yields: 3,
        };
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: vec![1..3, 10..12],
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: PACK_ID,
                relative_path: "p.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        let bufs = &responses[0].1;
        assert_eq!(&bufs[0][..], &fx.bytes[1..3]);
        assert_eq!(&bufs[1][..], &fx.bytes[10..12]);
        assert!(cache.lock().packs.contains_key(&PACK_ID));
    }

    /// The budget admits the first batch but not the second. The failing call rolls back to the
    /// first batch's reservation, and the stream then stays sticky.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn scan_stream_budget_exhaustion_rolls_back_and_sticks() {
        let fx = fixture(None);
        let reader = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let req = ScanRequest::default();

        // Measure the reservation of the first two batches with an unlimited budget.
        let mut measure = FixedMemoryBudget::new(usize::MAX / 2);
        let mut stream = reader.scan_stream(req.clone()).unwrap();
        assert!(
            stream
                .next_batch(None, Some(&mut measure))
                .await
                .unwrap()
                .is_some()
        );
        let first = measure.size();
        assert!(
            stream
                .next_batch(None, Some(&mut measure))
                .await
                .unwrap()
                .is_some()
        );
        let second_delta = measure.size() - first;
        assert!(first > 0 && second_delta > 0, "no split between batches");

        // A budget that admits the first batch but not the second.
        let mut budget = FixedMemoryBudget::new(first + second_delta - 1);
        let mut stream = reader.scan_stream(req).unwrap();
        assert!(
            stream
                .next_batch(None, Some(&mut budget))
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(budget.size(), first);
        let err = stream
            .next_batch(None, Some(&mut budget))
            .await
            .unwrap_err();
        assert!(matches!(err, FormatError::MemoryExceeded), "got {err:?}");
        assert_eq!(budget.size(), first, "a failed call must roll back");
        assert!(is_corrupt(
            &stream.next_batch(None, None).await.unwrap_err()
        ));
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn hooked_futures_with_cancel_and_budget_are_send() {
        let fx = fixture(None);
        let reader = AsyncCetraReader::open(async_file(&fx, true), None)
            .await
            .unwrap();
        let cancel: Arc<dyn CancelFlag> = Arc::new(AtomicCancelFlag::default());
        let mut budget = FixedMemoryBudget::new(1024);
        assert_send(reader.scan_with_hooks(
            ScanRequest::default(),
            Some(&cancel),
            Some(&mut budget),
        ));
        assert_send(reader.take_rows_with_hooks(
            &[0],
            ScanRequest::default(),
            Some(&cancel),
            Some(&mut budget),
        ));
    }

    /// Packs `None`: rows whose payloads are inline need no pack, and rows with external chunks
    /// fail with `MissingPack`. Results match `CetraReader` with no resolver.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn packs_none_serves_inline_rows_and_fails_only_on_external_rows() {
        let fx = fixture_with(Some(PACK_ID), true);
        let reader = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let sync = Arc::new(
            CetraReader::open(Arc::new(crate::SliceReader::new(fx.bytes.clone())), None).unwrap(),
        );
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };

        // Inline rows (every 16th row, input under the 256-byte threshold) need no pack.
        let inline_ids = [0u64, 16, 32, 48];
        let expected = rows(
            &sync
                .take_rows(&inline_ids, Some(&[0usize, 4][..]), 1)
                .unwrap(),
        );
        assert_eq!(expected.len(), 4);
        assert_eq!(
            rows(&reader.take_rows(&inline_ids, req.clone()).await.unwrap()),
            expected
        );

        // An external row needs the pack, so it fails when no resolver is configured.
        assert!(matches!(
            reader.take_rows(&[1], req.clone()).await.unwrap_err(),
            FormatError::MissingPack { .. }
        ));
        assert!(sync.take_rows(&[1], Some(&[0usize, 4][..]), 1).is_err());

        // A substring that matches only inline values gives the same result as the reference.
        let inline_only = ScanRequest {
            projection: Some(vec![0, 4]),
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"in_000".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        };
        match (
            reader.scan(inline_only.clone()).await,
            sync.scan(&inline_only),
        ) {
            (Ok(got), Ok(want)) => assert_eq!(rows(&got), rows(&want)),
            (Err(got), Err(want)) => {
                assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want));
            }
            (got, want) => panic!("async and sync disagree: {got:?} vs {want:?}"),
        }
    }

    /// Fails the first `open_pack` call once, with a non-`MissingPack` error.
    #[cfg(feature = "write")]
    struct FlakyPacks {
        inner: AsyncInMemoryPackResolver,
        fail_next: AtomicBool,
    }

    #[cfg(feature = "write")]
    impl AsyncPackResolver for FlakyPacks {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Box::pin(std::future::ready(Err(FormatError::Corrupt {
                    reason: "injected prefetch failure",
                })));
            }
            self.inner.open_pack(pack_id, relative_path)
        }
    }

    /// A remote scan with an eligible substring query prefetches its pack. The injected failure
    /// is the first pack open, which must be that prefetch (a failing `NeedPackOpen` would fail
    /// the scan). The scan must still return the reference rows.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn failed_prefetch_open_does_not_change_a_full_scan() {
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let packs = Arc::new(FlakyPacks {
            inner,
            fail_next: AtomicBool::new(true),
        });
        // A tiny tail hint keeps the body out of the retained tail, so the scan must read
        // `.cetra` ranges, and the first of them carries the prefetch.
        let reader = AsyncCetraReader::open_with_tail_hint(
            async_file(&fx, true),
            Some(Arc::clone(&packs) as Arc<dyn AsyncPackResolver>),
            Some(1),
        )
        .await
        .unwrap();
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            id_lookups: vec![IdLookup {
                column: "trace_id".to_owned(),
                values: [15u64, 30, 45]
                    .iter()
                    .map(|i| {
                        let mut id = [0u8; 16];
                        id[..8].copy_from_slice(&i.to_be_bytes());
                        id.to_vec()
                    })
                    .collect(),
            }],
            ..ScanRequest::default()
        };
        let got = reader.scan(req.clone()).await.unwrap();
        assert!(
            !packs.fail_next.load(Ordering::SeqCst),
            "the injected failure was never reached"
        );
        let want = sync_reader(&fx).scan(&req).unwrap();
        assert!(!want.is_empty());
        assert_eq!(rows(&got), rows(&want));
    }

    /// Serves reads from `inner`, and never completes the read whose index is `stall_at` or later,
    /// so a driver stops in the middle of a call and can be dropped there.
    #[cfg(feature = "write")]
    struct StallingReader {
        inner: AsyncSliceReader,
        reads: AtomicUsize,
        stall_at: usize,
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for StallingReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            if self.reads.fetch_add(1, Ordering::SeqCst) >= self.stall_at {
                return Box::pin(std::future::pending::<Result<Bytes, FormatError>>());
            }
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    /// Polls `fut` once and returns `Some` when it completes. The in-memory readers never yield,
    /// so a call that is not done by then is stalled, and it is dropped here.
    #[cfg(feature = "write")]
    async fn complete_or_drop<F: Future>(fut: F) -> Option<F::Output> {
        let mut fut = std::pin::pin!(fut);
        std::future::poll_fn(move |cx| match fut.as_mut().poll(cx) {
            Poll::Ready(out) => Poll::Ready(Some(out)),
            Poll::Pending => Poll::Ready(None),
        })
        .await
    }

    /// Reports cancellation from its `after`-th poll on, so a call can be cancelled partway through.
    #[cfg(feature = "write")]
    struct CancelAfter {
        polls: AtomicUsize,
        after: usize,
    }

    #[cfg(feature = "write")]
    impl CancelFlag for CancelAfter {
        fn is_cancelled(&self) -> bool {
            self.polls.fetch_add(1, Ordering::SeqCst) >= self.after
        }
    }

    /// A [`FixedMemoryBudget`] that also remembers the largest size it reached, so a test can tell
    /// whether a call had reserved anything before it failed or was dropped.
    #[cfg(feature = "write")]
    struct PeakBudget {
        inner: FixedMemoryBudget,
        peak: usize,
    }

    #[cfg(feature = "write")]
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

    #[cfg(feature = "write")]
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

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn dropped_scan_and_take_calls_roll_their_budget_back() {
        let fx = fixture(None);
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };

        // Reads spent by `open`, then by the first batch of a plain scan.
        let probe = async_file(&fx, false);
        let probe_reader = AsyncCetraReader::open(probe.clone(), None).await.unwrap();
        let opened = probe.reads.load(Ordering::SeqCst);
        let mut stream = probe_reader.scan_stream(req.clone()).unwrap();
        let mut probe_budget = FixedMemoryBudget::new(usize::MAX / 2);
        assert!(
            stream
                .next_batch(None, Some(&mut probe_budget))
                .await
                .unwrap()
                .is_some()
        );
        assert!(probe_budget.size() > 0, "the first batch reserves memory");
        let first_batch_reads = probe.reads.load(Ordering::SeqCst) - opened;

        // A scan dropped after its first batch rolls back the batch's reservation, and keeps the
        // reservation the caller held before the call.
        let stalling = Arc::new(StallingReader {
            inner: AsyncSliceReader::new(fx.bytes.clone()),
            reads: AtomicUsize::new(0),
            stall_at: opened + first_batch_reads,
        });
        let reader = AsyncCetraReader::open(stalling.clone(), None)
            .await
            .unwrap();
        let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
        budget.try_grow(7).unwrap();
        assert!(
            complete_or_drop(reader.scan_with_hooks(req.clone(), None, Some(&mut budget)))
                .await
                .is_none()
        );
        assert_eq!(budget.size(), 7);

        // A take dropped mid-flight leaves the caller's reservation alone. Stalling at every read of
        // a complete take checks that at each point. A take reserves only after the reads of its
        // wave (a fixture is one wave; a wave splits at 64 MiB of stored bytes), so these drops see
        // no growth: the cancel sweep below is the one that exercises the rollback after growth.
        let take_ids = [0u64, 17, 150, 299];
        let probe = async_file(&fx, false);
        let probe_reader = AsyncCetraReader::open(probe.clone(), None).await.unwrap();
        let opened = probe.reads.load(Ordering::SeqCst);
        let rows_taken = probe_reader
            .take_rows(&take_ids, req.clone())
            .await
            .unwrap();
        assert_eq!(rows_taken.iter().map(|b| b.num_rows()).sum::<usize>(), 4);
        let take_reads = probe.reads.load(Ordering::SeqCst) - opened;
        assert!(take_reads > 0);

        for stall_at in opened..opened + take_reads {
            let stalling = Arc::new(StallingReader {
                inner: AsyncSliceReader::new(fx.bytes.clone()),
                reads: AtomicUsize::new(0),
                stall_at,
            });
            let reader = AsyncCetraReader::open(stalling, None).await.unwrap();
            let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            assert!(
                complete_or_drop(reader.take_rows_with_hooks(
                    &take_ids,
                    req.clone(),
                    None,
                    Some(&mut budget)
                ))
                .await
                .is_none(),
                "read {stall_at} must stall the take"
            );
            assert_eq!(budget.size(), 7, "a take dropped at read {stall_at} leaks");
        }
    }

    /// A take cancelled after one of its row groups reserved memory rolls the reservation back.
    /// Cancellation is polled once per row group inside a wave, after the earlier row groups have
    /// reserved, so cancelling after the `n`th poll for each `n` in turn reaches that state.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn take_cancelled_after_a_row_group_reserved_rolls_its_budget_back() {
        let fx = fixture(None);
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };
        let take_ids = [0u64, 17, 150, 299];
        let reader = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();

        let mut grew_before_a_cancel = false;
        for after in 0..256 {
            let cancel: Arc<dyn CancelFlag> = Arc::new(CancelAfter {
                polls: AtomicUsize::new(0),
                after,
            });
            let mut budget = PeakBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            let outcome = reader
                .take_rows_with_hooks(&take_ids, req.clone(), Some(&cancel), Some(&mut budget))
                .await;
            match outcome {
                Ok(_) => {
                    assert!(
                        budget.size() > 7,
                        "a completed take keeps its batches' reservation"
                    );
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
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn dropped_top_k_step_rolls_back_to_the_size_before_the_step() {
        let fx = fixture(None);
        let topk = ScanRequest {
            projection: Some(vec![0, 4]),
            top_k: Some(TopKSpec {
                col_idx: 0,
                descending: true,
                limit: 7,
            }),
            ..ScanRequest::default()
        };

        // Count the reads of `open` and of the whole top-k step.
        let probe = async_file(&fx, false);
        let probe_reader = AsyncCetraReader::open(probe.clone(), None).await.unwrap();
        let opened = probe.reads.load(Ordering::SeqCst);
        let mut stream = probe_reader.scan_stream(topk.clone()).unwrap();
        let mut probe_budget = FixedMemoryBudget::new(usize::MAX / 2);
        assert!(
            stream
                .next_batch_with_row_ids(None, Some(&mut probe_budget))
                .await
                .unwrap()
                .is_some()
        );
        let total = probe.reads.load(Ordering::SeqCst);
        assert!(total > opened + 1, "the top-k step must read");

        // Stall the step at each of its reads in turn. Dropping it there, whether or not the
        // budget had grown, leaves the caller's reservation as it was.
        for stall_at in opened..total {
            let stalling = Arc::new(StallingReader {
                inner: AsyncSliceReader::new(fx.bytes.clone()),
                reads: AtomicUsize::new(0),
                stall_at,
            });
            let reader = AsyncCetraReader::open(stalling, None).await.unwrap();
            let mut stream = reader.scan_stream(topk.clone()).unwrap();
            let mut budget = FixedMemoryBudget::new(usize::MAX / 2);
            budget.try_grow(7).unwrap();
            assert!(
                complete_or_drop(stream.next_batch_with_row_ids(None, Some(&mut budget)))
                    .await
                    .is_none(),
                "read {stall_at} must stall the step"
            );
            assert_eq!(budget.size(), 7, "a step dropped at read {stall_at} leaks");
        }
    }

    /// A top-k step dropped before it reserved anything leaves the stream usable: the budget does
    /// not move, and the same stream resumes with the batch a fresh stream yields first.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn dropped_top_k_step_that_reserved_nothing_leaves_the_top_k_stream_usable() {
        let fx = fixture(None);
        let topk = ScanRequest {
            projection: Some(vec![0, 4]),
            top_k: Some(TopKSpec {
                col_idx: 0,
                descending: true,
                limit: 7,
            }),
            ..ScanRequest::default()
        };
        let plain = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let (expected, expected_ids) = plain
            .scan_stream(topk.clone())
            .unwrap()
            .next_batch_with_row_ids(None, None)
            .await
            .unwrap()
            .unwrap();

        let switch = Arc::new(SwitchReader {
            inner: AsyncSliceReader::new(fx.bytes.clone()),
            stalled: AtomicBool::new(false),
        });
        let reader = AsyncCetraReader::open(switch.clone(), None).await.unwrap();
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
            .expect("the resumed top-k stream yields its first batch");
        assert_eq!(
            rows(std::slice::from_ref(&batch)),
            rows(std::slice::from_ref(&expected))
        );
        assert_eq!(row_ids, expected_ids);
        assert!(budget.size() > 7);
    }

    /// The futures of the cetra-level calls stay `Send` on native, so a caller can spawn them.
    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn cetra_async_call_futures_are_send() {
        let fx = fixture(None);
        let reader = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let mut budget = FixedMemoryBudget::new(usize::MAX);

        assert_send(reader.scan_with_hooks(ScanRequest::default(), None, Some(&mut budget)));
        assert_send(reader.take_rows_with_hooks(
            &[0],
            ScanRequest::default(),
            None,
            Some(&mut budget),
        ));
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        assert_send(stream.next_batch_with_row_ids(None, Some(&mut budget)));
    }

    /// Serves reads from `inner` while `stalled` is `false`. While it is `true`, every read stays
    /// pending, so a driver can be dropped there and resumed later after the flag is cleared.
    #[cfg(feature = "write")]
    struct SwitchReader {
        inner: AsyncSliceReader,
        stalled: AtomicBool,
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for SwitchReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            if self.stalled.load(Ordering::SeqCst) {
                return Box::pin(std::future::pending::<Result<Bytes, FormatError>>());
            }
            self.inner.read_range(range)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    /// A stream step dropped before it reserved anything must not poison the stream: the budget
    /// is unchanged, and the same stream resumes with the batch it would have yielded.
    #[cfg(feature = "write")]
    #[tokio::test]
    async fn dropped_scan_step_that_reserved_nothing_leaves_the_stream_usable() {
        let fx = fixture(None);
        let req = ScanRequest {
            projection: Some(vec![0, 4]),
            ..ScanRequest::default()
        };
        let plain = AsyncCetraReader::open(async_file(&fx, false), None)
            .await
            .unwrap();
        let expected = plain
            .scan_stream(req.clone())
            .unwrap()
            .next_batch(None, None)
            .await
            .unwrap()
            .unwrap();

        let switch = Arc::new(SwitchReader {
            inner: AsyncSliceReader::new(fx.bytes.clone()),
            stalled: AtomicBool::new(false),
        });
        let reader = AsyncCetraReader::open(switch.clone(), None).await.unwrap();
        let mut stream = reader.scan_stream(req).unwrap();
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
        assert_eq!(
            rows(std::slice::from_ref(&batch)),
            rows(std::slice::from_ref(&expected))
        );
        assert!(budget.size() > 7);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn shared_async_pack_cache_opens_external_pack_once_across_readers() {
        use crate::writer::test_spans_write_options;
        use crate::{
            CetraWriter, ChunkPackBuilder, DecodedColumn, DecodedFlat, DecodedFlatColumn,
            FormatField, FormatSchema, PackWriteOptions, PhysicalType, TimeUnit, Utf8Buffer,
            WriteProfile,
        };
        use std::io::Cursor;

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("input", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let make_batch = |offset: usize, count: usize| {
            let starts: Vec<i64> = (0..count)
                .map(|i| 10_000 + (offset + i) as i64 * 100)
                .collect();
            let filler = "p".repeat(2_000);
            let inputs: Vec<String> = (0..count)
                .map(|i| format!("row_{}_{filler}", offset + i))
                .collect();
            DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                count,
            )
            .unwrap()
        };

        let mut pb = ChunkPackBuilder::new_streaming(
            PACK_ID,
            PackWriteOptions {
                target_frame_raw_bytes: 32 * 1024,
                ..PackWriteOptions::default()
            },
            Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0];
        opts.row_group_size = 64;
        opts.mini_block_size = 32;
        opts.pack_id = Some(PACK_ID);

        let mut file1 = Vec::new();
        {
            let mut w1 = CetraWriter::new(
                Cursor::new(&mut file1),
                Arc::clone(&schema),
                opts.clone(),
                Some(&mut pb),
            )
            .unwrap();
            w1.write_batch(&make_batch(0, 60)).unwrap();
            w1.finish().unwrap();
        }
        let mut file2 = Vec::new();
        {
            let mut w2 = CetraWriter::new(
                Cursor::new(&mut file2),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w2.write_batch(&make_batch(60, 60)).unwrap();
            w2.finish().unwrap();
        }
        let (pack_cursor, _) = pb.finish_into_inner().unwrap();
        let pack_bytes = pack_cursor.into_inner();

        let mut inner_packs = AsyncInMemoryPackResolver::new();
        inner_packs.insert_bytes(PACK_ID, pack_bytes);
        let counting_packs = Arc::new(CountingPacks {
            inner: inner_packs,
            opens: AtomicUsize::new(0),
        });
        let packs_dyn: Arc<dyn AsyncPackResolver> = counting_packs.clone();

        let pack_cache = Arc::new(AsyncPackCache::new());
        assert!(pack_cache.is_empty());
        assert_eq!(pack_cache.len(), 0);

        let r1 = AsyncCetraReader::open_with_pack_cache(
            Arc::new(AsyncSliceReader::new(file1).with_remote_hint(true)),
            Some(Arc::clone(&packs_dyn)),
            None,
            Arc::clone(&pack_cache),
        )
        .await
        .unwrap();
        let r2 = AsyncCetraReader::open_with_pack_cache(
            Arc::new(AsyncSliceReader::new(file2).with_remote_hint(true)),
            Some(packs_dyn),
            None,
            Arc::clone(&pack_cache),
        )
        .await
        .unwrap();

        let req = ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        };
        let b1 = r1.scan(req.clone()).await.unwrap();
        assert_eq!(rows(&b1).len(), 60);
        assert_eq!(counting_packs.opens.load(Ordering::SeqCst), 1);
        assert_eq!(pack_cache.len(), 1);
        assert!(!pack_cache.is_empty());

        let b2 = r2.scan(req).await.unwrap();
        assert_eq!(rows(&b2).len(), 60);
        assert_eq!(
            counting_packs.opens.load(Ordering::SeqCst),
            1,
            "second reader must reuse the shared AsyncPackCache"
        );
        assert_eq!(pack_cache.len(), 1);

        let debug = format!("{pack_cache:?}");
        assert!(debug.contains("cached_packs_len: 1"));
        assert!(!debug.contains("row_"));

        pack_cache.clear();
        assert!(pack_cache.is_empty());
    }

    #[cfg(feature = "write")]
    struct ConcurrentPackResolver {
        inner: AsyncInMemoryPackResolver,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
        yields: usize,
    }

    #[cfg(feature = "write")]
    impl AsyncPackResolver for ConcurrentPackResolver {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            Box::pin(async move {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
                let res = async {
                    YieldN(self.yields).await;
                    self.inner.open_pack(pack_id, relative_path).await
                }
                .await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                res
            })
        }
    }

    #[cfg(feature = "write")]
    struct ConcurrentRangeReader {
        inner: AsyncSliceReader,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
        yields: usize,
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for ConcurrentRangeReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            self.inner.read_range(range)
        }

        fn read_ranges<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
        ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
            Box::pin(async move {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
                let res = async {
                    YieldN(self.yields).await;
                    self.inner.read_ranges(ranges).await
                }
                .await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                res
            })
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn multi_pack_open_runs_concurrently_and_respects_concurrency_bound() {
        let pack_ids = [[0x10; 16], [0x11; 16], [0x12; 16], [0x13; 16]];
        let mut inner = AsyncInMemoryPackResolver::new();
        let mut requests = Vec::with_capacity(pack_ids.len());
        for (i, &pack_id) in pack_ids.iter().enumerate() {
            let fx = fixture(Some(pack_id));
            inner.insert_bytes(pack_id, fx.pack.unwrap().1);
            requests.push(PackOpenRequest {
                pack_id,
                relative_path: format!("pack_{i}.ctpk"),
            });
        }
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let resolver: Arc<dyn AsyncPackResolver> = Arc::new(ConcurrentPackResolver {
            inner,
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak_in_flight),
            yields: 1,
        });
        let reader = AsyncSliceReader::new(Bytes::new());
        let cache = Arc::new(AsyncPackCache::new());
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let step = ScanStep::NeedPackOpen { packs: requests };
        let fulfilled = fulfill(
            &reader,
            Some(&resolver),
            &cache,
            None,
            &mut pending,
            false,
            &mut lookahead,
            None,
            step,
        )
        .await
        .unwrap();
        let Fulfilled::PackOpens(opened) = fulfilled else {
            panic!("expected Fulfilled::PackOpens");
        };
        assert_eq!(opened.len(), pack_ids.len());
        for (i, (got_id, got_toc)) in opened.iter().enumerate() {
            assert_eq!(*got_id, pack_ids[i]);
            let toc = got_toc.as_ref().expect("pack must open");
            assert_eq!(toc.toc.postscript.pack_id, pack_ids[i]);
        }
        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(peak >= 2, "expected concurrent pack opens, got peak={peak}");
        assert!(
            peak <= DEFAULT_ASYNC_IO_CONCURRENCY,
            "peak={peak} exceeded DEFAULT_ASYNC_IO_CONCURRENCY={DEFAULT_ASYNC_IO_CONCURRENCY}"
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);

        // Also verify `run_bounded_concurrent` enforces `max_concurrency` strictly.
        let bounded_in_flight = Arc::new(AtomicUsize::new(0));
        let bounded_peak = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..5usize)
            .map(|idx| {
                let in_flight = Arc::clone(&bounded_in_flight);
                let peak = Arc::clone(&bounded_peak);
                move || -> BoxFuture<'_, Result<usize, FormatError>> {
                    Box::pin(async move {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        YieldN(1).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        Ok(idx)
                    })
                }
            })
            .collect();
        let out = run_bounded_concurrent(tasks, 2, None).await.unwrap();
        assert_eq!(out, vec![0, 1, 2, 3, 4]);
        assert_eq!(bounded_peak.load(Ordering::SeqCst), 2);
        assert_eq!(bounded_in_flight.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn multi_pack_open_missing_pack_does_not_abort_siblings() {
        let p0 = [0x20; 16];
        let p1 = [0x21; 16];
        let p2 = [0x22; 16];
        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert_bytes(p0, fixture(Some(p0)).pack.unwrap().1);
        packs.insert_bytes(p2, fixture(Some(p2)).pack.unwrap().1);

        let reqs = vec![
            PackOpenRequest {
                pack_id: p0,
                relative_path: "p0.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: p1,
                relative_path: "p1_missing.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: p2,
                relative_path: "p2.ctpk".to_owned(),
            },
        ];
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let cache = AsyncPackCache::new();
        let mut pending = PendingPrefetches::default();
        let opened = open_packs_async(&reqs, Some(&packs), &cache, None, &mut pending, None)
            .await
            .unwrap();
        assert_eq!(opened.len(), 3);
        assert_eq!(opened[0].0, p0);
        assert!(opened[0].1.is_some());
        assert_eq!(opened[1].0, p1);
        assert!(opened[1].1.is_none());
        assert_eq!(opened[2].0, p2);
        assert!(opened[2].1.is_some());
        assert!(is_cached(&cache, p0));
        assert!(!is_cached(&cache, p1));
        assert!(is_cached(&cache, p2));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn multi_target_range_fetch_runs_concurrently_across_packs() {
        let p0 = [0x30; 16];
        let p1 = [0x31; 16];
        let fx0 = fixture(Some(p0));
        let fx1 = fixture(Some(p1));
        let p0_bytes = fx0.pack.unwrap().1;
        let p1_bytes = fx1.pack.unwrap().1;

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let cetra_reader = ConcurrentRangeReader {
            inner: AsyncSliceReader::new(fx0.bytes.clone()),
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak_in_flight),
            yields: 1,
        };
        let mut packs = AsyncInMemoryPackResolver::new();
        packs.insert(
            p0,
            Arc::new(ConcurrentRangeReader {
                inner: AsyncSliceReader::new(p0_bytes.clone()),
                in_flight: Arc::clone(&in_flight),
                peak_in_flight: Arc::clone(&peak_in_flight),
                yields: 1,
            }),
        );
        packs.insert(
            p1,
            Arc::new(ConcurrentRangeReader {
                inner: AsyncSliceReader::new(p1_bytes.clone()),
                in_flight: Arc::clone(&in_flight),
                peak_in_flight: Arc::clone(&peak_in_flight),
                yields: 1,
            }),
        );

        let packs: Arc<dyn AsyncPackResolver> = Arc::new(packs);
        let cache = Arc::new(AsyncPackCache::new());
        let mut pending = PendingPrefetches::default();
        let open_reqs = vec![
            PackOpenRequest {
                pack_id: p0,
                relative_path: "p0.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: p1,
                relative_path: "p1.ctpk".to_owned(),
            },
        ];
        open_packs_async(&open_reqs, Some(&packs), &cache, None, &mut pending, None)
            .await
            .unwrap();
        peak_in_flight.store(0, Ordering::SeqCst);

        let reqs = vec![
            TargetRangeRequest {
                target: IoTarget::Cetra,
                ranges: vec![0..8, 16..24],
            },
            TargetRangeRequest {
                target: IoTarget::Pack(p0),
                ranges: std::slice::from_ref(&(0..12)).to_vec(),
            },
            TargetRangeRequest {
                target: IoTarget::Pack(p1),
                ranges: std::slice::from_ref(&(4..20)).to_vec(),
            },
        ];
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &cetra_reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            Vec::new(),
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();

        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            peak >= 2,
            "expected concurrent target reads, got peak={peak}"
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0].0, IoTarget::Cetra);
        assert_eq!(&responses[0].1[0][..], &fx0.bytes[0..8]);
        assert_eq!(&responses[0].1[1][..], &fx0.bytes[16..24]);
        assert_eq!(responses[1].0, IoTarget::Pack(p0));
        assert_eq!(&responses[1].1[0][..], &p0_bytes[0..12]);
        assert_eq!(responses[2].0, IoTarget::Pack(p1));
        assert_eq!(&responses[2].1[0][..], &p1_bytes[4..20]);
    }

    #[tokio::test]
    async fn run_bounded_concurrent_respects_cancel_flag_mid_flight() {
        struct PendingTrackedFuture {
            polls: Arc<AtomicUsize>,
            dropped: Arc<AtomicUsize>,
        }

        impl Future for PendingTrackedFuture {
            type Output = Result<(), FormatError>;

            fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
                self.polls.fetch_add(1, Ordering::SeqCst);
                Poll::Pending
            }
        }

        impl Drop for PendingTrackedFuture {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }

        let flag = Arc::new(AtomicCancelFlag::default());
        let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let polls = Arc::clone(&polls);
                let dropped = Arc::clone(&dropped);
                move || -> BoxFuture<'_, Result<(), FormatError>> {
                    Box::pin(PendingTrackedFuture { polls, dropped })
                }
            })
            .collect();

        let mut fut = std::pin::pin!(run_bounded_concurrent(tasks, 2, Some(&dyn_flag)));
        let res = std::future::poll_fn(|cx| {
            assert!(fut.as_mut().poll(cx).is_pending());
            assert_eq!(polls.load(Ordering::SeqCst), 2);
            assert_eq!(dropped.load(Ordering::SeqCst), 0);

            flag.cancel();
            Poll::Ready(fut.as_mut().poll(cx))
        })
        .await;

        assert!(matches!(res, Poll::Ready(Err(FormatError::Cancelled))));
        assert_eq!(
            polls.load(Ordering::SeqCst),
            2,
            "remaining active futures must not be polled after cancel"
        );
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            2,
            "active futures must be dropped immediately on cancel"
        );
    }

    #[cfg(feature = "write")]
    struct PendingGate {
        released: AtomicBool,
        waker: Mutex<Option<Waker>>,
    }

    #[cfg(feature = "write")]
    impl PendingGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                released: AtomicBool::new(false),
                waker: Mutex::new(None),
            })
        }

        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
            if let Some(waker) = self.waker.lock().unwrap_or_else(|p| p.into_inner()).take() {
                waker.wake();
            }
        }

        async fn wait(&self) {
            std::future::poll_fn(|cx| {
                if self.released.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    *self.waker.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(cx.waker().clone());
                    if self.released.load(Ordering::SeqCst) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }
            })
            .await;
        }
    }

    #[cfg(feature = "write")]
    struct GatedPackResolver {
        inner: AsyncInMemoryPackResolver,
        gate: Arc<PendingGate>,
        open_pack_calls: AtomicUsize,
        fail_first_attempt: bool,
    }

    #[cfg(feature = "write")]
    impl AsyncPackResolver for GatedPackResolver {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            let attempt = self.open_pack_calls.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                if attempt == 1 || !self.fail_first_attempt {
                    self.gate.wait().await;
                }
                if self.fail_first_attempt && attempt == 1 {
                    return Err(FormatError::Store {
                        reason: "transient speculative pack open error",
                    });
                }
                self.inner.open_pack(pack_id, relative_path).await
            })
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn slow_speculative_prefetch_does_not_block_range_read_return() {
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(GatedPackResolver {
            inner,
            gate,
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let reader = AsyncSliceReader::new(fx.bytes.clone());
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(0..4)).to_vec(),
        }];
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let fut = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: PACK_ID,
                relative_path: "x.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        );
        #[cfg(not(target_arch = "wasm32"))]
        assert_send(fut);

        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let responses = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![PackOpenRequest {
                pack_id: PACK_ID,
                relative_path: "x.ctpk".to_owned(),
            }],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(&responses[0].1[0][..], &fx.bytes[0..4]);
        assert_eq!(pending.in_flight.len(), 1);
        assert!(cache.is_empty());
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn need_pack_open_adopts_in_flight_prefetch_without_duplicate_open() {
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let reader = AsyncSliceReader::new(fx.bytes.clone());
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(0..4)).to_vec(),
        }];
        let pack_req = PackOpenRequest {
            pack_id: PACK_ID,
            relative_path: "x.ctpk".to_owned(),
        };
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let _ = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![pack_req.clone()],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pending.in_flight.len(), 1);
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);

        let open_reqs = [pack_req];
        let mut open_fut = std::pin::pin!(open_packs_async(
            &open_reqs,
            Some(&packs),
            &cache,
            None,
            &mut pending,
            None,
        ));
        let mut released = false;
        let opened = std::future::poll_fn(|cx| match open_fut.as_mut().poll(cx) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => {
                if !released {
                    released = true;
                    gate.release();
                }
                Poll::Pending
            }
        })
        .await
        .unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].0, PACK_ID);
        assert!(opened[0].1.is_some());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);
        assert!(is_cached(&cache, PACK_ID));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn multi_pack_open_adopts_in_flight_prefetch_and_opens_fresh_without_duplicate_open() {
        let p0 = [0x41u8; 16];
        let p1 = [0x42u8; 16];
        let fx0 = fixture(Some(p0));
        let fx1 = fixture(Some(p1));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(p0, fx0.pack.as_ref().unwrap().1.clone());
        inner.insert_bytes(p1, fx1.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let reader = AsyncSliceReader::new(fx0.bytes.clone());
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(0..4)).to_vec(),
        }];
        let req_p0 = PackOpenRequest {
            pack_id: p0,
            relative_path: "p0.ctpk".to_owned(),
        };
        let req_p1 = PackOpenRequest {
            pack_id: p1,
            relative_path: "p1.ctpk".to_owned(),
        };
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let _ = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![req_p0.clone()],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pending.in_flight.len(), 1);
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);

        let open_reqs = [req_p0, req_p1];
        let opened = {
            let mut open_fut = std::pin::pin!(open_packs_async(
                &open_reqs,
                Some(&packs),
                &cache,
                None,
                &mut pending,
                None,
            ));
            let mut released = false;
            std::future::poll_fn(|cx| match open_fut.as_mut().poll(cx) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending => {
                    if !released {
                        released = true;
                        gate.release();
                    }
                    Poll::Pending
                }
            })
            .await
            .unwrap()
        };
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].0, p0);
        assert!(opened[0].1.is_some());
        assert_eq!(opened[1].0, p1);
        assert!(opened[1].1.is_some());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 2);
        assert!(is_cached(&cache, p0));
        assert!(is_cached(&cache, p1));
        assert!(pending.in_flight.is_empty());
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn adopted_prefetch_failure_falls_back_cleanly_to_fresh_open() {
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: true,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let reader = AsyncSliceReader::new(fx.bytes.clone());
        let cache = Arc::new(AsyncPackCache::new());
        let reqs = [TargetRangeRequest {
            target: IoTarget::Cetra,
            ranges: std::slice::from_ref(&(0..4)).to_vec(),
        }];
        let pack_req = PackOpenRequest {
            pack_id: PACK_ID,
            relative_path: "x.ctpk".to_owned(),
        };
        let mut pending = PendingPrefetches::default();
        let mut lookahead = None;
        let _ = fetch_ranges_and_prefetch(
            &reader,
            Some(&packs),
            &cache,
            None,
            &reqs,
            vec![pack_req.clone()],
            &mut pending,
            &mut lookahead,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pending.in_flight.len(), 1);
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);

        let open_reqs = [pack_req];
        let mut open_fut = std::pin::pin!(open_packs_async(
            &open_reqs,
            Some(&packs),
            &cache,
            None,
            &mut pending,
            None,
        ));
        let mut released = false;
        let opened = std::future::poll_fn(|cx| match open_fut.as_mut().poll(cx) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => {
                if !released {
                    released = true;
                    gate.release();
                }
                Poll::Pending
            }
        })
        .await
        .unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].0, PACK_ID);
        assert!(opened[0].1.is_some());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 2);
        assert!(is_cached(&cache, PACK_ID));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn adopted_prefetch_respects_cancel_flag_without_retrying() {
        for fail_first_attempt in [false, true] {
            let fx = fixture(Some(PACK_ID));
            let mut inner = AsyncInMemoryPackResolver::new();
            inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
            let gate = PendingGate::new();
            let resolver = Arc::new(GatedPackResolver {
                inner,
                gate: Arc::clone(&gate),
                open_pack_calls: AtomicUsize::new(0),
                fail_first_attempt,
            });
            let packs: Arc<dyn AsyncPackResolver> =
                Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
            let reader = AsyncSliceReader::new(fx.bytes.clone());
            let cache = Arc::new(AsyncPackCache::new());
            let reqs = [TargetRangeRequest {
                target: IoTarget::Cetra,
                ranges: std::slice::from_ref(&(0..4)).to_vec(),
            }];
            let pack_req = PackOpenRequest {
                pack_id: PACK_ID,
                relative_path: "x.ctpk".to_owned(),
            };
            let mut pending = PendingPrefetches::default();
            let mut lookahead = None;
            let _ = fetch_ranges_and_prefetch(
                &reader,
                Some(&packs),
                &cache,
                None,
                &reqs,
                vec![pack_req.clone()],
                &mut pending,
                &mut lookahead,
                None,
            )
            .await
            .unwrap();
            assert_eq!(pending.in_flight.len(), 1);

            let flag = Arc::new(AtomicCancelFlag::default());
            let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
            let open_reqs = [pack_req];
            let mut open_fut = std::pin::pin!(open_packs_async(
                &open_reqs,
                Some(&packs),
                &cache,
                None,
                &mut pending,
                Some(&dyn_flag),
            ));
            let mut cancelled = false;
            let err = std::future::poll_fn(|cx| match open_fut.as_mut().poll(cx) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending => {
                    if !cancelled {
                        cancelled = true;
                        flag.cancel();
                        gate.release();
                    }
                    Poll::Pending
                }
            })
            .await
            .unwrap_err();
            assert!(matches!(err, FormatError::Cancelled));
            assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);
            assert!(cache.is_empty());
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn zero_row_scan_or_cancel_drops_stalling_prefetch_immediately() {
        // 1. 0-row Point scan: speculative pack open stalls forever, `.cetra` finishes with 0 rows
        //    and returns `Ok(None)` immediately, dropping the stalling prefetch.
        let fx = fixture_no_bloom(PACK_ID);
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate,
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let reader =
            AsyncCetraReader::open_with_tail_hint(async_file(&fx, true), Some(packs), Some(64))
                .await
                .unwrap();
        let mut missing_trace_id = [0u8; 16];
        missing_trace_id[8] = 1;
        let req = ScanRequest {
            projection: None,
            id_lookups: vec![IdLookup {
                column: "trace_id".to_owned(),
                values: vec![missing_trace_id.to_vec()],
            }],
            ..ScanRequest::default()
        };
        let mut stream = reader.scan_stream(req).unwrap();
        assert!(stream.next_batch(None, None).await.unwrap().is_none());
        assert!(stream.pending_prefetches.in_flight.is_empty());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);

        // 2. CancelFlag flips while speculative pack open is pending: cancels immediately and
        //    clears `pending_prefetches`.
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate,
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let reader =
            AsyncCetraReader::open_with_tail_hint(async_file(&fx, true), Some(packs), Some(64))
                .await
                .unwrap();
        let mut stream = reader.scan_stream(ScanRequest::default()).unwrap();
        let flag = Arc::new(AtomicCancelFlag::default());
        let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
        let err = {
            let mut next_fut = std::pin::pin!(stream.next_batch(Some(&dyn_flag), None));
            let mut cancelled = false;
            std::future::poll_fn(|cx| match next_fut.as_mut().poll(cx) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending => {
                    if !cancelled {
                        cancelled = true;
                        flag.cancel();
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending
                }
            })
            .await
            .unwrap_err()
        };
        assert!(matches!(err, FormatError::Cancelled));
        assert!(stream.pending_prefetches.in_flight.is_empty());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "write")]
    struct LookaheadTestReader {
        inner: AsyncSliceReader,
        recording: AtomicBool,
        calls: AtomicUsize,
        recorded_batches: Mutex<Vec<Vec<Range<u64>>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        fail_on_call: Option<usize>,
        gate_on_call: Option<(usize, Arc<PendingGate>)>,
    }

    #[cfg(feature = "write")]
    impl LookaheadTestReader {
        fn new(bytes: Vec<u8>, events: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                inner: AsyncSliceReader::new(bytes).with_remote_hint(true),
                recording: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
                recorded_batches: Mutex::new(Vec::new()),
                events,
                fail_on_call: None,
                gate_on_call: None,
            }
        }

        fn start_recording(&self) {
            self.recording.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for LookaheadTestReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            self.inner.read_range(range)
        }

        fn read_ranges<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
        ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
            if !self.recording.load(Ordering::SeqCst) {
                return self.inner.read_ranges(ranges);
            }
            let call_idx = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.recorded_batches
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(ranges.to_vec());
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push("cetra_read_ranges");
            let fail_now = self.fail_on_call == Some(call_idx);
            let gate = self
                .gate_on_call
                .as_ref()
                .filter(|(idx, _)| *idx == call_idx)
                .map(|(_, g)| Arc::clone(g));
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.wait().await;
                }
                if fail_now {
                    return Err(FormatError::Store {
                        reason: "transient speculative lookahead error",
                    });
                }
                self.inner.read_ranges(ranges).await
            })
        }

        fn is_remote(&self) -> bool {
            true
        }
    }

    #[cfg(feature = "write")]
    struct EventPackReader {
        inner: Arc<dyn AsyncRangeReader>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    #[cfg(feature = "write")]
    impl AsyncRangeReader for EventPackReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
            self.inner.read_range(range)
        }

        fn read_ranges<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
        ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push("pack_read_ranges");
            self.inner.read_ranges(ranges)
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }
    }

    #[cfg(feature = "write")]
    struct YieldingEventPackResolver {
        inner: AsyncInMemoryPackResolver,
        events: Arc<Mutex<Vec<&'static str>>>,
        open_yields: usize,
    }

    #[cfg(feature = "write")]
    impl AsyncPackResolver for YieldingEventPackResolver {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            let events = Arc::clone(&self.events);
            let open_yields = self.open_yields;
            Box::pin(async move {
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push("pack_open_start");
                YieldN(open_yields).await;
                let inner_reader = self.inner.open_pack(pack_id, relative_path).await?;
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push("pack_open_done");
                Ok(Arc::new(EventPackReader {
                    inner: inner_reader,
                    events,
                }) as Arc<dyn AsyncRangeReader>)
            })
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_scan_stream_lookahead_overlaps_next_wave_with_pack_reads_and_never_duplicates() {
        let fx = multi_wave_filtered_fixture(Some(PACK_ID));
        let events = Arc::new(Mutex::new(Vec::new()));
        let reader_rec = Arc::new(LookaheadTestReader::new(
            fx.bytes.clone(),
            Arc::clone(&events),
        ));
        let mut inner_packs = AsyncInMemoryPackResolver::new();
        inner_packs.insert_bytes(PACK_ID, fx.pack.as_ref().unwrap().1.clone());
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(YieldingEventPackResolver {
            inner: inner_packs,
            events: Arc::clone(&events),
            open_yields: 2,
        });
        let reader = AsyncCetraReader::open_with_tail_hint(
            Arc::clone(&reader_rec) as Arc<dyn AsyncRangeReader>,
            Some(packs),
            Some(64),
        )
        .await
        .unwrap();

        let req = ScanRequest {
            projection: Some(vec![0, 2]),
            predicates: vec![crate::reader::Predicate::new(
                "blob",
                crate::codec::ZonePred::Ge(crate::codec::ZoneValue::Bytes(vec![b'A'; 16])),
            )],
            ..ScanRequest::default()
        };
        let expected = rows(&sync_reader(&fx).scan(&req).unwrap());

        reader_rec.start_recording();
        let mut stream = reader.scan_stream(req).unwrap();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut probe_stream = reader.scan_stream(ScanRequest::default()).unwrap();
            assert_send(probe_stream.next_batch(None, None));
        }

        let mut got_batches = Vec::new();
        while let Some(batch) = stream.next_batch(None, None).await.unwrap() {
            got_batches.push(batch);
        }
        assert_eq!(rows(&got_batches), expected);

        let recorded = reader_rec
            .recorded_batches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert_eq!(
            recorded.len(),
            2,
            "expected exactly 2 `.cetra` read_ranges waves (0 duplicate reads): {recorded:?}"
        );
        assert_ne!(recorded[0], recorded[1]);

        let evs = events.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let wave1_pos = evs
            .iter()
            .enumerate()
            .filter(|(_, e)| **e == "cetra_read_ranges")
            .nth(1)
            .expect("second cetra_read_ranges event")
            .0;
        let first_pack_read = evs
            .iter()
            .position(|e| *e == "pack_read_ranges")
            .expect("pack_read_ranges event");
        assert!(
            wave1_pos < first_pack_read,
            "expected Wave 1 lookahead to start while Wave 0 pack open was pending, before Wave 0 pack reads: {evs:?}"
        );
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_scan_stream_lookahead_survives_embedded_pack_cetra_read_in_active_wave() {
        let fx = multi_wave_filtered_fixture(None);
        let events = Arc::new(Mutex::new(Vec::new()));
        let reader_rec = Arc::new(LookaheadTestReader::new(
            fx.bytes.clone(),
            Arc::clone(&events),
        ));
        let reader = AsyncCetraReader::open_with_tail_hint(
            Arc::clone(&reader_rec) as Arc<dyn AsyncRangeReader>,
            None,
            Some(64),
        )
        .await
        .unwrap();

        let req = ScanRequest {
            projection: Some(vec![0, 2]),
            predicates: vec![crate::reader::Predicate::new(
                "blob",
                crate::codec::ZonePred::Ge(crate::codec::ZoneValue::Bytes(vec![b'A'; 16])),
            )],
            ..ScanRequest::default()
        };
        let expected = rows(&sync_reader(&fx).scan(&req).unwrap());

        reader_rec.start_recording();
        let mut stream = reader.scan_stream(req).unwrap();

        // RG 0 yields Batch 0 -> spawns Wave 1 lookahead.
        let b0 = stream.next_batch(None, None).await.unwrap().unwrap();
        assert!(
            stream.lookahead.is_some(),
            "expected Wave 1 lookahead after Wave 0 Batch 0"
        );
        let calls_after_b0 = reader_rec.calls.load(Ordering::SeqCst);

        // RG 1..4 read their embedded pack frames from `.cetra` while `in_active_wave == true`:
        // Wave 1 lookahead must survive across those embedded-pack `.cetra` reads!
        let b1 = stream.next_batch(None, None).await.unwrap().unwrap();
        assert!(
            reader_rec.calls.load(Ordering::SeqCst) > calls_after_b0,
            "expected embedded pack `.cetra` read during RG 1"
        );
        assert!(
            stream.lookahead.is_some(),
            "Wave 1 lookahead must survive embedded-pack `.cetra` read in active wave"
        );

        let mut got_batches = vec![b0, b1];
        while let Some(batch) = stream.next_batch(None, None).await.unwrap() {
            got_batches.push(batch);
        }
        assert!(stream.lookahead.is_none());
        assert_eq!(rows(&got_batches), expected);

        let recorded = reader_rec
            .recorded_batches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // Wave 1's `.cetra` ranges must appear at most once (0 duplicate reads).
        let unique: std::collections::HashSet<_> = recorded.iter().cloned().collect();
        assert_eq!(
            unique.len(),
            recorded.len(),
            "expected zero duplicate `.cetra` reads across embedded pack active wave: {recorded:?}"
        );
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_scan_stream_lookahead_speculative_error_falls_back_cleanly() {
        let fx = multi_wave_filtered_fixture(None);
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut rec = LookaheadTestReader::new(fx.bytes.clone(), Arc::clone(&events));
        // Call 1 = Wave 0 `.cetra` read; Call 2 = Wave 1 speculative lookahead (fails);
        // Call 3 = Wave 1 fallback retry via `fetch_ranges_and_prefetch` (succeeds).
        rec.fail_on_call = Some(2);
        let reader_rec = Arc::new(rec);
        let reader = AsyncCetraReader::open_with_tail_hint(
            Arc::clone(&reader_rec) as Arc<dyn AsyncRangeReader>,
            None,
            Some(64),
        )
        .await
        .unwrap();

        let req = ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![crate::reader::Predicate::new(
                "blob",
                crate::codec::ZonePred::Ge(crate::codec::ZoneValue::Bytes(vec![b'A'; 16])),
            )],
            ..ScanRequest::default()
        };
        let expected = rows(&sync_reader(&fx).scan(&req).unwrap());

        reader_rec.start_recording();
        let mut stream = reader.scan_stream(req).unwrap();
        let mut got_batches = Vec::new();
        while let Some(batch) = stream.next_batch(None, None).await.unwrap() {
            got_batches.push(batch);
        }
        assert_eq!(rows(&got_batches), expected);
        assert_eq!(reader_rec.calls.load(Ordering::SeqCst), 3);
        let recorded = reader_rec
            .recorded_batches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert_eq!(recorded[1], recorded[2]);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_scan_stream_lookahead_drops_cleanly_on_cancel_and_done() {
        let fx = multi_wave_filtered_fixture(None);
        let req = || ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![crate::reader::Predicate::new(
                "blob",
                crate::codec::ZonePred::Ge(crate::codec::ZoneValue::Bytes(vec![b'A'; 16])),
            )],
            ..ScanRequest::default()
        };

        // 1. Clean completion (`Done`) drops lookahead (`None`).
        let reader = AsyncCetraReader::open_with_tail_hint(async_file(&fx, true), None, Some(64))
            .await
            .unwrap();
        let mut stream = reader.scan_stream(req()).unwrap();
        while stream.next_batch(None, None).await.unwrap().is_some() {}
        assert!(stream.lookahead.is_none());

        // 2. Mid-stream `CancelFlag` while Wave 1 lookahead future is pending cancels cleanly
        //    without falling back to a fresh read and leaves `lookahead.is_none()`.
        let events = Arc::new(Mutex::new(Vec::new()));
        let gate = PendingGate::new();
        let mut rec = LookaheadTestReader::new(fx.bytes.clone(), Arc::clone(&events));
        // Call 1 = Wave 0; Call 2 = Wave 1 lookahead (stalled behind `gate`).
        rec.gate_on_call = Some((2, Arc::clone(&gate)));
        let reader_rec = Arc::new(rec);
        let reader = AsyncCetraReader::open_with_tail_hint(
            Arc::clone(&reader_rec) as Arc<dyn AsyncRangeReader>,
            None,
            Some(64),
        )
        .await
        .unwrap();
        reader_rec.start_recording();
        let mut stream = reader.scan_stream(req()).unwrap();

        // Drain all 5 Wave 0 batches; lookahead stays pending without blocking Wave 0!
        for _ in 0..5 {
            assert!(stream.next_batch(None, None).await.unwrap().is_some());
        }
        assert!(stream.lookahead.is_some());
        assert_eq!(reader_rec.calls.load(Ordering::SeqCst), 2);

        // Next batch needs Wave 1, polls pending `la.fut`, and cancels mid-poll.
        let flag = Arc::new(AtomicCancelFlag::default());
        let dyn_flag: Arc<dyn CancelFlag> = flag.clone();
        let err = {
            let mut next_fut = std::pin::pin!(stream.next_batch(Some(&dyn_flag), None));
            let mut cancelled = false;
            std::future::poll_fn(|cx| match next_fut.as_mut().poll(cx) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending => {
                    if !cancelled {
                        cancelled = true;
                        flag.cancel();
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending
                }
            })
            .await
            .unwrap_err()
        };
        assert!(matches!(err, FormatError::Cancelled));
        assert!(stream.lookahead.is_none());
        assert_eq!(
            reader_rec.calls.load(Ordering::SeqCst),
            2,
            "cancelled lookahead must never fall back to a retry read"
        );
    }

    #[cfg(feature = "write")]
    struct FlagWaker(AtomicBool);

    #[cfg(feature = "write")]
    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(feature = "write")]
    struct YieldingHintCountingPacks {
        inner: AsyncInMemoryPackResolver,
        open_hint_calls: AtomicUsize,
        yields: usize,
    }

    #[cfg(feature = "write")]
    impl AsyncPackResolver for YieldingHintCountingPacks {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            self.inner.open_pack(pack_id, relative_path)
        }

        fn open_pack_with_hint<'a>(
            &'a self,
            pack_id: [u8; 16],
            relative_path: &'a str,
            hint: Option<&'a crate::format::ExternalPackHint>,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            self.open_hint_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                YieldN(self.yields).await;
                self.inner
                    .open_pack_with_hint(pack_id, relative_path, hint)
                    .await
            })
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_single_flight_dedups_concurrent_opens() {
        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.unwrap().1);
        let counting = Arc::new(YieldingHintCountingPacks {
            inner,
            open_hint_calls: AtomicUsize::new(0),
            yields: 2,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&counting) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let packs = Arc::clone(&packs);
                let cache = Arc::clone(&cache);
                move || -> BoxFuture<'_, Result<Option<OpenedPackToc>, FormatError>> {
                    Box::pin(async move {
                        open_pack_async(PACK_ID, "shared.ctpk", Some(&packs), &cache, None, None)
                            .await
                    })
                }
            })
            .collect();

        let opened = run_bounded_concurrent(tasks, 4, None).await.unwrap();
        assert_eq!(opened.len(), 4);
        for item in opened {
            let toc = item.expect("pack must open");
            assert_eq!(toc.toc.postscript.pack_id, PACK_ID);
        }
        assert_eq!(counting.open_hint_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_poll_stealing_survives_parked_prefetch_and_cancel() {
        // 1. Stream 1 starts a speculative open via `YieldingEventPackResolver`, gets polled once,
        //    and parks (stops being polled). Stream 2 steals `fut` and completes cleanly.
        let fx = fixture(Some(PACK_ID));
        let pack_bytes = fx.pack.unwrap().1;
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, pack_bytes.clone());
        let events = Arc::new(Mutex::new(Vec::new()));
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(YieldingEventPackResolver {
            inner,
            events: Arc::clone(&events),
            open_yields: 3,
        });
        let cache = Arc::new(AsyncPackCache::new());

        let mut fut1 = Box::pin(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            None,
        ));
        let flag1 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker1 = Waker::from(Arc::clone(&flag1));
        let mut cx1 = Context::from_waker(&waker1);
        assert!(fut1.as_mut().poll(&mut cx1).is_pending());
        // `fut1` is now parked; do NOT poll `fut1` again until after `fut2` finishes.

        let opened2 = open_pack_async(PACK_ID, "p.ctpk", Some(&packs), &cache, None, None)
            .await
            .unwrap()
            .expect("stream 2 must steal and open pack");
        assert_eq!(opened2.toc.postscript.pack_id, PACK_ID);

        let evs = events.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(
            evs.iter().filter(|e| **e == "pack_open_start").count(),
            1,
            "expected exactly 1 underlying pack open start: {evs:?}"
        );
        assert_eq!(
            evs.iter().filter(|e| **e == "pack_open_done").count(),
            1,
            "expected exactly 1 underlying pack open done: {evs:?}"
        );
        assert!(flag1.0.load(Ordering::SeqCst));
        assert!(matches!(
            fut1.as_mut().poll(&mut cx1),
            Poll::Ready(Ok(Some(toc))) if toc.toc.postscript.pack_id == PACK_ID
        ));

        // 2a. Follower 2 is live concurrently when Poller 1 cancels mid-poll: `inflight` stays
        //     intact with `active_callers == 1` and `fut` restored, and Follower 2 steals and
        //     completes with 1 underlying open.
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, pack_bytes.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        // Poll 1 of fut1 (polls=0,1 -> false) and fut2 join the entry (`active_callers == 2`).
        let cancel1: Arc<dyn CancelFlag> = Arc::new(CancelAfter {
            polls: AtomicUsize::new(0),
            after: 3,
        });
        let mut fut1 = Box::pin(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            Some(&cancel1),
        ));
        let mut fut2 = std::pin::pin!(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            None,
        ));
        let flag1 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker1 = Waker::from(Arc::clone(&flag1));
        let mut cx1 = Context::from_waker(&waker1);
        let flag2 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker2 = Waker::from(Arc::clone(&flag2));
        let mut cx2 = Context::from_waker(&waker2);

        assert!(fut1.as_mut().poll(&mut cx1).is_pending());
        assert!(fut2.as_mut().poll(&mut cx2).is_pending());
        {
            let guard = cache.lock();
            let entry = guard.inflight.get(&PACK_ID).expect("inflight must exist");
            assert_eq!(entry.active_callers, 2);
            assert!(entry.fut.is_some());
        }
        // Poll 2 of fut1: top check (polls=2 -> false), steals `fut`, gets Pending, mid-poll
        // check (polls=3 -> true) -> restores `entry.fut` and returns `Cancelled` while `fut2`
        // remains live.
        assert!(matches!(
            fut1.as_mut().poll(&mut cx1),
            Poll::Ready(Err(FormatError::Cancelled))
        ));
        drop(fut1);
        assert!(cache.is_empty());
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);
        {
            let guard = cache.lock();
            let entry = guard
                .inflight
                .get(&PACK_ID)
                .expect("inflight must stay intact while follower 2 is live");
            assert_eq!(entry.active_callers, 1);
            assert!(entry.fut.is_some());
        }

        let mut released = false;
        let opened2 = std::future::poll_fn(|cx| match fut2.as_mut().poll(cx) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => {
                if !released {
                    released = true;
                    gate.release();
                }
                Poll::Pending
            }
        })
        .await
        .unwrap()
        .expect("follower 2 must complete after poller 1 mid-poll cancel");
        assert_eq!(opened2.toc.postscript.pack_id, PACK_ID);
        assert_eq!(resolver.open_pack_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
        assert!(cache.lock().inflight.is_empty());

        // 2b. `woken && cancelled_mid_poll`: underlying future wakes `shared_waker` during
        //     Poller 1's poll before returning `Pending` + `cancel1` firing -> Follower 2 is
        //     woken and completes with `open_pack_calls == 1`.
        struct WakeAndPendingOncePacks {
            inner: AsyncInMemoryPackResolver,
            attempts: AtomicUsize,
            in_poll: Arc<AtomicBool>,
            waiter_registered: Arc<AtomicBool>,
            cancel1: Arc<AtomicCancelFlag>,
        }

        impl AsyncPackResolver for WakeAndPendingOncePacks {
            fn open_pack<'a>(
                &'a self,
                pack_id: [u8; 16],
                relative_path: &'a str,
            ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt == 1 {
                    let in_poll = Arc::clone(&self.in_poll);
                    let waiter_registered = Arc::clone(&self.waiter_registered);
                    let cancel1 = Arc::clone(&self.cancel1);
                    let inner_fut = self.inner.open_pack(pack_id, relative_path);
                    let mut yielded = false;
                    let mut inner_fut = Some(inner_fut);
                    return Box::pin(std::future::poll_fn(move |cx| {
                        if !yielded {
                            yielded = true;
                            cx.waker().wake_by_ref();
                            in_poll.store(true, Ordering::SeqCst);
                            while !waiter_registered.load(Ordering::SeqCst) {
                                std::thread::yield_now();
                            }
                            cancel1.cancel();
                            return Poll::Pending;
                        }
                        inner_fut
                            .as_mut()
                            .expect("inner future present")
                            .as_mut()
                            .poll(cx)
                    }));
                }
                self.inner.open_pack(pack_id, relative_path)
            }
        }

        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, pack_bytes);
        let in_poll = Arc::new(AtomicBool::new(false));
        let waiter_registered = Arc::new(AtomicBool::new(false));
        let cancel1_flag = Arc::new(AtomicCancelFlag::default());
        let resolver = Arc::new(WakeAndPendingOncePacks {
            inner,
            attempts: AtomicUsize::new(0),
            in_poll: Arc::clone(&in_poll),
            waiter_registered: Arc::clone(&waiter_registered),
            cancel1: Arc::clone(&cancel1_flag),
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let packs2 = Arc::clone(&packs);
        let cache2 = Arc::clone(&cache);
        let in_poll2 = Arc::clone(&in_poll);
        let waiter_registered2 = Arc::clone(&waiter_registered);
        let waiter_woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waiter_woken2 = Arc::clone(&waiter_woken);
        let handle = std::thread::spawn(move || {
            while !in_poll2.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let mut fut2 = Box::pin(async move {
                open_pack_async(PACK_ID, "p.ctpk", Some(&packs2), &cache2, None, None).await
            });
            let waker2 = Waker::from(waiter_woken2);
            let mut cx2 = Context::from_waker(&waker2);
            assert!(fut2.as_mut().poll(&mut cx2).is_pending());
            waiter_registered2.store(true, Ordering::SeqCst);
            fut2
        });

        let cancel1_dyn: Arc<dyn CancelFlag> = Arc::clone(&cancel1_flag) as Arc<dyn CancelFlag>;
        let err = open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            Some(&cancel1_dyn),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));

        let fut2 = handle.join().unwrap();
        assert!(
            waiter_woken.0.load(Ordering::SeqCst),
            "follower 2 must be woken on `woken && cancelled_mid_poll`"
        );
        assert!(cache.is_empty());
        assert_eq!(resolver.attempts.load(Ordering::SeqCst), 1);

        let opened2 = fut2
            .await
            .unwrap()
            .expect("follower 2 must steal and complete after woken+cancelled poller 1");
        assert_eq!(opened2.toc.postscript.pack_id, PACK_ID);
        assert_eq!(resolver.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
        assert!(cache.lock().inflight.is_empty());
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_abandoned_inflight_cleans_up_on_drop_and_sole_cancel() {
        let fx = fixture(Some(PACK_ID));
        let pack_bytes = fx.pack.unwrap().1;

        // (a) Sole `open_pack_async` caller cancels mid-poll and exits -> `inflight` is empty.
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, pack_bytes.clone());
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let cancel1: Arc<dyn CancelFlag> = Arc::new(CancelAfter {
            polls: AtomicUsize::new(0),
            after: 1,
        });
        let err = open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            Some(&cancel1),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
        assert!(cache.is_empty());
        assert!(
            cache.lock().inflight.is_empty(),
            "sole caller mid-poll cancel must remove abandoned inflight entry"
        );

        // (b) Sole parked prefetch future is dropped after returning `Pending` once -> `inflight` is empty.
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, pack_bytes);
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let mut fut1 = Box::pin(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs),
            &cache,
            None,
            None,
        ));
        let waker1 = Waker::from(Arc::new(FlagWaker(AtomicBool::new(false))));
        let mut cx1 = Context::from_waker(&waker1);
        assert!(fut1.as_mut().poll(&mut cx1).is_pending());
        assert_eq!(cache.lock().inflight.len(), 1);
        drop(fut1);
        assert!(cache.is_empty());
        assert!(
            cache.lock().inflight.is_empty(),
            "dropping sole parked prefetch future must remove abandoned inflight entry"
        );
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_abba_two_pack_no_deadlock() {
        let p = [0x61; 16];
        let q = [0x62; 16];
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(p, fixture(Some(p)).pack.unwrap().1);
        inner.insert_bytes(q, fixture(Some(q)).pack.unwrap().1);
        let counting = Arc::new(YieldingHintCountingPacks {
            inner,
            open_hint_calls: AtomicUsize::new(0),
            yields: 2,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&counting) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let mut prefetches_a = PendingPrefetches::default();
        enqueue_prefetch_packs(
            Some(&packs),
            &cache,
            None,
            vec![PackOpenRequest {
                pack_id: p,
                relative_path: "p.ctpk".to_owned(),
            }],
            &mut prefetches_a,
        );
        let mut prefetches_b = PendingPrefetches::default();
        enqueue_prefetch_packs(
            Some(&packs),
            &cache,
            None,
            vec![PackOpenRequest {
                pack_id: q,
                relative_path: "q.ctpk".to_owned(),
            }],
            &mut prefetches_b,
        );

        // Poll both prefetches once so each task parks one pack open in `PendingPrefetches`.
        poll_background_once(&mut prefetches_a, &mut None).await;
        poll_background_once(&mut prefetches_b, &mut None).await;

        let req_a = [
            PackOpenRequest {
                pack_id: q,
                relative_path: "q.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: p,
                relative_path: "p.ctpk".to_owned(),
            },
        ];
        let req_b = [
            PackOpenRequest {
                pack_id: p,
                relative_path: "p.ctpk".to_owned(),
            },
            PackOpenRequest {
                pack_id: q,
                relative_path: "q.ctpk".to_owned(),
            },
        ];

        let (res_a, res_b) = tokio::join!(
            open_packs_async(&req_a, Some(&packs), &cache, None, &mut prefetches_a, None),
            open_packs_async(&req_b, Some(&packs), &cache, None, &mut prefetches_b, None),
        );
        let res_a = res_a.unwrap();
        let res_b = res_b.unwrap();
        assert_eq!(res_a[0].0, q);
        assert_eq!(res_a[1].0, p);
        assert_eq!(res_b[0].0, p);
        assert_eq!(res_b[1].0, q);
        assert!(res_a.iter().all(|(_, toc)| toc.is_some()));
        assert!(res_b.iter().all(|(_, toc)| toc.is_some()));
        assert_eq!(counting.open_hint_calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.len(), 2);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_panic_in_poll_cleans_up_and_wakes_waiter() {
        struct PanicOncePacks {
            inner: AsyncInMemoryPackResolver,
            attempts: AtomicUsize,
            in_poll: Arc<AtomicBool>,
            waiter_registered: Arc<AtomicBool>,
        }

        impl AsyncPackResolver for PanicOncePacks {
            fn open_pack<'a>(
                &'a self,
                pack_id: [u8; 16],
                relative_path: &'a str,
            ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt == 1 {
                    let in_poll = Arc::clone(&self.in_poll);
                    let waiter_registered = Arc::clone(&self.waiter_registered);
                    return Box::pin(std::future::poll_fn(move |_cx| {
                        in_poll.store(true, Ordering::SeqCst);
                        while !waiter_registered.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                        panic!("injected pack open panic");
                    }));
                }
                self.inner.open_pack(pack_id, relative_path)
            }
        }

        let fx = fixture(Some(PACK_ID));
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(PACK_ID, fx.pack.unwrap().1);
        let in_poll = Arc::new(AtomicBool::new(false));
        let waiter_registered = Arc::new(AtomicBool::new(false));
        let resolver = Arc::new(PanicOncePacks {
            inner,
            attempts: AtomicUsize::new(0),
            in_poll: Arc::clone(&in_poll),
            waiter_registered: Arc::clone(&waiter_registered),
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        let packs2 = Arc::clone(&packs);
        let cache2 = Arc::clone(&cache);
        let in_poll2 = Arc::clone(&in_poll);
        let waiter_registered2 = Arc::clone(&waiter_registered);
        let waiter_woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waiter_woken2 = Arc::clone(&waiter_woken);
        let handle = std::thread::spawn(move || {
            while !in_poll2.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let mut fut2 = Box::pin(async move {
                open_pack_async(PACK_ID, "p.ctpk", Some(&packs2), &cache2, None, None).await
            });
            let waker2 = Waker::from(waiter_woken2);
            let mut cx2 = Context::from_waker(&waker2);
            assert!(fut2.as_mut().poll(&mut cx2).is_pending());
            waiter_registered2.store(true, Ordering::SeqCst);
            fut2
        });

        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut fut1 = Box::pin(open_pack_async(
                PACK_ID,
                "p.ctpk",
                Some(&packs),
                &cache,
                None,
                None,
            ));
            let waker1 = Waker::from(Arc::new(FlagWaker(AtomicBool::new(false))));
            let mut cx1 = Context::from_waker(&waker1);
            let _ = fut1.as_mut().poll(&mut cx1);
        }));
        assert!(panic_res.is_err());

        let fut2 = handle.join().unwrap();
        assert!(
            waiter_woken.0.load(Ordering::SeqCst),
            "PollStealGuard must wake registered waiter when fut.poll panics"
        );
        assert!(cache.is_empty());

        let opened2 = fut2
            .await
            .unwrap()
            .expect("second caller must retry cleanly without poisoned state");
        assert_eq!(opened2.toc.postscript.pack_id, PACK_ID);
        assert_eq!(resolver.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(cache.len(), 1);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_pack_cache_clear_leaves_inflight_intact() {
        let other_id = [0x71; 16];
        let mut inner = AsyncInMemoryPackResolver::new();
        inner.insert_bytes(other_id, fixture(Some(other_id)).pack.unwrap().1);
        inner.insert_bytes(PACK_ID, fixture(Some(PACK_ID)).pack.unwrap().1);
        let gate = PendingGate::new();
        let resolver = Arc::new(GatedPackResolver {
            inner,
            gate: Arc::clone(&gate),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs: Arc<dyn AsyncPackResolver> = Arc::clone(&resolver) as Arc<dyn AsyncPackResolver>;
        let cache = Arc::new(AsyncPackCache::new());

        // Cache `other_id` first so `clear()` actually clears `packs` while `PACK_ID` is inflight.
        gate.release();
        let other = open_pack_async(other_id, "other.ctpk", Some(&packs), &cache, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other.toc.postscript.pack_id, other_id);
        assert_eq!(cache.len(), 1);

        let gate2 = PendingGate::new();
        let mut inner2 = AsyncInMemoryPackResolver::new();
        inner2.insert_bytes(PACK_ID, fixture(Some(PACK_ID)).pack.unwrap().1);
        let resolver2 = Arc::new(GatedPackResolver {
            inner: inner2,
            gate: Arc::clone(&gate2),
            open_pack_calls: AtomicUsize::new(0),
            fail_first_attempt: false,
        });
        let packs2: Arc<dyn AsyncPackResolver> =
            Arc::clone(&resolver2) as Arc<dyn AsyncPackResolver>;

        let mut fut1 = Box::pin(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs2),
            &cache,
            None,
            None,
        ));
        let waker1 = Waker::from(Arc::new(FlagWaker(AtomicBool::new(false))));
        let mut cx1 = Context::from_waker(&waker1);
        assert!(fut1.as_mut().poll(&mut cx1).is_pending());
        assert_eq!(resolver2.open_pack_calls.load(Ordering::SeqCst), 1);

        // Clearing the cache removes `other_id` from `packs` but leaves `PACK_ID` in-flight.
        cache.clear();
        assert!(cache.is_empty());

        let mut fut2 = Box::pin(open_pack_async(
            PACK_ID,
            "p.ctpk",
            Some(&packs2),
            &cache,
            None,
            None,
        ));
        let mut released = false;
        let (r1, r2) = std::future::poll_fn(|cx| {
            let p1 = fut1.as_mut().poll(cx);
            let p2 = fut2.as_mut().poll(cx);
            if !released {
                released = true;
                gate2.release();
            }
            match (p1, p2) {
                (Poll::Ready(a), Poll::Ready(b)) => Poll::Ready((a, b)),
                _ => Poll::Pending,
            }
        })
        .await;
        assert_eq!(r1.unwrap().unwrap().toc.postscript.pack_id, PACK_ID);
        assert_eq!(r2.unwrap().unwrap().toc.postscript.pack_id, PACK_ID);
        assert_eq!(resolver2.open_pack_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
        assert!(is_cached(&cache, PACK_ID));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn async_cetra_reader_open_many_and_scan_many_preserve_order_and_dedup_shared_pack() {
        use crate::writer::test_spans_write_options;
        use crate::{
            CetraWriter, ChunkPackBuilder, DecodedColumn, DecodedFlat, DecodedFlatColumn,
            FormatField, FormatSchema, PackWriteOptions, PhysicalType, TimeUnit, Utf8Buffer,
            WriteProfile,
        };
        use std::io::Cursor;

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("input", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let make_batch = |offset: usize, count: usize| {
            let starts: Vec<i64> = (0..count)
                .map(|i| 10_000 + (offset + i) as i64 * 100)
                .collect();
            let filler = "p".repeat(2_000);
            let inputs: Vec<String> = (0..count)
                .map(|i| format!("file_row_{}_{filler}", offset + i))
                .collect();
            DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                count,
            )
            .unwrap()
        };

        let mut pb = ChunkPackBuilder::new_streaming(
            PACK_ID,
            PackWriteOptions {
                target_frame_raw_bytes: 32 * 1024,
                ..PackWriteOptions::default()
            },
            Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0];
        opts.row_group_size = 64;
        opts.mini_block_size = 32;
        opts.pack_id = Some(PACK_ID);

        let counts = [25usize, 40, 15, 50];
        let mut offsets = Vec::with_capacity(counts.len());
        let mut acc = 0usize;
        for &c in &counts {
            offsets.push(acc);
            acc += c;
        }
        let mut file_bytes = Vec::with_capacity(counts.len());
        for (&offset, &count) in offsets.iter().zip(counts.iter()) {
            let mut buf = Vec::new();
            let mut w = CetraWriter::new(
                Cursor::new(&mut buf),
                Arc::clone(&schema),
                opts.clone(),
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&make_batch(offset, count)).unwrap();
            w.finish().unwrap();
            file_bytes.push(buf);
        }
        let (pack_cursor, _) = pb.finish_into_inner().unwrap();
        let pack_bytes = pack_cursor.into_inner();

        let mut inner_packs = AsyncInMemoryPackResolver::new();
        inner_packs.insert_bytes(PACK_ID, pack_bytes);
        let counting_packs = Arc::new(YieldingHintCountingPacks {
            inner: inner_packs,
            open_hint_calls: AtomicUsize::new(0),
            yields: 2,
        });
        let packs_dyn: Arc<dyn AsyncPackResolver> = counting_packs.clone();
        let pack_cache = Arc::new(AsyncPackCache::new());

        let readers: Vec<Arc<dyn AsyncRangeReader>> = file_bytes
            .iter()
            .map(|bytes| {
                Arc::new(YieldingReader {
                    inner: AsyncSliceReader::new(bytes.clone()).with_remote_hint(true),
                    yields: 1,
                }) as Arc<dyn AsyncRangeReader>
            })
            .collect();

        #[cfg(not(target_arch = "wasm32"))]
        {
            assert_send(AsyncCetraReader::open_many_with_pack_cache(
                readers.clone(),
                Some(Arc::clone(&packs_dyn)),
                None,
                Arc::clone(&pack_cache),
                4,
                None,
            ));
        }

        let opened_readers = AsyncCetraReader::open_many_with_pack_cache(
            readers,
            Some(Arc::clone(&packs_dyn)),
            None,
            Arc::clone(&pack_cache),
            4,
            None,
        )
        .await
        .unwrap();
        assert_eq!(opened_readers.len(), 4);
        for (idx, reader) in opened_readers.iter().enumerate() {
            assert_eq!(reader.meta().postscript.row_count, counts[idx] as u64);
            assert_eq!(reader.meta().file_len, file_bytes[idx].len() as u64);
        }

        let req = ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        };
        #[cfg(not(target_arch = "wasm32"))]
        assert_send(AsyncCetraReader::scan_many(
            &opened_readers,
            req.clone(),
            4,
            None,
        ));

        let many_batches = AsyncCetraReader::scan_many(&opened_readers, req.clone(), 4, None)
            .await
            .unwrap();
        assert_eq!(many_batches.len(), 4);
        assert_eq!(
            counting_packs.open_hint_calls.load(Ordering::SeqCst),
            1,
            "4 concurrent scans sharing 1 pack must issue exactly 1 external pack open"
        );
        assert_eq!(pack_cache.len(), 1);

        for (idx, (got, reader)) in many_batches.iter().zip(opened_readers.iter()).enumerate() {
            let seq = reader.scan(req.clone()).await.unwrap();
            let got_rows = rows(got);
            assert_eq!(got_rows.len(), counts[idx]);
            assert_eq!(got_rows, rows(&seq));
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn open_pack_async_inline_toc_falls_back_on_file_len_mismatch() {
        use std::io::Cursor;

        use crate::writer::test_spans_write_options;
        use crate::{
            CetraWriter, ChunkPackBuilder, DecodedColumn, DecodedFlat, DecodedFlatColumn,
            FormatField, FormatSchema, PackWriteOptions, PhysicalType, TimeUnit, Utf8Buffer,
            WriteProfile,
        };

        let build_unindexed = |row_count: usize| {
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
                FormatField::new("input", PhysicalType::Utf8, false),
            ])
            .unwrap();
            let starts: Vec<i64> = (0..row_count).map(|i| 10_000 + i as i64 * 100).collect();
            let filler = "p".repeat(2_000);
            let inputs: Vec<String> = (0..row_count)
                .map(|i| format!("mismatch_row_{i}_{filler}"))
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                row_count,
            )
            .unwrap();

            let mut opts = test_spans_write_options(WriteProfile::L1Compact);
            opts.sort_cols = vec![0];
            opts.row_group_size = 64;
            opts.mini_block_size = 32;
            opts.pack_id = Some(PACK_ID);
            let pb = ChunkPackBuilder::new_streaming(
                PACK_ID,
                PackWriteOptions {
                    enable_trigram_skip: false,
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
            let (cetra, _stats, owned_pack) = writer.finish_into_inner().unwrap();
            let (pack, _pack_stats) = owned_pack.unwrap();
            (cetra.into_inner(), pack.into_inner())
        };

        let (cetra_small, pack_small) = build_unindexed(60);
        let (_cetra_large, pack_large) = build_unindexed(180);
        assert_ne!(pack_small.len(), pack_large.len());

        let meta_small = Arc::new(
            CetraFileMeta::read_from(&crate::io::SliceReader::new(Bytes::from(cetra_small)), None)
                .unwrap(),
        );
        let hint_small = meta_small
            .pack_hint(PACK_ID)
            .expect("unindexed small pack must carry ExternalPackHint");
        assert!(hint_small.inline_toc.is_some());
        assert_eq!(hint_small.file_len, pack_small.len() as u64);

        struct FallbackCountingReader {
            inner: AsyncSliceReader,
            reads: Arc<AtomicUsize>,
        }

        impl AsyncRangeReader for FallbackCountingReader {
            fn file_len(&self) -> u64 {
                self.inner.file_len()
            }

            fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read_range(range)
            }

            fn is_remote(&self) -> bool {
                self.inner.is_remote()
            }
        }

        struct FallbackPackResolver {
            pack_bytes: Bytes,
            reads: Arc<AtomicUsize>,
        }

        impl AsyncPackResolver for FallbackPackResolver {
            fn open_pack<'a>(
                &'a self,
                _pack_id: [u8; 16],
                _relative_path: &'a str,
            ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
                Box::pin(std::future::ready(Ok(Arc::new(FallbackCountingReader {
                    inner: AsyncSliceReader::new(self.pack_bytes.clone()).with_remote_hint(true),
                    reads: Arc::clone(&self.reads),
                })
                    as Arc<dyn AsyncRangeReader>)))
            }

            fn open_pack_with_hint<'a>(
                &'a self,
                pack_id: [u8; 16],
                relative_path: &'a str,
                _hint: Option<&'a crate::format::ExternalPackHint>,
            ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
                self.open_pack(pack_id, relative_path)
            }
        }

        let reads = Arc::new(AtomicUsize::new(0));
        let packs: Arc<dyn AsyncPackResolver> = Arc::new(FallbackPackResolver {
            pack_bytes: Bytes::from(pack_large.clone()),
            reads: Arc::clone(&reads),
        });
        let cache = Arc::new(AsyncPackCache::new());

        let opened = open_pack_async(
            PACK_ID,
            "mismatch.ctpk",
            Some(&packs),
            &cache,
            Some(&meta_small),
            None,
        )
        .await
        .unwrap()
        .expect("fallback PackOpenMachine must open mismatched pack cleanly");

        assert!(
            reads.load(Ordering::SeqCst) > 0,
            "file_len mismatch must fall back to PackOpenMachine tail reads"
        );
        assert_eq!(opened.toc.postscript.pack_id, PACK_ID);
        assert_ne!(opened.toc.chunks.len(), hint_small.chunk_count as usize);
        assert_eq!(cache.len(), 1);
        let cached = cached_opened(&cache, PACK_ID).unwrap();
        assert_eq!(cached.toc.chunks.len(), opened.toc.chunks.len());
    }
}
