# Milestone 2c-2 Plan — Runtime-Agnostic Async Drivers & Optional `object_store` / `hf://` Feature

## Summary

This plan implements **Milestone 2c-2** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the committed Milestone 2c-1 (`5efc320`) codebase. In 3 small, sequential phases (`2c-2.1`–`2c-2.3`), it adds the runtime-agnostic `Send` (native) / `!Send` (`wasm32`) async traits, in-memory adapters, `AsyncCetraReader`, and `AsyncCetraScanStream` driving M2c-1's pure-sync Sans-I/O state machines with zero `block_on` and zero new runtime dependencies (using safe `std::future::poll_fn` for concurrent speculative `prefetch_packs` on both native and `wasm32`), adds the optional `object_store` feature (`ObjectStoreRangeReader` and `ObjectStorePackResolver`, flipping root `Cargo.toml`'s `object_store` to `default-features = false` so zero cloud/TLS/fs/tokio deps leak into `cetra-format`), and adds case-preserving `HfUrl` (`hf://`) parsing, sibling resolution, and `resolve_hf_bearer_token` under `object_store`. Every phase compiles cleanly on native (`x86_64`/`aarch64`), MSRV `1.88.0`, and read-only `wasm32-unknown-unknown` with `-D warnings`.

## Prerequisites

- Milestone 2c-1 (`5efc320`) is committed on `cf/m2b-pack-machines-and-steppers` and passing `cargo fmt --all -- --check`, `just lint`, `cargo nextest run -p cetra-format --no-fail-fast`, `just check-format-boundary`, `just check-format-msrv`, and `just check-format-wasm`.
- Work in a dedicated git worktree cut from `5efc320` (never directly on `main`).
- Never run Miri during Milestone 2c-2 (deferred until after all milestones are implemented). Ask before running `cetra_bench`.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.1, § 2.3, § 2.4, § 3 `D-CF-3`, `D-CF-4`, `D-CF-8`, § 6 Milestone 2c-2)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/logs/errors, pinned `arrow`/`parquet`/`object_store` family)
- `Cargo.toml` (`object_store = "0.13"`, `tokio = "1.54"`, `url = "2.5.8"`, `async-trait = "0.1.92"`, `futures = "0.3.34"`)
- `crates/format/Cargo.toml` (all `[lints.rust]` and `[lints.clippy]` rules, especially `unsafe_code = "deny"`, `missing_debug_implementations`, `unreachable_pub`, `unused_qualifications`, `large_futures`, `needless_pass_by_value`, `unwrap_used`)
- `crates/storage/Cargo.toml` (`object_store = { workspace = true, features = ["fs", "aws"] }`)
- `crates/storage/src/format_io/io.rs` (reference for `object_store::ObjectStoreExt`, empty-range filtering, length verification, and privacy-safe error mapping)
- `crates/format/src/lib.rs`, `crates/format/src/error.rs` (`FormatError::Store`, `FormatError::Corrupt`, `FormatError::MissingPack`, `FormatError::BoundsExceeded`, `FormatError::Cancelled`)
- `crates/format/src/io.rs` (`MAX_RETAINED_TAIL_BYTES`, `validate_range`, `SliceReader`, `SimulatedS3Reader`)
- `crates/format/src/format.rs` (`validate_relative_pack_path`)
- `crates/format/src/sans_io.rs` (`OpenMachine`, `OpenStep`, `OpenedCetraMeta`, `PackOpenMachine`, `PackOpenStep`, `OpenedPackToc`)
- `crates/format/src/sans_io/take.rs` (`IoTarget`, `ScanStep`, `TakeRowsMachine::new` taking `row_ids: &[u64]`)
- `crates/format/src/sans_io/scan.rs` (`ScanMachine::new`, `ScanMachine::poll`)
- `justfile` (`check-format-boundary`, `check-format-msrv`, `check-format-wasm`, `deny-policy`)

## What It Is, and What It Is Not

- **What works when Milestone 2c-2 is done:**
  - `AsyncRangeReader`, `AsyncPackResolver`, `BoxFuture`, `AsyncMemoryBudget`, `AsyncSliceReader`, `AsyncInMemoryPackResolver`, `AsyncCetraReader`, and `AsyncCetraScanStream` compile unconditionally on native (`Send + Sync`, `tokio::spawn`-safe) and `wasm32-unknown-unknown --no-default-features` (`!Send`, zero OS threads, zero `block_on`), driving `OpenMachine`, `PackOpenMachine`, `TakeRowsMachine`, and `ScanMachine` with concurrent speculative `prefetch_packs`, shared pack caching, cancellation, sticky failure, and `MemoryBudget` rollback.
  - Optional `object_store` feature (`cetra-format --features object_store`) exports `ObjectStoreRangeReader`, `ObjectStorePackResolver`, `HfUrl`, and `resolve_hf_bearer_token` while pulling zero cloud/TLS/fs/tokio dependencies by default (`object_store = { version = "0.13", default-features = false }`, `url = "2.5.8"`).
  - `just check-format-msrv` verifies Rust `1.88.0` on default, `--no-default-features`, `--features object_store`, `--no-default-features --features object_store`, and `wasm32-unknown-unknown --no-default-features`.
- **What is out of scope:**
  - Optional `arrow` feature (`RecordBatch` API, `ArrowCetraWriter`, `ArrowCetraReader`, `AsyncArrowCetraReader`) and wire format `v1` freeze → **Milestone 2d**.
  - Refactoring the ~300 LOC of staging code shared between `sans_io/take.rs` and `sans_io/scan.rs` (kept untouched in M2c-2).
  - HTTP client / `reqwest` integration for fetching `HfUrl::https_url` directly (callers configure `object_store::http::HttpBuilder` or `fetch()` with `HfUrl` + `resolve_hf_bearer_token`; CLI/Python/WASM bindings wire transports in Milestones 3–7).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-4** | Dual-mode `.ctpk` (embedded default via `FLAG_EMBEDDED_PACK`, external `<parent>/<uuid>.ctpk` + optional `FLAG_HAS_PACK_PATHS`). |
| **D-CF-8** | Pure-sync Sans-I/O state machines drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on`. |
| **User M2c Split** | Milestone 2c-2 delivers the async `Send`/`!Send` drivers and optional `object_store` / `hf://` feature on top of M2c-1's compiled machines. |
| **User Miri** | Skip Miri during implementation; Miri runs once after all milestones are implemented. |

## Versions

All dependencies are already locked in root `Cargo.lock` (0 new crates downloaded, 0 new runtime deps on default features, zero runtime `futures` or `async-trait` deps because `async_io.rs` uses pure-`std` `std::future::poll_fn` on `Pin<Box<dyn Future>>`):

| Crate | Locked Version | MSRV | License | Where | Why |
|---|---|---|---|---|---|
| `tokio` | `1.54.1` (workspace `"1.54"`) | `1.85` | `MIT` | `crates/format/Cargo.toml` **`[dev-dependencies]` ONLY** (Phase `2c-2.1`) | `#[tokio::test]` integration tests for `AsyncCetraReader` and `ObjectStoreRangeReader`. Never in `[dependencies]`. |
| `object_store` | `0.13.2` (workspace `{ version = "0.13", default-features = false }`) | `1.85` | `MIT OR Apache-2.0` | Root `Cargo.toml` line 57 (`default-features = false`); optional in `crates/format/Cargo.toml` under feature `object_store` (Phase `2c-2.2`) | Pinned `arrow`/`parquet`/`object_store` family; `default-features = false` avoids `fs`/`walkdir`/`tokio`/cloud/TLS deps while keeping `ObjectStore`, `ObjectStoreExt`, `Path`, and `memory::InMemory`. `crates/storage/Cargo.toml` already specifies `features = ["fs", "aws"]`. |
| `async-trait` | `0.1.92` (workspace `"0.1.92"`) | `1.71` | `MIT OR Apache-2.0` | `crates/format/Cargo.toml` **`[dev-dependencies]` ONLY** (Phase `2c-2.2`) | Required to implement `#[async_trait] impl ObjectStore` for Phase `2c-2.2`'s mock `ObjectStore` test double (`object_store` does not re-export `async_trait`). Never in `[dependencies]`. |
| `futures` | `0.3.34` (workspace `"0.3.34"`) | `1.71` | `MIT OR Apache-2.0` | `crates/format/Cargo.toml` **`[dev-dependencies]` ONLY** (Phase `2c-2.2`) | Provides `futures::stream::BoxStream` for `ObjectStore::{delete_stream, list}` in Phase `2c-2.2`'s mock `ObjectStore` test double (`object_store` does not re-export `BoxStream`). Never in `[dependencies]`. |
| `url` | `2.5.9` (workspace `"2.5.8"`) | `1.63` | `MIT OR Apache-2.0` | Optional in `crates/format/Cargo.toml` under feature `object_store` (Phase `2c-2.3`) | RFC 3986 validation of the final `HfUrl::https_url` after case-preserving `hf://` parsing. |

> **Implementer check:** Verify `Cargo.lock` resolves the exact versions above (`1.54.1`, `0.13.2`, `0.1.92`, `0.3.34`, `2.5.9`), confirm `just deny-policy` (or `cargo deny check bans licenses sources` offline) passes, and report exact resolved versions in each phase report.

## Phase Dependency Graph

```text
Phase 2c-2.1 (Runtime-Agnostic Send/!Send Async Drivers: async_io.rs + tokio dev-dep)
   │   Edit: crates/format/Cargo.toml, Cargo.lock, crates/format/src/{io.rs, async_io.rs (new), lib.rs}
   ▼
Phase 2c-2.2 (Optional object_store Feature: ObjectStoreRangeReader + ObjectStorePackResolver + MSRV Check)
   │   Edit: Cargo.toml, Cargo.lock, crates/format/Cargo.toml, crates/format/src/{object_store_io.rs (new), lib.rs}, justfile
   ▼
Phase 2c-2.3 (Case-Preserving HfUrl / hf:// Parser, Sibling Resolution, & resolve_hf_bearer_token)
       Edit: Cargo.lock, crates/format/Cargo.toml, crates/format/src/{object_store_io.rs, lib.rs}
```

All three phases run sequentially in one worktree.

---

## Phase 2c-2.1 — Runtime-Agnostic `Send`/`!Send` Async Drivers (`AsyncRangeReader`, `AsyncCetraReader`, `AsyncCetraScanStream`)

**Goal:** Widen `io::validate_range` to `pub(crate)` and implement the runtime-agnostic `Send` (native) / `!Send` (`wasm32`) async traits, in-memory adapters, `AsyncCetraReader`, and `AsyncCetraScanStream` driving M2c-1's Sans-I/O machines with zero `block_on`, zero runtime dependencies, concurrent speculative `prefetch_packs`, sticky stream failure, and `MemoryBudget` rollback.

### Edit
- `crates/format/Cargo.toml` (add `tokio = { workspace = true }` under `[dev-dependencies]` ONLY)
- `Cargo.lock` (regenerated via `cargo check --workspace --offline`)
- `crates/format/src/io.rs` (widen `fn validate_range` to `pub(crate) fn validate_range`)
- `crates/format/src/async_io.rs` *(new)*
- `crates/format/src/lib.rs` (declare `pub mod async_io;` and re-export all public types from `async_io`)

### Contracts

```rust
// crates/format/src/async_io.rs — Unconditional (compiles on BOTH native AND wasm32-unknown-unknown --no-default-features!):
// Import `std::pin::Pin` and leave `Future` unqualified (Rust 2024 prelude; qualifying `std::future::Future`
// fails `unused_qualifications = "warn"` under `-D warnings`!).

/// Target-gated boxed future (`Send` on native for `tokio::spawn` / DataFusion; `!Send` on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Target-gated `MemoryBudget` trait object parameterized by `'a` (avoiding implicit `+ 'static`
/// so non-`'static` borrowed adapters work cleanly) keeping native async futures `Send` while
/// allowing `!Send` budgets on `wasm32`.
#[cfg(not(target_arch = "wasm32"))]
pub type AsyncMemoryBudget<'a> = dyn MemoryBudget + Send + 'a;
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
}

#[cfg(target_arch = "wasm32")]
pub trait AsyncRangeReader {
    fn file_len(&self) -> u64;
    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>>;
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
    fn is_remote(&self) -> bool {
        true
    }
}

/// Asynchronous resolver for external `.ctpk` chunk packs.
/// Returns `Arc<dyn AsyncRangeReader>` on both native and `wasm32` (`Arc<T>` does not require `T: Send`).
#[cfg(not(target_arch = "wasm32"))]
pub trait AsyncPackResolver: Send + Sync {
    /// Opens the pack for `pack_id` at `relative_path`, or returns `FormatError::MissingPack { pack_id }`.
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>>;
}

#[cfg(target_arch = "wasm32")]
pub trait AsyncPackResolver {
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>>;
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
    pub fn new(data: impl Into<Bytes>) -> Self;
    /// Sets the `is_remote()` hint (builder pattern).
    pub fn with_remote_hint(mut self, is_remote: bool) -> Self;
    /// Returns the underlying byte slice.
    pub fn as_bytes(&self) -> &[u8];
}
impl AsyncRangeReader for AsyncSliceReader { ... }

/// Simple in-memory [`AsyncPackResolver`] backed by `HashMap<[u8; 16], Arc<dyn AsyncRangeReader>>`.
/// Manual privacy-safe `fmt::Debug` (logs `packs_len` only).
#[derive(Default, Clone)]
pub struct AsyncInMemoryPackResolver {
    packs: HashMap<[u8; 16], Arc<dyn AsyncRangeReader>>,
}
impl AsyncInMemoryPackResolver {
    pub fn new() -> Self;
    pub fn insert(&mut self, pack_id: [u8; 16], reader: Arc<dyn AsyncRangeReader>);
    pub fn insert_bytes(&mut self, pack_id: [u8; 16], bytes: impl Into<Bytes>);
}
impl AsyncPackResolver for AsyncInMemoryPackResolver { ... }

/// Asynchronous `.cetra` reader driving [`OpenMachine`], [`PackOpenMachine`], [`ScanMachine`],
/// and [`TakeRowsMachine`] with zero `block_on`.
/// Manual privacy-safe `fmt::Debug` (logs `meta`, `is_remote`, `has_pack_resolver`, `cached_packs_len`).
pub struct AsyncCetraReader { ... }
impl AsyncCetraReader {
    pub async fn open(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
    ) -> Result<Self, FormatError>;

    pub async fn open_with_tail_hint(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError>;

    pub fn meta(&self) -> &Arc<CetraFileMeta>;

    pub async fn scan(&self, req: ScanRequest) -> Result<Vec<DecodedBatch>, FormatError>;

    pub async fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<DecodedBatch>, FormatError>;

    /// Creates a streaming [`AsyncCetraScanStream`] (`ScanMachine::new(..., include_row_ids: true)`
    /// so both `next_batch` and `next_batch_with_row_ids` work seamlessly).
    pub fn scan_stream(&self, req: ScanRequest) -> Result<AsyncCetraScanStream, FormatError>;

    pub async fn take_rows(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Vec<DecodedBatch>, FormatError>;

    pub async fn take_rows_with_hooks(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<DecodedBatch>, FormatError>;
}

/// Streaming asynchronous scan cursor yielding one materialized [`DecodedBatch`] at a time.
/// Sticky-failed on any error (subsequent polls return `FormatError::Corrupt { reason: "async scan stream polled after failure" }`).
/// Manual privacy-safe `fmt::Debug` (logs `machine`, `has_pack_resolver`, and `failed` only).
pub struct AsyncCetraScanStream { ... }
impl AsyncCetraScanStream {
    pub fn proj_schema(&self) -> &Arc<FormatSchema>;

    pub async fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<DecodedBatch>, FormatError>;

    pub async fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<(DecodedBatch, Vec<u64>)>, FormatError>;
}
```

### Steps
1. **`crates/format/Cargo.toml` & `crates/format/src/io.rs`:**
   - Add `tokio = { workspace = true }` under `[dev-dependencies]` in `crates/format/Cargo.toml` (never in `[dependencies]`).
   - Widen `fn validate_range` in `crates/format/src/io.rs` to `pub(crate) fn validate_range`.
2. **Implement `AsyncSliceReader` & `AsyncInMemoryPackResolver` in `crates/format/src/async_io.rs`:**
   - `AsyncSliceReader::read_range`: validate with `crate::io::validate_range(&range, self.data.len() as u64)?`, convert `range.start`/`range.end` via `usize::try_from` (`FormatError::BoundsExceeded { reason: "slice range overflows usize" }` for 32-bit `wasm32` safety), return `Ok(self.data.slice(start..end))` inside `Box::pin(std::future::ready(...))`.
   - `AsyncSliceReader::read_ranges`: validate and slice all ranges into `Vec<Bytes>` in one `Box::pin(std::future::ready(...))`.
   - `AsyncInMemoryPackResolver::open_pack`: look up `pack_id` in `self.packs`, returning `Ok(Arc::clone(r))` or `Err(FormatError::MissingPack { pack_id })`. `insert_bytes` wraps bytes in `Arc::new(AsyncSliceReader::new(bytes))`.
3. **Implement shared pack cache, pure-`std` concurrent prefetch, & `AsyncCetraReader` / `AsyncCetraScanStream` in `crates/format/src/async_io.rs`:**
   - Define private `struct CachedAsyncPack { reader: Arc<dyn AsyncRangeReader>, opened: OpenedPackToc }` stored in `pack_cache: Arc<Mutex<HashMap<[u8; 16], CachedAsyncPack>>>` shared between `AsyncCetraReader` and every `AsyncCetraScanStream` it creates. **CRITICAL:** Always lock with `.lock().unwrap_or_else(|p| p.into_inner())` (zero `unwrap()`, satisfying `clippy::unwrap_used`), and NEVER hold a `MutexGuard` across any `.await` point (clone the `Arc` / `OpenedPackToc` and drop the guard immediately so all native futures stay `Send`!).
   - Define `#[inline] fn as_sync_budget<'a, 'b>(b: &'a mut AsyncMemoryBudget<'b>) -> &'a mut (dyn MemoryBudget + 'b) { b }` (uses Rust 1.86+ trait-object auto-trait upcasting cleanly on both native and `wasm32` with zero `as` casts).
   - **`open` & `open_with_tail_hint`:** `open` delegates to `open_with_tail_hint(reader, packs, None).await`. `open_with_tail_hint` boxes `OpenMachine::new(reader.file_len(), tail_hint)?` (to satisfy `clippy::large_futures`), drives `OpenStep::NeedRange(r)` -> `reader.read_range(r).await?` -> `machine.feed(bytes)?` until `OpenStep::Done(opened)`. Compute `retained_tail` matching `CetraReader::open` (`(reader.is_remote() && opened.tail_start < opened.meta.hot_tail_start && opened.tail.len() <= crate::io::MAX_RETAINED_TAIL_BYTES).then_some((opened.tail_start, opened.tail))`). Wrap `opened.meta` in `Arc::new(...)`.
   - **Private `async fn open_pack_async(pack_id: [u8; 16], relative_path: &str, packs: Option<&dyn AsyncPackResolver>, pack_cache: &Mutex<HashMap<[u8; 16], CachedAsyncPack>>) -> Result<Option<OpenedPackToc>, FormatError>`:**
     1. Lock `pack_cache` briefly: if `pack_id` is present, return `Ok(Some(entry.opened.clone()))`.
     2. If `packs` is `None`: return `Ok(None)`.
     3. Call `packs.open_pack(pack_id, relative_path).await`: map `Err(FormatError::MissingPack { .. })` to `Ok(None)`; propagate any other `Err(e)`.
     4. Drive `Box::new(PackOpenMachine::new(pack_reader.file_len(), pack_reader.is_remote(), None)?)` via `PackOpenStep::NeedRange(r)` -> `pack_reader.read_range(r).await?` -> `machine.feed(bytes)?` until `PackOpenStep::Done(opened)`.
     5. **Validate `opened.toc.postscript.pack_id == pack_id` BEFORE inserting into `pack_cache`** (return `Err(FormatError::Corrupt { reason: "pack_id header mismatch" })` on mismatch so a bad pack never poisons future scans!).
     6. Lock `pack_cache` briefly and keep the first winning entry on concurrent open races so already-populated `Arc<PackToc>` caches are never clobbered: `let entry = cache.entry(pack_id).or_insert(CachedAsyncPack { reader: pack_reader, opened }); Ok(Some(entry.opened.clone()))`.
   - **Pure-`std` zero-dep concurrent `fetch_ranges_and_prefetch` (100% safe under `unsafe_code = "deny"`, zero `clippy::needless_pass_by_value`, works on native AND `wasm32`!):**
     - Exact helper signatures:
       * `async fn fetch_ranges_for_target(reader: &dyn AsyncRangeReader, pack_cache: &Mutex<HashMap<[u8; 16], CachedAsyncPack>>, target: IoTarget, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError>`:
         - `IoTarget::Cetra`: `reader.read_ranges(ranges).await`
         - `IoTarget::Pack(pack_id)`: look up `pack_reader` in `pack_cache` (brief lock, clone `Arc`, drop lock; if absent return `Err(FormatError::Corrupt { reason: "ranges requested for unopened pack" })`), then `pack_reader.read_ranges(ranges).await`.
       * `async fn fetch_ranges_and_prefetch(reader: &dyn AsyncRangeReader, packs: Option<&dyn AsyncPackResolver>, pack_cache: &Mutex<HashMap<[u8; 16], CachedAsyncPack>>, target: IoTarget, ranges: &[Range<u64>], prefetch_packs: Vec<([u8; 16], String)>, cancel: Option<&Arc<dyn CancelFlag>>) -> Result<Vec<Bytes>, FormatError>`:
         - When `prefetch_packs.is_empty()` or `packs.is_none()`: simply await `fetch_ranges_for_target(reader, pack_cache, target, ranges).await`.
         - Otherwise filter `prefetch_packs` against `pack_cache` (brief lock, drop lock) and deduplicate by `pack_id` into `uncached: Vec<([u8; 16], String)>`. If `uncached.is_empty()`, await `fetch_ranges_for_target(reader, pack_cache, target, ranges).await`.
         - Otherwise build `let mut range_fut: BoxFuture<'_, Result<Vec<Bytes>, FormatError>> = Box::pin(fetch_ranges_for_target(reader, pack_cache, target, ranges));` and `let mut prefetch_futs: Vec<BoxFuture<'_, ()>>` (each calling `let _ = open_pack_async(pid, &rel_path, Some(packs), pack_cache).await;` so **all** prefetch errors are swallowed and verified opens land in `pack_cache` without prematurely calling `feed_pack_open`!).
         - Drive `range_fut` and `prefetch_futs` concurrently inside `std::future::poll_fn(|cx| { ... })` (safe because `BoxFuture` = `Pin<Box<...>>` is `Unpin`!):
           1. If `cancel.is_some_and(|c| c.is_cancelled())`, return `Poll::Ready(Err(FormatError::Cancelled))` immediately (dropping remaining futures!).
           2. Poll `range_fut` (if `range_out.is_none()`): if `Poll::Ready(Err(e))`, short-circuit immediately returning `Poll::Ready(Err(e))` (dropping remaining prefetch futures!); if `Poll::Ready(Ok(bufs))`, store `range_out = Some(bufs)`.
           3. Poll every unfinished `prefetch_fut` in `prefetch_futs`, removing completed entries.
           4. When `range_out.is_some()` and `prefetch_futs.is_empty()`, return `if let Some(bufs) = range_out.take() { Poll::Ready(Ok(bufs)) }` (zero `unwrap()`!).
   - **Shared `AsyncCetraScanStream` & `AsyncCetraReader` drive methods (boxing machines for `clippy::large_futures`!):**
     - **`AsyncCetraScanStream::next_batch_with_row_ids`:**
       * Store `failed: bool` (initially `false`) on `AsyncCetraScanStream`. At the top of `next_batch_with_row_ids`, if `self.failed`, return `Err(FormatError::Corrupt { reason: "async scan stream polled after failure" })`.
       * Capture `res_before = budget.as_ref().map(|b| b.size())`.
       * Loop (binding `let step = self.machine.poll(cancel, budget.as_deref_mut().map(as_sync_budget))?; match step { ... }` so NO temporary borrows extend across `.await` points! Notice we let `self.machine.poll(cancel, ...)` perform the pre-step cancel check first so `ScanMachine`'s post-`Done` invariant — returning `Ok(None)` after `Done` even if `cancel` is later set — and `TopKTake`'s internal rollback are preserved!):
         - `ScanStep::NeedPackOpen { pack_id, relative_path }`: check `cancel` before `.await` (`Err(FormatError::Cancelled)`), call `open_pack_async(pack_id, &relative_path, self.packs.as_deref(), &self.pack_cache).await?`, check `cancel` before feeding, then `self.machine.feed_pack_open(pack_id, opened)?`.
         - `ScanStep::NeedRanges { target, ranges, prefetch_packs }`: check `cancel` before `.await` (`Err(FormatError::Cancelled)`), call `fetch_ranges_and_prefetch(self.reader.as_ref(), self.packs.as_deref(), &self.pack_cache, target, &ranges, prefetch_packs, cancel).await?`, check `cancel` before feeding, then `self.machine.feed_ranges(target, bufs)?`.
         - `ScanStep::Batch { batch, row_ids }`: return `Ok(Some((batch, row_ids.unwrap_or_default())))`.
         - `ScanStep::Done`: return `Ok(None)`.
       * On **any** `Err(e)` inside the loop: set `self.failed = true`, shrink `budget` back to `res_before` (if `b.size() > before`), and return `Err(e)`!
     - **`AsyncCetraScanStream::next_batch`:** delegates directly to `self.next_batch_with_row_ids(cancel, budget).await.map(|opt| opt.map(|(b, _)| b))`.
     - **`AsyncCetraReader::scan_stream`:** builds `Box::new(ScanMachine::new(Arc::clone(&self.meta), self.reader.is_remote(), self.retained_tail.clone(), req, true)?)` and returns `Ok(AsyncCetraScanStream { ..., failed: false })`.
     - **`AsyncCetraReader::scan_with_hooks`:** capture `res_before = budget.as_ref().map(|b| b.size())`, create `let mut stream = self.scan_stream(req)?;`, loop `stream.next_batch(cancel, budget.as_deref_mut()).await` pushing batches into `out`; on any `Err(e)`, drop `out` and shrink `budget` back to `res_before`! `scan` delegates to `scan_with_hooks(req, None, None)`.
     - **`AsyncCetraReader::take_rows_with_hooks`:** capture `res_before = budget.as_ref().map(|b| b.size())`, construct `let mut machine = Box::new(TakeRowsMachine::new(Arc::clone(&self.meta), self.reader.is_remote(), self.retained_tail.clone(), row_ids, req)?)`, drive the same `let step = machine.poll(...)?; match step { ... }` loop (checking `cancel` before `.await`ing I/O in `NeedPackOpen` / `NeedRanges`, inside `poll_fn`, and before feeding `feed_pack_open` / `feed_ranges`), collecting into `out`; on any `Err(e)`, drop `out` and shrink `budget` back to `res_before`! `take_rows` delegates to `take_rows_with_hooks(row_ids, req, None, None)`.
4. **`crates/format/src/lib.rs`:**
   - Add `pub mod async_io;` and `pub use async_io::{AsyncCetraReader, AsyncCetraScanStream, AsyncInMemoryPackResolver, AsyncMemoryBudget, AsyncPackResolver, AsyncRangeReader, AsyncSliceReader, BoxFuture};`.

### Tests
- `async_io::tests::async_slice_reader_and_in_memory_pack_resolver_bounds` (`#[tokio::test]`, runs even under `--no-default-features`!): verifies `AsyncSliceReader` (`is_remote` default `false` + `with_remote_hint(true)`, `as_bytes`, empty range, OOB range -> `Corrupt`, `read_ranges`, privacy-safe `Debug`) and `AsyncInMemoryPackResolver` (hit, `MissingPack`, privacy-safe `Debug`).
- `#[cfg(feature = "write")] async_io::tests::async_cetra_reader_scan_stream_take_rows_and_send_bounds` (`#[tokio::test]`): verifies `AsyncCetraReader::open`, `open_with_tail_hint` (1-GET and 2-GET fallback), `scan`, `scan_with_hooks`, `scan_stream` (`next_batch` AND `next_batch_with_row_ids` exact `Vec<u64>` parity against `CetraScanIter`, `top_k` query parity, post-`Done` idempotence even when `cancel` is set after `Done`, and sticky `failed` returning `Corrupt` after an I/O or cancel error!), `take_rows` & `take_rows_with_hooks` (parity against `CetraReader::take_rows`), embedded `.ctpk` AND external `.ctpk` (including pack cache reuse across two scans with 0 second pack opens!), `packs: None` `MissingPack` fallthrough on inline-only / 0-hit rows vs `Err(MissingPack)` when external chunks are required, mismatched `pack_id` in pack header -> `Corrupt` (not poisoning `pack_cache`!), `AtomicCancelFlag` cancellation before/during I/O, `FixedMemoryBudget` accounting & rollback to `res_before` on OOM during `scan_with_hooks`, `scan_stream`, and `take_rows_with_hooks`, speculative `prefetch_packs` concurrent execution + error isolation (failing prefetch does NOT fail scan, AND a working prefetch caches the pack before `NeedPackOpen`!), AND a compile-time `#[cfg(not(target_arch = "wasm32"))]` `fn assert_send<T: Send>(_: &T)` check on `AsyncCetraReader::open`, `open_with_tail_hint`, `scan`, `scan_with_hooks`, `take_rows`, `take_rows_with_hooks`, `AsyncCetraScanStream::next_batch`, and `next_batch_with_row_ids` futures!

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-default-features --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy` (or `cargo deny check bans licenses sources` offline)

### Commit
`feat(format): add runtime-agnostic Send/!Send AsyncCetraReader and AsyncCetraScanStream`

---

## Phase 2c-2.2 — Optional `object_store` Feature: `ObjectStoreRangeReader`, `ObjectStorePackResolver`, & MSRV Check

**Goal:** Add the optional `object_store` feature to `cetra-format` (flipping workspace `object_store` to `default-features = false` so zero cloud/TLS/fs/tokio deps leak into `cetra-format`), implement `ObjectStoreRangeReader` and `ObjectStorePackResolver`, and extend `just check-format-msrv` and `just check-format-boundary`.

### Edit
- `Cargo.toml` (change `object_store = "0.13"` to `object_store = { version = "0.13", default-features = false }`)
- `Cargo.lock` (regenerated via `cargo check --workspace --offline`)
- `crates/format/Cargo.toml` (add feature `object_store = ["dep:object_store"]`, optional dep `object_store = { workspace = true, optional = true }`, and `[dev-dependencies]` ONLY `async-trait = { workspace = true }` and `futures = { workspace = true }` for the mock `ObjectStore` test)
- `crates/format/src/object_store_io.rs` *(new, compiled under `#[cfg(feature = "object_store")]`)*
- `crates/format/src/lib.rs` (declare `#[cfg(feature = "object_store")] pub mod object_store_io;` and re-export `ObjectStoreRangeReader`, `ObjectStorePackResolver`)
- `justfile` (extend `check-format-msrv` for `--features object_store` and `--no-default-features --features object_store`, and extend `check-format-boundary` to verify `--features object_store --edges normal` pulls zero `tokio`/`reqwest`/`walkdir`/`rustls` crates)

### Contracts

```toml
# Root Cargo.toml:
object_store = { version = "0.13", default-features = false }

# crates/format/Cargo.toml:
[features]
default = ["write"]
write = []
object_store = ["dep:object_store"]

[dependencies]
object_store = { workspace = true, optional = true }

[dev-dependencies]
async-trait = { workspace = true }
futures = { workspace = true }
```

```rust
// crates/format/src/object_store_io.rs (#[cfg(feature = "object_store")]):
// Import `object_store::{ObjectStore, ObjectStoreExt}` (required for `store.head` and `store.get_range` in 0.13.2!).

/// [`AsyncRangeReader`] backed by any `Arc<dyn object_store::ObjectStore>` (S3, R2, GCS, Azure,
/// HTTP, local, or `InMemory`).
/// Manual privacy-safe `fmt::Debug` (logs `file_len` and `is_remote` only, NEVER `location`!).
pub struct ObjectStoreRangeReader {
    store: Arc<dyn object_store::ObjectStore>,
    location: object_store::path::Path,
    file_len: u64,
    is_remote: bool,
}

impl ObjectStoreRangeReader {
    /// Issues `store.head(&location)` to discover `file_len`.
    /// Maps `object_store::Error::NotFound` -> `FormatError::Corrupt { reason: "object not found" }`,
    /// all other errors -> `FormatError::Store { reason: "object store head failed" }`.
    pub async fn open(
        store: Arc<dyn object_store::ObjectStore>,
        location: object_store::path::Path,
        is_remote: bool,
    ) -> Result<Self, FormatError>;

    /// Zero-I/O constructor when `file_len` is already known (e.g. from a catalog or `head` call).
    pub fn with_len(
        store: Arc<dyn object_store::ObjectStore>,
        location: object_store::path::Path,
        file_len: u64,
        is_remote: bool,
    ) -> Self;
}

/// [`AsyncPackResolver`] resolving `<parent_prefix>/<relative_path>` inside the same `ObjectStore`.
/// Manual privacy-safe `fmt::Debug` (logs `is_remote` only, NEVER prefix or paths!).
pub struct ObjectStorePackResolver {
    store: Arc<dyn object_store::ObjectStore>,
    parent: object_store::path::Path,
    is_remote: bool,
}

impl ObjectStorePackResolver {
    /// Derives the parent prefix via `cetra_location.parent().unwrap_or(object_store::path::Path::ROOT)`
    /// (preserving existing `%`-encoded segments without double-encoding, and handling root-level
    /// `.cetra` objects cleanly).
    pub fn for_cetra_location(
        store: Arc<dyn object_store::ObjectStore>,
        cetra_location: &object_store::path::Path,
        is_remote: bool,
    ) -> Self;
}
```

### Steps
1. **`Cargo.toml`, `crates/format/Cargo.toml`, & `justfile`:**
   - Update root `Cargo.toml` line 57 to `object_store = { version = "0.13", default-features = false }` (verify `crates/storage` still builds cleanly because `crates/storage/Cargo.toml` already enables `features = ["fs", "aws"]`).
   - Add `object_store = ["dep:object_store"]`, optional `object_store = { workspace = true, optional = true }` under `[dependencies]`, and `async-trait = { workspace = true }` + `futures = { workspace = true }` under `[dev-dependencies]` ONLY in `crates/format/Cargo.toml`.
   - Extend `check-format-msrv` in `justfile` with:
     - `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features object_store --lib --tests`
     - `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features object_store --lib`
   - Extend `check-format-boundary` in `justfile` (appending `|| true` like the other `grep` checks under `set -euo pipefail`) to assert `cargo tree --locked -p cetra-format --features object_store --edges normal --prefix none | awk '{print $1}' | grep -E '^(tokio|reqwest|walkdir|rustls)(-|$)' || true` is empty (enforcing `00-design.md` § 2.1: zero cloud/TLS/fs/tokio deps pulled by `object_store` feature!).
2. **Implement `ObjectStoreRangeReader` in `crates/format/src/object_store_io.rs`:**
   - Helper `fn map_store_error(err: &object_store::Error, fallback_reason: &'static str) -> FormatError` (taking `&object_store::Error` to satisfy `clippy::needless_pass_by_value`!): maps `object_store::Error::NotFound { .. }` -> `FormatError::Corrupt { reason: "object not found" }`, all other variants -> `FormatError::Store { reason: fallback_reason }` (privacy-safe: NEVER formats `err`!).
   - `open`: call `store.head(&location).await.map_err(|e| map_store_error(&e, "object store head failed"))?`, return `Self::with_len(store, location, meta.size, is_remote)`.
   - `AsyncRangeReader::read_range`:
     1. Validate with `crate::io::validate_range(&range, self.file_len)?`.
     2. If `range.start == range.end`, return `Ok(Bytes::new())` WITHOUT calling `store.get_range`!
     3. Call `let bytes = store.get_range(&location, range.clone()).await.map_err(|e| map_store_error(&e, "object store read failed"))?;`.
     4. Verify `bytes.len() as u64 == range.end - range.start` (else `FormatError::Corrupt { reason: "short object store range read" }`).
   - `AsyncRangeReader::read_ranges`:
     1. Validate every range with `crate::io::validate_range(r, self.file_len)?`.
     2. If `ranges.is_empty()`, return `Ok(Vec::new())`.
     3. Partition into `(non_empty_indices, non_empty_ranges)` (matching `crates/storage/src/format_io/io.rs`). If `non_empty_ranges.is_empty()`, return `Ok(vec![Bytes::new(); ranges.len()])` without calling `store.get_ranges`.
     4. Call `let fetched = store.get_ranges(&location, &non_empty_ranges).await.map_err(|e| map_store_error(&e, "object store read failed"))?;`.
     5. Verify `fetched.len() == non_empty_ranges.len()` and each `bytes.len() as u64 == r.end - r.start` (else `FormatError::Corrupt { reason: "short object store range read" }`), scatter into `vec![Bytes::new(); ranges.len()]`, and return.
   - `AsyncRangeReader::is_remote(&self) -> bool { self.is_remote }`.
3. **Implement `ObjectStorePackResolver` in `crates/format/src/object_store_io.rs`:**
   - `for_cetra_location`: `parent = cetra_location.parent().unwrap_or(object_store::path::Path::ROOT)`.
   - `AsyncPackResolver::open_pack`:
     1. Validate `crate::format::validate_relative_pack_path(relative_path)?`.
     2. Build `pack_path` segment-by-segment using `object_store::path::PathPart::parse` (NEVER `PathPart::from`, which double-encodes `%`, encodes RFC 3986 unreserved `~`, and silently percent-encodes ASCII control chars instead of rejecting them; and NEVER pass a multi-segment `"packs/p0.ctpk"` string as a single `PathPart`, which would reject/encode `/`):
        ```rust
        let mut pack_path = self.parent.clone();
        for seg in relative_path.split('/') {
            let part = object_store::path::PathPart::parse(seg).map_err(|_| {
                FormatError::Corrupt {
                    reason: "invalid relative pack path segment",
                }
            })?;
            pack_path = pack_path.join(part);
        }
        ```
     3. Call `store.head(&pack_path).await` **directly** (NOT `ObjectStoreRangeReader::open`) so `object_store::Error::NotFound { .. }` maps to **`FormatError::MissingPack { pack_id }`** and all other errors map to `FormatError::Store { reason: "object store head failed" }`.
     4. Return `Ok(Arc::new(ObjectStoreRangeReader::with_len(store, pack_path, meta.size, is_remote)))`.
4. **`crates/format/src/lib.rs`:**
   - Declare `#[cfg(feature = "object_store")] pub mod object_store_io;` and `#[cfg(feature = "object_store")] pub use object_store_io::{ObjectStorePackResolver, ObjectStoreRangeReader};`.

### Tests
- `object_store_io::tests::object_store_range_reader_empty_oob_errors_and_privacy` (`#[tokio::test]`, runs even under `--no-default-features --features object_store`): verifies:
  - `ObjectStoreRangeReader::open` (`NotFound -> Corrupt`), `with_len`, empty range (`start == end` returns `Bytes::new()` without calling store), mixed empty + non-empty `read_ranges`, OOB range -> `Corrupt`,
  - non-`NotFound` `object_store::Error` (via a tiny mock `ObjectStore` wrapping `InMemory` and delegating unused `ObjectStore` methods to `self.inner` — never `todo!()` / `unimplemented!()`, which are warned by `crates/format/Cargo.toml` even in tests!) -> `FormatError::Store` on `open`, `read_range`, `read_ranges`, and `ObjectStorePackResolver::open_pack`, asserting the secret underlying path/error string does NOT appear in `err.to_string()`,
  - short read / wrong `fetched.len()` -> `FormatError::Corrupt { reason: "short object store range read" }`,
  - `ObjectStorePackResolver::open_pack` rejecting invalid `relative_path` (`"../evil.ctpk"`, `"/abs.ctpk"`, and ASCII control char `"packs/bad\n.ctpk"` -> `Corrupt`),
  - `ObjectStorePackResolver::open_pack` preserving `~` and `%20` in `relative_path` (e.g. `"packs/v1~2%20a.ctpk"`) verbatim without re-encoding,
  - `ObjectStorePackResolver::for_cetra_location` preserving an already-`%`-encoded parent prefix (e.g. `Path::parse("datasets/Org/Repo/resolve/refs%2Fpr%2F1/part-0.cetra")`) without double-encoding `%2F` -> `%252F`,
  - privacy-safe `Debug` (asserting object path/prefix does NOT appear in `format!("{reader:?}")` or `format!("{resolver:?}")`).
- `#[cfg(feature = "write")] object_store_io::tests::object_store_reader_and_pack_resolver_in_memory_store` (`#[tokio::test]` using `object_store::memory::InMemory`): verifies full `AsyncCetraReader` open/scan/take over `ObjectStoreRangeReader` + `ObjectStorePackResolver` for:
  - embedded `.ctpk` file,
  - external `<parent>/<uuid>.ctpk` under both a nested prefix (`"data/2026/part-0.cetra"`) AND a root-level object (`"part-0.cetra"`),
  - explicit `FLAG_HAS_PACK_PATHS` including multi-segment `"packs/p0.ctpk"`,
  - `ObjectStorePackResolver` `NotFound -> FormatError::MissingPack { pack_id }` (enabling `AsyncCetraReader` inline-only / 0-hit fallthrough vs `Err(MissingPack)` on external chunk reads).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features object_store --lib`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-default-features --features object_store --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy` (or `cargo deny check bans licenses sources` offline)

### Commit
`feat(format): add optional object_store feature with ObjectStoreRangeReader and ObjectStorePackResolver`

---

## Phase 2c-2.3 — Case-Preserving `HfUrl` (`hf://`) Parser, Sibling Resolution, & `resolve_hf_bearer_token`

**Goal:** Add `url` as an optional dependency under the `object_store` feature and implement case-preserving `HfUrl` (`hf://` parsing + traversal-safe sibling resolution) and `resolve_hf_bearer_token` in `object_store_io.rs`.

### Edit
- `Cargo.lock` (regenerated via `cargo check --workspace --offline`)
- `crates/format/Cargo.toml` (extend `object_store = ["dep:object_store", "dep:url"]` and add `url = { workspace = true, optional = true }`)
- `crates/format/src/object_store_io.rs`
- `crates/format/src/lib.rs` (re-export `HfUrl` and `resolve_hf_bearer_token` under `#[cfg(feature = "object_store")]`)

### Contracts

```toml
# crates/format/Cargo.toml additions:
[features]
object_store = ["dep:object_store", "dep:url"]

[dependencies]
url = { workspace = true, optional = true }
```

```rust
// crates/format/src/object_store_io.rs (#[cfg(feature = "object_store")]):

/// Parsed Hugging Face Hub URL (case-preserving: NEVER passes `<org>` through `url::Url` host
/// lowercasing!).
///
/// Supported forms:
/// - `hf://datasets/<org>/<repo>[@<rev>]/<path>` -> `https://huggingface.co/datasets/<org>/<repo>/resolve/<rev_or_main>/<path>`
/// - `hf://spaces/<org>/<repo>[@<rev>]/<path>`   -> `https://huggingface.co/spaces/<org>/<repo>/resolve/<rev_or_main>/<path>`
/// - `hf://<org>/<repo>[@<rev>]/<path>` (models) -> `https://huggingface.co/<org>/<repo>/resolve/<rev_or_main>/<path>`
///
/// Rejects empty segments, `.`/`..` and percent-encoded dot-segment traversal (`%2e`, `%2e%2e`,
/// `.%2e`, `%2e.`, case-insensitive), backslashes, ASCII control characters, ASCII whitespace,
/// `?` queries, `#` fragments, empty `<rev>`, empty `<path>`, and any URL where `url::Url::parse`
/// normalizes or rejects the resolved HTTPS URL (`parsed.as_str() != https_url`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfUrl {
    /// Base HTTPS origin (`"https://huggingface.co"`).
    pub base_url: String,
    /// Object path relative to `base_url` (e.g. `"datasets/OpenAssistant/oasst2/resolve/main/data/part-0.cetra"`).
    pub object_path: String,
    /// Full HTTPS URL (`format!("{}/{}", base_url, object_path)`), guaranteed equal to `url::Url::parse(&https_url)?.as_str()`.
    pub https_url: String,
}

impl HfUrl {
    /// Parses an `hf://` URL while preserving exact case of `<org>`, `<repo>`, `<rev>`, and `<path>`.
    pub fn parse(raw: &str) -> Result<Self, FormatError>;

    /// Resolves `relative_path` against this `HfUrl`'s parent directory.
    /// Structurally validates `self.base_url == "https://huggingface.co"` and `self.object_path`
    /// (`[datasets|spaces, ] <org>, <repo>, "resolve", <rev>, <path_segments...>`, `path_segments.len() >= 1`),
    /// validates `relative_path` via `validate_relative_pack_path` PLUS the `HfUrl` segment/character
    /// rules (rejecting ASCII control chars, ASCII whitespace, `?`, `#`, percent-encoded dot
    /// segments `%2e`/`%2e%2e`/`.%2e`/`%2e.`, and encoded slashes/backslashes `%2f`/`%5c`), joins onto
    /// the parent path, and re-validates via `url::Url::parse` (`parsed.as_str() == https_url`).
    pub fn resolve_sibling(&self, relative_path: &str) -> Result<Self, FormatError>;
}

/// Resolves a Hugging Face bearer token from `explicit_token`, falling back to `HF_TOKEN`, then
/// `HUGGING_FACE_HUB_TOKEN`, trimming whitespace and ignoring empty/whitespace-only values so
/// `HF_TOKEN=""` falls through cleanly to `None`.
pub fn resolve_hf_bearer_token(explicit_token: Option<&str>) -> Option<String>;
```

### Steps
1. **`crates/format/Cargo.toml`:**
   - Extend `object_store = ["dep:object_store", "dep:url"]` and add `url = { workspace = true, optional = true }`.
2. **Implement dedicated `HfUrl` validators & methods in `crates/format/src/object_store_io.rs`:**
   - Constant `const HF_BASE_URL: &str = "https://huggingface.co";`.
   - Private helper `fn validate_hf_segment(seg: &str) -> Result<(), FormatError>`:
     * Reject empty segment (`seg.is_empty()`).
     * Reject any character where `c.is_ascii_control() || c.is_ascii_whitespace() || matches!(c, '\\' | '?' | '#')`.
     * Reject literal `"."` / `".."` AND any segment whose `to_ascii_lowercase()` is `"%2e"`, `"%2e%2e"`, `".%2e"`, or `"%2e."` (preventing WHATWG URL dot-collapsing traversal!).
   - Private helper `fn validate_resolved_hf_https_url(https_url: &str, object_path: &str) -> Result<(), FormatError>`:
     * Parse via `let parsed = url::Url::parse(https_url).map_err(|_| FormatError::Corrupt { reason: "invalid resolved huggingface https url" })?;`.
     * Verify `parsed.scheme() == "https"`, `parsed.host_str() == Some("huggingface.co")`, `parsed.username().is_empty()`, `parsed.password().is_none()`, `parsed.port().is_none()`, `parsed.query().is_none()`, `parsed.fragment().is_none()`, `parsed.path() == format!("/{object_path}")`, AND `parsed.as_str() == https_url` (guaranteeing zero silent stripping, encoding drift, or dot-segment collapsing!).
   - `HfUrl::parse(raw)`:
     1. Strip exact `"hf://"` prefix (reject otherwise with `FormatError::Corrupt { reason: "hf url must start with hf://" }`).
     2. Reject any character where `c.is_ascii_control() || c.is_ascii_whitespace() || matches!(c, '\\' | '?' | '#')` anywhere in the remainder (`FormatError::Corrupt`).
     3. Split by `'/'`: check whether segment 0 is `"datasets"` or `"spaces"` (bucket prefix `Some(seg0)`) vs model repo (`None`).
     4. Extract `org` (`validate_hf_segment(org)?` AND `!org.contains('@')`), `repo_and_rev` (split once on `'@'`: `validate_hf_segment(repo)?`; if `'@'` present, `validate_hf_segment(rev)?` and `!rev.contains('@')`; else `rev = "main"`), and remaining `path_segments` (must be non-empty; call `validate_hf_segment(seg)?` on every segment — note: `HfUrl::parse` validates segments directly with `validate_hf_segment`, independent of `validate_relative_pack_path`'s `MAX_PACK_PATH_BYTES` / drive-prefix checks).
     5. Build `base_url = HF_BASE_URL.to_owned()`, `object_path =` `[<bucket>/]<org>/<repo>/resolve/<rev>/<path>`, and `https_url = format!("{base_url}/{object_path}")`.
     6. Call `validate_resolved_hf_https_url(&https_url, &object_path)?` and return `Ok(HfUrl { base_url, object_path, https_url })`.
   - `HfUrl::resolve_sibling(&self, relative_path)`:
     1. Require `self.base_url == HF_BASE_URL` (else `FormatError::Corrupt { reason: "invalid hf base_url" }`).
     2. Structurally validate `self.object_path`: split on `'/'` into `segs: Vec<&str>`; if `segs.first()` is `Some(&"datasets" | &"spaces")`, set `idx = 1`, else `idx = 0`. Require `segs.len() >= idx + 5` (i.e. `<org>`, `<repo>`, `"resolve"`, `<rev>`, plus at least 1 file segment!), `segs[idx + 2] == "resolve"`, `!segs[idx].contains('@')`, `!segs[idx + 1].contains('@')`, `!segs[idx + 3].contains('@')`, and `validate_hf_segment(seg)?` on EVERY segment in `segs` (handling paths inside a literal `resolve/` subdirectory cleanly without ambiguity!).
     3. Validate `crate::format::validate_relative_pack_path(relative_path)?`, AND for every `seg` in `relative_path.split('/')`, call `validate_hf_segment(seg)?` AND reject any `seg` whose `to_ascii_lowercase()` contains `"%2f"` or `"%5c"` (defense-in-depth against encoded path separators from untrusted `.cetra` `pack_paths`, while `HfUrl::parse` still permits `%2F` in `<rev>` such as `refs%2Fpr%2F1`).
     4. Drop the last segment of `segs` (`parent = segs[..segs.len() - 1].join("/")`), build `object_path = format!("{parent}/{relative_path}")` and `https_url = format!("{}/{object_path}", self.base_url)`, call `validate_resolved_hf_https_url(&https_url, &object_path)?`, and return `Ok(HfUrl { base_url: self.base_url.clone(), object_path, https_url })`.
3. **Implement `resolve_hf_bearer_token` in `crates/format/src/object_store_io.rs`:**
   - Define pure private helper `fn resolve_hf_bearer_token_from(explicit_token: Option<&str>, hf_token: Option<&str>, legacy_token: Option<&str>) -> Option<String>` that iterates `[explicit_token, hf_token, legacy_token]`, trims each `Some(s)`, and returns the first non-empty owned `String` (or `None`).
   - `resolve_hf_bearer_token(explicit_token)` reads `std::env::var("HF_TOKEN").ok()` and `std::env::var("HUGGING_FACE_HUB_TOKEN").ok()` and delegates to `resolve_hf_bearer_token_from` — letting unit tests cover every precedence and whitespace edge case with **ZERO `std::env::set_var` calls** (which is `unsafe` in Rust 2024 under `unsafe_code = "deny"`!).
4. **`crates/format/src/lib.rs`:**
   - Add `HfUrl` and `resolve_hf_bearer_token` to the `#[cfg(feature = "object_store")] pub use object_store_io::{...};` re-export.

### Tests
- `object_store_io::tests::hf_url_parse_case_preservation_and_sibling_resolution`: verifies:
  - `hf://datasets/OpenAssistant/oasst2/dir/part.cetra` preserves exact mixed case (`OpenAssistant`, `oasst2`) and defaults rev to `main`,
  - `@rev` branches, commit SHAs (`hf://datasets/Org/Repo@v1.2/sub/f.cetra`), and percent-encoded `<rev>` (`hf://datasets/Org/Repo@refs%2Fpr%2F1/part-0.cetra`, also verifying `object_store::path::Path::parse(&hf.object_path)` matches `hf.object_path` verbatim and works with `ObjectStorePackResolver::for_cetra_location`),
  - `hf://spaces/Org/Space/f.cetra` and `hf://Org/Model/f.cetra` (model URL without `datasets/`),
  - file inside a subdirectory literally named `resolve/` (`hf://Org/Repo/resolve/sub/part.cetra`) parses and resolves siblings cleanly,
  - root-in-repo file (`hf://Org/Model/part.cetra`) sibling resolution to `<uuid>.ctpk` and multi-segment `"packs/p0.ctpk"`,
  - rejection (`Err(FormatError::Corrupt { .. })`) of non-`hf://`, empty `<org>`/`<repo>`/`<rev>`/`<path>`, double `@`, `.` / `..`, **percent-encoded dot segments (`%2e`, `%2E`, `%2e%2e`, `.%2e`, `%2e.`)**, backslashes, NUL bytes, **ASCII control chars (`\r`, `\n`, `\t`)**, **raw ASCII spaces**, `?query`, `#fragment` in both `parse` and `resolve_sibling`, plus encoded separators (`%2f`, `%2F`, `%5c`, `"%2e%2e%2fother"`) in `resolve_sibling`,
  - `resolve_sibling` rejecting manually constructed `HfUrl` with bad `base_url` (e.g. `"https://evil@huggingface.co"`, `"https://huggingface.co:8443"`, `"https://huggingface.co/"`) or bad `object_path` (missing `<org>/<repo>`, empty `<rev>`, `..` in parent),
  - `resolve_hf_bearer_token(Some("  hf_explicit  ")) == Some("hf_explicit".to_owned())` (public entrypoint) AND `resolve_hf_bearer_token_from` covering explicit override, `HF_TOKEN` fallback, `HUGGING_FACE_HUB_TOKEN` fallback, trimming, and empty/whitespace-only strings falling through to `None`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features object_store --lib`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-default-features --features object_store --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy` (or `cargo deny check bans licenses sources` offline)

### Commit
`feat(format): add case-preserving HfUrl (hf://) parser and token resolver under object_store`

---

## Implementation amendments

Recorded after implementation (branch `cf/m2b-pack-machines-and-steppers`).

- **No-default test runs dropped from Done When (user decision).** `cargo nextest run -p cetra-format --no-default-features` (with or without `--features object_store`) does not compile at `84b1712`: about 800 errors in existing test modules (`codec/`, `payload/`, `reader/`, `format.rs`, `sans_io/scan.rs`, …) use writer-only items without a `write` cfg. None come from this milestone's code. The user chose to drop the two no-default `nextest` lines from Phases 2c-2.1–2c-2.3 instead of gating those tests; the no-default library builds (`check-format-wasm`, `check-format-msrv`, `cargo check --no-default-features --features object_store --lib`) still run. The new non-`write` tests (`async_slice_reader_and_in_memory_pack_resolver_bounds`, `object_store_range_reader_empty_oob_errors_and_privacy`, `hf_url_parse_case_preservation_and_sibling_resolution`) therefore run only with default features.
- **Process.** Phases ran partly in parallel. The `HfUrl` / token part of 2c-2.3 was written in its own worktree while 2c-2.1 and 2c-2.2 were in progress, then merged on top of 2c-2.2. The `ObjectStorePackResolver::for_cetra_location` check of the 2c-2.3 test was added at the merge. 2c-2.2 ran in its own worktree cut from the 2c-2.1 commit.
- **2c-2.1.** The `NeedPackOpen` / `NeedRanges` I/O of the stream and take loops lives in one private helper used by both (same behaviour, cancel checked before and after each await). The tests build their own fixture, because `sans_io/scan_tests.rs`' builders are private to `sans_io`. Test names differ from the plan's two names; the plan's cases are split over several tests. The full-scan prefetch case uses an id lookup and `open_with_tail_hint(Some(1))`: with the default tail hint the retained tail covers the small fixture and no `NeedRanges` carries `prefetch_packs`.
- **2c-2.2.** `object_store` 0.13.2 with `default-features = false` still depends on `url`; the boundary check forbids only `tokio`, `reqwest`, `walkdir` and `rustls`. Turning off the default features removed no package from `Cargo.lock`, because `cetra-storage` enables `fs` and `aws`.
- **Code review (Sonnet, two reviewers, no Blocker or Major).** The fixes add two rules beyond the plan:
  - `HfUrl::parse` rejects `%2f` / `%5c` (any case) in `<org>`, `<repo>` and path segments, as `resolve_sibling` already did; `<rev>` may still hold `%2F` (`refs%2Fpr%2F1`).
  - `ObjectStorePackResolver::open_pack` rejects percent-encoded dot segments (`%2e`, `%2e%2e`, `.%2e`, `%2e.`, any case) in `relative_path`, so a store that decodes keys into URLs cannot climb out of the prefix.

  `check-format-boundary` now runs each `cargo tree` on its own line, so a failing `cargo tree` fails the recipe instead of passing an empty check.

  Kept as the plan specifies:
  - `fetch_ranges_for_target` returns `Corrupt` for an unopened pack; the sync drivers return `MissingPack`, but the machines never reach it.
  - `HfUrl` derives `Debug`; it prints the repo path, which holds no payload or secret.
  - `resolve_hf_bearer_token` trims only the ends; a token with inner control characters is left to the HTTP layer.
