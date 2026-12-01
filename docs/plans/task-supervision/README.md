# Background-task supervision (D198)

Today a panic in one of `cetra serve`'s long-lived tasks kills that task alone. The process keeps running, and `/healthz` and `/readyz` stay green. A dead WAL writer refuses every append with 503 "shutting down". A dead flush task fills the memtable until ingest answers 503 "busy". A dead alert loop means no alert ever fires again. In the same way, the sticky storage failures of D-R-6 only turn `/healthz` red, which only Kubernetes acts on. This plan makes `cetra serve` exit with code 1 when a component that only a restart can fix has failed. Every other long-lived loop is restarted alone after a panic, with a backoff and a metric.

**Prerequisites:** none. The plan branches from `origin/main` at `9207b30` or later.

**Read first:**
- `docs/mvp-decisions.md` D198, D-R-6, D-N-35, D-N-30, D-N-29, D-R-17, D-I-12.
- `docs/spec/12-operations.md` § Process lifecycle and § Self-monitoring. `docs/spec/03-storage.md` § 1 (the WAL writer, "Write errors are final") and § 10 (the failure table).
- `crates/server/src/serve.rs`: `run`, `bind_inner` (the task spawns, from `let mut tasks = vec![`), the `spawn_*` functions after it, `Running`, `Running::shutdown`, `drain`.
- `crates/server/src/http/health.rs`: `sticky_failures`, `healthz`, `failed_checks`, and the test helper `clear`.
- `crates/server/src/observability/debug_info.rs`: `HealthView`, `StatsView`, and their `From` impls.
- `crates/storage/src/lib.rs`: `StorageHealth`, `StorageStats`, `Storage::open`, `Storage::health`, `Storage::stats`, `Storage::flush_now`, `Storage::shutdown`, `finish_flushes`.
- `crates/storage/src/counters.rs`: `snapshot`.
- `crates/storage/src/error.rs`: `FlushNowError`.
- `crates/storage/src/wal/writer.rs`: `WriterExit`, `WriterShared`, `spawn`, `run` (from `hooks.pause(HookPoint::AfterWalSync)` to the acks), `insert_all`, `WalWriterHandle::shutdown`, `send_encoded`, `fail_group`.
- `crates/storage/src/flush.rs`: `spawn`, `FlushHandle`, `run`, `flush_once`.
- `crates/storage/src/compaction/task.rs`, `crates/storage/src/gc.rs` and `crates/storage/src/disk.rs`: each module's `spawn`.
- `crates/storage/src/hooks.rs`: the whole file.
- `crates/server/src/telemetry.rs`: the module doc, `refresh_storage_counters`, the `checks` array of `StorageCheck`, `TableLabel`.
- `crates/server/src/eval/mod.rs`: `spawn`, `EvalTasks`. `crates/server/src/alerts/mod.rs`: `spawn_loops`.
- `website/src/content/docs/docs/self-hosting/monitoring.md`: § Health endpoints, § The metrics, § Alert examples.

## What it is, and what it is not

**When it is done:**
- **Fatal failures exit the process.** `cetra serve` exits with code 1 after its normal graceful shutdown when any of these happens:
  - a WAL writer fails (an I/O error as today, or now a panic);
  - a flush task panics;
  - a local object fsync fails;
  - a catalog commit fails;
  - one of the four listeners (HTTP, OTLP/HTTP, OTLP/gRPC, metrics) stops.

  The error on stderr names the failed component. The storage causes are also named by `/healthz`, `/readyz` and `cetra_storage_failed{check}` from the moment they are set. A stopped listener is reported only by the exit.
- **Other loops restart alone.** A panic in any other long-lived loop (the list is in phase S2, plus storage's compaction, GC and disk monitor) restarts that loop alone:
  - after a backoff of 1 s that doubles to at most 5 min, and goes back to 1 s once the loop has run 10 min without a panic;
  - with an ERROR log `background task panicked; restarting` and the fields `task` and `restart_in_ms`;
  - with `cetra_task_restarts_total{task="<name>"}` incremented.
- **No flush takes a half-updated memtable.** A panic while the memtable lock is held (in the WAL writer or anywhere else) poisons the lock, and a panic of the writer task sets a flag. Either one means the memtable may be half-updated, so from then on no flush takes from that table's memtable. The check is made under the lock, right before the take, so no window is left.
  - A flush that took its view before the panic may still commit it. That view's rows are all below the failed group, so it is safe. If that commit fails, the attempt is not retried.
  - The restart replays the WAL, which holds every acknowledged row.
  - Until the exit, queries may also see rows of the half-updated memtable.

**Out of scope:**
- **Not supervised:**
  - The admin socket's accept loop: its per-connection work already runs in its own tasks.
  - The heartbeat and crash-report senders, the PostHog worker, the self-monitoring OTLP exporter (`observability/otlp.rs`) and the crash layer's writer thread (`observability/crash/layer.rs`). Their death costs only telemetry to us or to the operator. The PostHog worker and the exporter own their queue's receiver, so they cannot be restarted.
- **Not in this repo:** the restart and crash-loop alerts on our cloud cells. They belong to cetra-control (track Q), which gets the metric name from this plan.
- **Unchanged:**
  - The panic strategy stays unwind (spec 12 § Packaging).
  - Mutex poisoning stays as it is, with one addition: every production lock still uses `PoisonError::into_inner`, but the memtable's poisoned state also stops its flushes (above).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D198 | Fatal failures exit with code 1 after a graceful shutdown. Every other loop is restarted after a panic, with a backoff, an ERROR log and `cetra_task_restarts_total{task}`. Rejected: `panic = "abort"`, `/healthz` only, and exiting on every panic. |
| D-R-6 | Sticky storage failures, cleared only by a restart. |
| D-N-35 | `/healthz` fails on the sticky failures. D198 amends it: the process now exits as well. |
| D-N-29 | Metric labels come from fixed sets only. Task names are `&'static str` constants in the code. |
| D-R-17, D-I-12 | The existing `catch_unwind` boundaries (decoder, eval job, issue candidate, query worker) stay. |

**The user's answers (2026-12-01):**
- A dead critical task: exit non-zero.
- A dead degrading task: restart that task.
- The sticky storage failures: exit too.

**Coordinator choices, not product questions:**
- The process notices a fatal failure by polling once a second. There is no new notification API.
- A loop that keeps panicking keeps retrying at the 5-minute cap. It does not stop, and it does not fail `/readyz`, because a dead retention loop must not take the server out of rotation. The metric is how it gets noticed.
- After a writer panic, no new flush starts for that table, so a half-updated memtable never becomes a file (cold review M1). A memtable insert error in `insert_all` gets the same treatment (fourth cold review): it can leave part of a group in the memtable, and `discard_unacked` only truncates the WAL, so until now those never-acknowledged rows could still be flushed.
- A caught panic still goes through the panic hook, so with `telemetry.crash_reports` on it still produces a crash report, deduplicated per location and hour (D-TL-12).
- The server's `cetra_task_restarts_total` series appear after their first restart. The three storage series appear at 0 from the first scrape, because they come from `StorageStats`. `monitoring.md` lists every task name.

## Versions

There are no new dependencies. Two existing ones change:
- `crates/storage/Cargo.toml` gains a dev-dependency `tokio = { workspace = true, features = ["test-util"] }`, for `start_paused` in its tests. It is the workspace's tokio (1.54 in the root `Cargo.toml`) with one more feature.
- `futures` (for `FutureExt::catch_unwind`) is already a dependency of `cetra-storage` and `cetra-server`.

## Phases and dependencies

```
S1 (storage) ──▶ S2 (server loops) ──▶ S3 (fatal exit, docs)
```

The phases run in this order, one at a time. S2 uses S1's `spawn_restarting`. S2 and S3 both edit `serve.rs` and `telemetry.rs`.

| Phase | Edits |
|---|---|
| S1 | `crates/storage/Cargo.toml`, `crates/storage/src/supervise.rs` (new), `crates/storage/src/lib.rs`, `crates/storage/src/counters.rs`, `crates/storage/src/error.rs`, `crates/storage/src/hooks.rs`, `crates/storage/src/wal/writer.rs`, `crates/storage/src/flush.rs`, `crates/storage/src/compaction/task.rs`, `crates/storage/src/gc.rs`, `crates/storage/src/disk.rs`, the storage unit-test files next to the existing hook tests, `docs/spec/03-storage.md`; and, only to keep `cetra-server` compiling, `crates/server/src/observability/debug_info.rs` and `crates/server/src/http/health.rs` (the test helper `clear` only) |
| S2 | `crates/server/src/serve.rs`, `crates/server/src/telemetry.rs`, `crates/server/src/alerts/mod.rs`, `crates/server/src/eval/mod.rs`, `crates/server/src/assistant/mod.rs`, `crates/server/src/agent_context.rs` |
| S3 | `crates/server/src/serve.rs`, `crates/server/src/http/health.rs`, `crates/server/src/telemetry.rs`, `crates/cli/src/main.rs`, `docs/spec/12-operations.md`, `website/src/content/docs/docs/self-hosting/monitoring.md`, `CHANGELOG.md`, `docs/mvp-decisions.md` (only the D-N-35 row) |

**Rules for every phase:**
- Builds and tests run on `ssh macbook-m4-vm`, in the session's own checkout of this branch.
- Run only the touched tests and clippy for the touched crates. The full `just check` runs once, by the coordinator, after S3.
- Never use `--all-features` on the whole workspace while other agents run.

---

## Phase S1: storage

**Goal:**
- A panic in a WAL writer or a flush task becomes a sticky storage failure.
- A writer panic stops its table's flushes.
- Compaction, GC and the disk monitor restart after a panic.
- A shared `spawn_restarting` helper is exported for the server.

**Edit:** only the S1 files in the table above.

**Contracts:**

```rust
// crates/storage/src/supervise.rs
//! Restarting a background loop after a panic (D198).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt as _;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The first wait before a restart.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait before a restart.
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A run at least this long resets the wait to [`FIRST_BACKOFF`].
pub const HEALTHY_AFTER: Duration = Duration::from_secs(600);

/// Spawns `make()` and runs it again after each panic, waiting [`FIRST_BACKOFF`] first and
/// doubling the wait up to [`MAX_BACKOFF`]. A run that lasted [`HEALTHY_AFTER`] or more resets
/// the wait. A normal return ends the task. When `stop` is given, a stop (`true`, or its sender
/// dropped) during a wait ends the task instead of restarting it. A panic in `make` itself
/// counts as a panic of the run. `on_restart` runs once per panic, before the wait. `task` is a
/// fixed name (D-N-29); the panic message is never logged.
pub fn spawn_restarting<F, Fut>(
    task: &'static str,
    stop: Option<watch::Receiver<bool>>,
    on_restart: impl Fn() + Send + Sync + 'static,
    make: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static;
```

- `StorageHealth` gains two fields, placed after `scores_wal_failed`:

  ```rust
  /// The spans flush task panicked. Until a restart nothing is flushed (D198).
  pub spans_flush_failed: bool,
  /// The scores flush task panicked. Until a restart nothing is flushed (D198).
  pub scores_flush_failed: bool,
  ```

- `StorageStats` gains one field (last), and the crate gains its constant:

  ```rust
  /// Restarts after a panic, in the order of [`STORAGE_TASKS`].
  pub task_restarts: [u64; 3],
  ```

  ```rust
  // crates/storage/src/lib.rs
  /// The supervised storage loops, in the order of `StorageStats::task_restarts` (D198).
  pub const STORAGE_TASKS: [&str; 3] = ["compaction", "gc", "disk_monitor"];
  ```

- `WriterShared` gains, after `failed`:

  ```rust
  /// The writer task panicked (D198). Also sets `failed`. The memtable may be half-updated,
  /// so the flush task takes nothing from it any more; the restart replays the WAL.
  panicked: AtomicBool,
  ```

  It also gains:

  ```rust
  /// The memtable may be half-updated: the writer task panicked, or a panic poisoned the
  /// memtable lock (D198). The flush task takes nothing from it once this is true.
  pub(crate) fn panicked(&self) -> bool {
      self.panicked.load(Ordering::Acquire) || self.memtable.is_poisoned()
  }
  ```
- `FlushNowError` gains, after `WriterFailed`:

  ```rust
  /// The flush task stopped after a panic; nothing more will flush (D198).
  #[error("the {table} flush task has failed")]
  FlushFailed {
      /// `spans` or `scores`.
      table: &'static str,
  },
  ```

- `HookPoint` gains `CompactionPass`, test-only like `CatalogFsync`:
  - `#[cfg(test)]` on the variant;
  - doc: "At the start of a background compaction pass, in the loop task";
  - `COUNT` becomes 30 and its `index` is 29.

**Steps:**
1. **Write `supervise.rs`** with the contract above, and add `pub mod supervise;` to `lib.rs`. The body is one `tokio::spawn(async move { … })` holding this loop:
   1. `let mut make = make; let mut backoff = FIRST_BACKOFF;`
   2. Loop:
      1. `let started = Instant::now();`
      2. `let outcome = match std::panic::catch_unwind(AssertUnwindSafe(&mut make)) { Ok(future) => AssertUnwindSafe(future).catch_unwind().await, Err(payload) => Err(payload) };`
      3. `Ok(())`: return.
      4. `Err(payload)`: `drop(payload)` without reading it.
      5. If `started.elapsed() >= HEALTHY_AFTER`, set `backoff = FIRST_BACKOFF`.
      6. With `Some(stop)`: return if `*stop.borrow()` is already true, before counting or logging, since no restart follows (code review m5).
      7. Call `on_restart()`.
      8. `tracing::error!(task, restart_in_ms = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX), "background task panicked; restarting");`
      9. With `Some(stop)`: `tokio::select!` the sleep against `stop.wait_for(|stopped| *stopped)`; a stop, or an `Err` from `wait_for` (the sender was dropped), returns. With `None`: `tokio::time::sleep(backoff).await`.
      10. `backoff = (backoff * 2).min(MAX_BACKOFF);`

   It uses `tokio::time::Instant` and `tokio::time::sleep`, so tests can pause time.
2. **Add a panic seam to `hooks.rs`.**
   - The test `Hooks` gets `panic_at: Mutex<HashSet<HookPoint>>` and `pub(crate) fn panic_at(&self, point: HookPoint)`. Its doc: "The next [`Self::pause`] on `point` panics, once."
   - In the test `pause`, right after the `abort_at` block: if `lock(&self.inner.panic_at).remove(&point)`, then `panic!("injected panic at {point:?}")`.
   - Add `HookPoint::CompactionPass` as in the contract. The production `Hooks` is unchanged.
3. **WAL writer (`wal/writer.rs`).**
   - Add `panicked` to `WriterShared` (initialised `false` in `spawn`) and its getter.
   - In `spawn`, replace `tokio::spawn(run(params, rx, rotate_rx, task_state))` with a task that:
     1. keeps `let table = params.table;` and a clone of the `Arc<WriterShared>`;
     2. awaits `AssertUnwindSafe(run(…)).catch_unwind()`;
     3. on `Err`: stores `true` in `panicked`, then in `failed` (both `Ordering::Release`), then logs `tracing::error!(table = table.name(), "WAL writer panicked; appends are refused until a restart")`.
   - In `insert_all`, when `memtable.insert` returns `Err`, store `true` in `panicked` (`Ordering::Release`) before returning the error, while the guard is still held. The memtable may hold part of the group, so the same no-flush rule applies. There is no seam to inject an insert error, so this line has no test of its own; the poison test covers the rule it triggers.
   - `WalWriterHandle::shutdown` is unchanged: a caught panic now ends the task with `Ok(())`, `failed()` is true, so it returns `WriterExit::Failed`.
   - Change `WriterExit::Panicked`'s doc to "The task was cancelled or aborted; a panic is caught and reported as `Failed` (D198)". The variant stays: `JoinError` still reaches it on cancellation.
   - Reword `StorageError::WriterPanicked` in `error.rs` the same way: its doc becomes "The {table} WAL writer task was cancelled or aborted", and so does its message. Keep the variant name.
   - Known race, accepted: a request that finds the channel closed before the flag is set gets `ShuttingDown`. That is also a 503.
4. **Flush task (`flush.rs`).**
   - `FlushHandle` gains `failed: Arc<AtomicBool>` and `pub(crate) fn failed(&self) -> bool`.
   - In `spawn`, the spawned future awaits `AssertUnwindSafe(work).catch_unwind()`. On `Err` it sets `failed` (`Ordering::Release`) and logs `tracing::error!(table = start_table.name(), "flush task panicked; nothing is flushed until a restart")`. `start_table` is copied from `start.table` before the move.
   - **Two checks, both needed:**
     - In `flush_once`, inside the block that holds the memtable lock, right after taking it and before `flush_due`: `if params.shared.panicked() { return Ok(None); }`. Because the check is under the lock, a panic that poisoned the lock is always seen, with no window between a check and the take (third cold review, M1).
     - In `run`, as the first statement of the loop body: `if params.shared.panicked() { pre_prepared = None; let _ = params.stop.wait_for(|stopped| *stopped).await; break; }`, with the comment "After a panic with the memtable half-updated, no flush starts (D198). Wait for the stop." Without this check, an `Ok(None)` from `flush_once` sends `run` to `wait_until_due`, which returns at once while the memtable is due, so the task would spin without yielding (second cold review, B1). Every branch of the loop comes back to this check.
   - The `break` drops `truncate_in_flight`'s `AbortOnDrop`, which aborts an in-flight WAL truncation. That is intended: it is the same as a crash, and replay skips by `flushed_seq`. Do not join it first.
   - `finish_flushes` is unchanged. It already tolerates a finished task, and the rows stay in the WAL.
5. **`Storage::health`** fills `spans_flush_failed` from `self.spans_flush.failed() || self.spans.shared().panicked()`, and `scores_flush_failed` the same way. So a lock poisoned outside the writer, which stops the flushes without failing the WAL, is still a sticky failure, and the process exits (S3).
6. **`Storage::flush_now`**: in the poll loop, right after the `WriterFailed` check, add `if flush.failed() || self.writer(table).shared().panicked() { return Err(FlushNowError::FlushFailed { table: table.name() }); }`, with the handle chosen inline: `let flush = match table { Table::Spans => &self.spans_flush, Table::Scores => &self.scores_flush };`. Without this it would wait out its whole timeout.
7. **Compaction, GC and the disk monitor.**
   - In each module's `spawn`, move the loop body into a `move || { …clones…; async move { the existing loop } }` factory. Pass it to `crate::supervise::spawn_restarting` with:
     - the name from `STORAGE_TASKS`;
     - `Some(stop.clone())`, the `watch::Receiver` the loop already selects on;
     - an `on_restart` that does `restarts[i].fetch_add(1, Ordering::Relaxed)`.
   - **What the factories capture:**
     - Compaction clones its `Arc`s, and `MediaGc` (which is `Clone`).
     - GC wraps `GcStart` in an `Arc` once in `spawn`, outside the factory, and calls `gc_tick(&start, …)` through it.
     - Production `Hooks` is `Copy`. Copy it rather than calling `.clone()`, which trips `clippy::clone_on_copy` in non-test builds. Where a clone is unavoidable, use the same `#[allow]` that `flush.rs` uses for that reason.
   - The loop-local state (the interval, `next_media`, `measuring_ok`, `was_low`) is re-created inside the factory. That is what a restart means.
   - In the compaction loop, call `compactor.hooks.pause(HookPoint::CompactionPass)` under `#[cfg(test)]`, as the first statement of the tick branch and of the `l0_notify` branch, before the pass. The field is `pub(super)` in `compaction::job`, so `task.rs` reaches it. Import `HookPoint` in `task.rs` under `#[cfg(test)]`, since the variant is test-only.
   - Each handle keeps its `JoinHandle` field exactly as today, so `stop_and_wait`, `abort` and shutdown are unchanged.
8. **Restart counters.**
   - `Storage` gets `task_restarts: Arc<[AtomicU64; 3]>`, created in `Storage::open` before the three spawns and passed to each `spawn`. This adds a parameter to the three `spawn` functions.
   - `counters.rs` `snapshot` sets `task_restarts: [0; 3]`. `Storage::stats` overwrites it with `load(Ordering::Relaxed)` of each counter, the way it fills `wal_bytes`.
9. **Keep `cetra-server` compiling:**
   - `debug_info.rs`: `HealthView` gains `spans_flush_failed` and `scores_flush_failed`, and `StatsView` gains `task_restarts: Vec<u64>` (converted with `.into()` like `wal_bytes`). Update both destructurings, and the `StatsView` and `HealthView` literals in its test helper `sample()`. The debug bundle shows them.
   - `health.rs` test helper `clear`: add the two fields as `false`.
   - No other server change in S1.
10. **Spec 03.**
    - § 1 and the sticky-failure rows of the § 10 failure table: a writer panic is a WAL failure. After it, no new flush starts for that table (a check under the memtable lock also stops flushes after a panic poisoned it; a flush past its take may still commit, and a failed one is not retried), and the restart replays the WAL. A flush-task panic is a new sticky failure, "spans flush" or "scores flush". A writer panic or a poisoned memtable lock also sets the flush failure, so a writer panic shows as both.
    - Compaction, GC and the disk monitor restart after a panic (D198).

**Tests** (unit tests in the crate, next to the existing `hooks` tests; find them with `rtk proxy grep -rn "arm_fail(HookPoint" crates/storage/src`). The storage tests use `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` like their neighbours; only the `supervise` tests use paused time:
- **`supervise` tests**, with `#[tokio::test(start_paused = true)]` and a closure that counts its calls in an `Arc<AtomicUsize>` and panics on chosen runs:
  - `a_panicking_task_restarts_after_the_backoff`: the first run panics; the second starts after 1 s, not before; `on_restart` ran once.
  - `the_backoff_doubles_up_to_the_cap`: eleven runs that panic at once are followed by waits of 1, 2, 4, 8, 16, 32, 64, 128, 256, 300 and 300 s.
  - `the_backoff_resets_after_a_healthy_run`: run 1 panics at once and is followed by a 1 s wait. Run 2 panics at once: 2 s. Run 3 sleeps 601 s, then panics: 1 s.
  - `a_panic_in_make_is_restarted`: `make` itself panics on its first call; it is called again after 1 s.
  - `a_normal_return_ends_supervision`: the `JoinHandle` completes and `make` ran once.
  - `a_stop_during_the_backoff_ends_supervision`: send `true` during the wait; the task ends and `make` is not called again.
  - `a_dropped_stop_sender_ends_supervision`.
  - `a_panic_after_the_stop_is_not_counted`: send `true`, then let the run panic; the task ends, `on_restart` never ran, and `make` ran once.
- **Storage tests:**
  - `a_wal_writer_panic_is_a_wal_failure`: open with a config whose flush `max_age` and `max_bytes` never make the memtable due during the test, like the flush tests' `config()` in `flush.rs`. `panic_at(HookPoint::BeforePublish)`, append a batch.
    - The append returns `Err(AppendError::WalFailed)` or `Err(AppendError::ShuttingDown)`.
    - `health()` reports both `spans_wal_failed` and `spans_flush_failed`, so `/healthz` names two causes for one panic.
    - `health().spans_wal_failed` becomes true (poll for at most 2 s).
    - Later appends return `WalFailed`.
    - `flush_now` returns `WriterFailed`.
    - `shutdown()` returns `Err(StorageError::WalFailed { table: "spans" })` within 10 s (wrap it in `tokio::time::timeout`), so the flush task does not spin.
    - After shutdown, `catalog_rows(Table::Spans)` (the `#[cfg(test)]` helper in `lib.rs`) is 0.
    - A reopen replays the appended rows, and a query sees them.
  - `a_poisoned_memtable_stops_flushes`: with the same long-`max_age` config, append a batch, then poison the spans memtable lock by panicking while holding it on a plain thread (`let shared = Arc::clone(storage.writer(Table::Spans).shared()); std::thread::spawn(move || { let _guard = shared.memtable().lock(); panic!("poison") }).join()` returns `Err`).
    - `health().spans_flush_failed` is true, and `spans_wal_failed` is false.
    - `flush_now` returns `FlushFailed { table: "spans" }`.
    - `shutdown()` returns within 10 s, and `catalog_rows(Table::Spans)` is 0 afterwards.
    - A reopen replays the batch.
  - `a_flush_task_panic_is_sticky`: `panic_at(HookPoint::FlushAfterFreeze)`, append, then `flush_now` as the existing flush tests do.
    - That first `flush_now` returns `FlushFailed { table: "spans" }`, well before its timeout.
    - `health().spans_flush_failed` is true.
    - A second `flush_now` returns `FlushFailed { table: "spans" }` too.
    - The appended rows are read back after a reopen.
  - `compaction_restarts_after_a_panic`: `panic_at(HookPoint::CompactionPass)`, a short `compaction.interval`, and enough L0 files for a job, set up as the existing compaction hook tests do. Assert `stats().task_restarts[0] == 1`, and that a later pass compacts (the L0 count drops).

**Done when** (on macbook-m4-vm):
- `cargo clippy -p cetra-storage --all-targets -- -D warnings`
- `cargo check -p cetra-server --all-targets`
- `cargo nextest run -p cetra-storage --lib supervise`
- `cargo nextest run -p cetra-storage --lib <each new storage test name>`
- `cargo nextest run -p cetra-storage --lib hooks`

**Commit:** `Make writer and flush panics sticky and restart storage loops`

---

## Phase S2: restart the server's loops

**Goal:** every long-lived server loop runs under `spawn_restarting` and counts its restarts in `cetra_task_restarts_total{task}`, storage's included.

**Edit:** only the S2 files in the table above.

**Contracts:**
- **The metric:** `Telemetry` gains a `task_restarts: Family<TaskLabel, Counter>` field. It is registered on the `cetra` sub-registry as `task_restarts` (so it is encoded as `cetra_task_restarts_total`) with the help text `Background tasks restarted after a panic`.
- **The label:**

  ```rust
  /// `cetra_task_restarts_total` labels. `task` is a fixed name from S2's table or
  /// `cetra_storage::STORAGE_TASKS` (D-N-29).
  #[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
  pub(crate) struct TaskLabel {
      pub(crate) task: &'static str,
  }
  ```

  If prometheus-client 0.26 has no `EncodeLabelValue` for `&'static str`, use `String` built from the constant, and report it.
- **The counter call:**

  ```rust
  impl Telemetry {
      /// Counts one restart of `task` after a panic (D198).
      pub(crate) fn task_restarted(&self, task: &'static str);
  }
  ```

- **The shared `on_restart`,** in `serve.rs` and used from `serve.rs`, `alerts`, `eval`, `assistant` and `agent_context`:

  ```rust
  /// The `on_restart` of a supervised server loop: counts the restart (D198).
  pub(crate) fn count_restart(state: &AppState, task: &'static str) -> impl Fn() + Send + Sync + 'static {
      let state = state.clone();
      move || state.telemetry.task_restarted(task)
  }
  ```

- **Task names:**

  | Spawned by | Name | Stop |
  |---|---|---|
  | `serve.rs` `spawn_prune` | `prune` | none |
  | `serve.rs` `spawn_purge` | `session_purge` | none |
  | `serve.rs` `spawn_last_used` | `last_used` | none |
  | `serve.rs` `spawn_deletions` | `deletions` | none |
  | `serve.rs` `spawn_retention` | `retention` | none |
  | `serve.rs` `spawn_usage` | `usage` | the usage stop (step 3) |
  | `serve.rs` `spawn_usage_prune` | `usage_prune` | none |
  | `serve.rs` `spawn_notices` | `notices` | none |
  | `serve.rs` `spawn_org_sso` | `org_sso` | none |
  | `serve.rs` `spawn_org_sso_recheck` | `org_sso_recheck` | none |
  | `serve.rs` `spawn_org_sso_saml_refresh` | `org_sso_saml_refresh` | none |
  | `serve.rs` `spawn_audit_purge` | `audit_purge` | none |
  | `serve.rs` `spawn_audit_stream` | `audit_stream` | none |
  | `assistant::spawn_expiry` | `assistant_expiry` | none |
  | `agent_context::spawn_agent_context_sweep` | `agent_context_sweep` | none |
  | `alerts` evaluation loop | `alert_evaluation` | none |
  | `alerts` delivery loop | `alert_delivery` | none |
  | `alerts` history-prune loop | `alert_history_prune` | none |
  | `eval::run_dispatcher` | `eval_dispatcher` | `Some(stop.clone())` |
  | `eval::run_janitor` | `eval_janitor` | same |
  | `eval::run_prune` | `eval_prune` | same |
  | `eval::run_flusher` | `eval_flusher` | same |
  | `eval::run_sweeper` | `eval_sweeper` | same |
  | `eval::run_backfills` | `eval_backfills` | same |
  | `issues::worker::run_workers` | `issue_workers` | same |
  | `issues::refit::run_refits` | `issue_refits` | same |
  | `eval::run_budget` | `eval_budget` | same |

**Steps:**
1. **Telemetry.**
   - Add `task_restarts`, `TaskLabel` and `task_restarted` to `telemetry.rs`.
   - Add a `storage_seen.task_restarts: [AtomicU64; 3]` next to the other `storage_seen` totals.
   - In `refresh_storage_counters`, advance each `STORAGE_TASKS[i]` series with the existing `advance` function from `stats.task_restarts[i]`.
2. **Add `count_restart`** to `serve.rs` as in the contract.
3. **Usage stop.** `spawn_usage` takes a `watch::Receiver<bool>` instead of the `oneshot::Receiver<()>`:
   - `Running.usage_stop_tx` becomes `Option<watch::Sender<bool>>`, created with `watch::channel(false)`.
   - `Running::shutdown` sends `true` where it sent `()`. A failed send is ignored, as today.
   - Inside the loop, the stop branch is `_ = stop.wait_for(|stopped| *stopped) => break`.
   - The flush still runs in the branch body, never cancelled mid-write (D-G-11). Keep that doc sentence.
4. **Convert every row of the table.**
   - Each `spawn_x(state…) -> JoinHandle<()>` keeps its signature. Its `tokio::spawn(async move { body })` becomes `cetra_storage::supervise::spawn_restarting(NAME, stop, count_restart(&state, NAME), move || x_loop(state.clone(), …))`, and `body` moves unchanged into a new `async fn x_loop(state: AppState, …)`.
   - The eval and alert loops already are `async fn`s or closures. Wrap them the same way, cloning `state`, `stop` and the `timing` values inside the factory.
   - Keep the restore-mode conditions exactly as they are.
5. **Leave alone:** the admin socket, the heartbeat, the crash sender, the PostHog worker and the four listeners. Add one comment above `let admin_socket = admin_socket::spawn(…)` naming D198 and the reason (see "Out of scope").
6. **The eval dispatcher's workers.** If the dispatcher panics, its `JoinSet` drops during the unwind and aborts its workers. Their jobs stay `running` until the janitor re-queues them (D-I-12). Add that sentence to `run_dispatcher`'s doc comment; nothing else changes.

**Tests** (no paused time with a real `AppState`: tokio auto-advances while sqlx waits; see the note at `telemetry.rs` on `eval_open`):
- `task_restarts_are_counted_and_rendered` (in `telemetry.rs`'s tests, beside `render_lists_the_base_metrics`): call `task_restarted("retention")` twice; the render contains `cetra_task_restarts_total{task="retention"} 2`.
- `storage_task_restarts_are_advanced_once`: call `refresh_storage_counters` with a `StorageStats` whose `task_restarts` is `[2, 0, 0]`, then again with the same value. `cetra_task_restarts_total{task="compaction"}` is 2.
- `count_restart_counts_on_the_state`: build a `TestApp` as the existing `telemetry.rs` tests do, call `count_restart(&state, "retention")()` once, and check the render shows the counter at 1.
- The existing usage-flush, eval-shutdown and alert-loop tests pass unchanged. Name any that needed a change in the report.

**Done when** (on macbook-m4-vm):
- `cargo clippy -p cetra-server --all-targets -- -D warnings`
- `cargo nextest run -p cetra-server telemetry::`
- `cargo nextest run -p cetra-server serve::`
- `cargo nextest run -p cetra-server eval::`
- `cargo nextest run -p cetra-server alerts::`
- `cargo nextest run -p cetra-server usage`

**Commit:** `Restart the server's background loops after a panic`

---

## Phase S3: exit on a fatal failure

**Goal:** `cetra serve` shuts down gracefully and exits with code 1 when a sticky storage failure is set or a listener has stopped. The metrics and docs say so.

**Edit:** only the S3 files in the table above.

**Contracts:**

```rust
// crates/server/src/serve.rs, a new ServeError variant (after `Serve`):
/// A component that only a restart fixes failed; the server shut down (D198).
#[error("{cause} failed; restart cetra")]
Fatal {
    /// A `http::health::sticky_failures` name or a listener name below. Never payload.
    cause: &'static str,
},

/// How often `Running::fatal` looks (D198).
const WATCH_EVERY: Duration = Duration::from_secs(1);

/// The listener names `Running::fatal` reports.
const HTTP_LISTENER: &str = "HTTP listener";
const OTLP_HTTP_LISTENER: &str = "OTLP/HTTP listener";
const OTLP_GRPC_LISTENER: &str = "OTLP/gRPC listener";
const METRICS_LISTENER: &str = "metrics listener";

/// The first fatal failure: a sticky storage failure (in `sticky_failures` order), then a
/// finished listener (HTTP, OTLP/HTTP, OTLP/gRPC, metrics). `None` while all is well.
fn fatal_cause(health: &StorageHealth, listeners: [(&'static str, bool); 4]) -> Option<&'static str>;

impl Running {
    /// Waits until [`fatal_cause`] returns a cause, checking every [`WATCH_EVERY`].
    async fn fatal(&self) -> &'static str;
}
```

The sticky names in `http/health.rs` become, in this order: `"spans WAL"`, `"scores WAL"`, `"spans flush"`, `"scores flush"`, `"object fsync"`, `"catalog"`.

`telemetry.rs`'s `StorageCheck` gains `spans_flush` and `scores_flush`, encoded as those strings like the existing variants.

**Steps:**
1. **`health.rs`.**
   - `sticky_failures` adds `spans flush` and `scores flush` after the two WALs, and becomes `pub(crate)` so `serve.rs` can call it.
   - `failed_checks` (the `/readyz` list) needs no change: it already extends its list with `sticky_failures`.
   - Update the module doc at the top of `health.rs`, which lists the checks.
2. **`telemetry.rs`.** Add the two `StorageCheck` variants, and in the `checks` array of the storage refresh add `(StorageCheck::spans_flush, health.spans_flush_failed)` and `(StorageCheck::scores_flush, health.scores_flush_failed)` after the WALs.
3. **`fatal_cause`** returns `sticky_failures(health).first().copied()`, otherwise the first listener whose `bool` is true.
4. **`Running::fatal`:** a loop on a `tokio::time::interval(WATCH_EVERY)` with `MissedTickBehavior::Skip`. On each tick:
   - a listener counts as finished when its handle `is_some_and(JoinHandle::is_finished)`;
   - the storage health is `self.state.as_ref()` → `.storage.health()`; when `state` is `None` (only after shutdown began), keep waiting;
   - return the cause when `fatal_cause` returns one.
5. **`run`:**

   ```rust
   let running = Box::pin(bind(config, ui)).await?;
   let mut shutdown = Box::pin(shutdown);
   let cause = tokio::select! {
       () = &mut shutdown => None,
       cause = running.fatal() => Some(cause),
   };
   match cause {
       None => running.shutdown().await,
       Some(cause) => {
           tracing::error!(cause, "a component failed that only a restart fixes; shutting down");
           // Keep listening for signals: the CLI's second signal still exits at once.
           tokio::spawn(shutdown);
           if let Err(error) = running.shutdown().await {
               tracing::error!(error = %error, "shutdown after a fatal failure");
           }
           Err(ServeError::Fatal { cause })
       }
   }
   ```

   `shutdown` is `Send + 'static`, so the boxed pin can be spawned. A listener that already stopped makes `drain` return a `Serve` error during this shutdown. That error is logged, and `Fatal` is what `run` returns.
6. **`crates/cli/src/main.rs` `annotate`:** add `ServeError::Fatal { .. } => "serving"`. The exit code is already 1 for any error (`async_main`).
7. **Spec 12 § Process lifecycle:**
   - Add a bullet **Supervision (D198)** stating the rule:
     - the fatal list;
     - the 1 s watch;
     - the same shutdown steps as on SIGTERM, then exit code 1. During that shutdown a first SIGTERM or SIGINT only arms the CLI's second-signal exit, and a second one exits at once with code 130;
     - after a writer panic, no new flush starts for that table;
     - the restart of every other loop, with its backoff, log and metric;
     - a caught panic still produces a crash report when crash reports are on;
     - the unsupervised tasks and why.
   - Update the `/healthz` and `/readyz` sentences with the two flush names, and say the process now also exits on those failures.
   - Update the D-N-35 row in `docs/mvp-decisions.md`: append "Amended by D198: the process also exits with code 1 on these failures."
8. **`monitoring.md`:**
   - **§ Health endpoints:**
     - the two new names, and that a writer panic shows as both the WAL and the flush failure;
     - cetra exits with code 1 on a failure that needs a restart, so the container or service manager must restart it. Name Compose's `restart: unless-stopped` (already in our files) and systemd's `Restart=on-failure`.
   - **§ The metrics:**
     - `spans_flush` and `scores_flush` join the `check` values of `cetra_storage_failed`;
     - a row for `cetra_task_restarts_total`, labelled `task`, listing every task name of S2's table and `STORAGE_TASKS`;
     - storage's series appear from the first scrape, and a server task's after its first restart.
   - **§ Alert examples:** one example rule on `increase(cetra_task_restarts_total[15m]) > 0`, in the style of the page's existing examples.
9. **`CHANGELOG.md` § `[Unreleased]`:**
   - **Changed:** "`cetra serve` exits with code 1 when a storage failure or a stopped listener needs a restart, instead of running on with ingest refused."
   - **Added:** "Background loops restart after a panic, counted in `cetra_task_restarts_total`."

**Tests:**
- `fatal_cause` unit tests:
  - `fatal_cause_is_none_when_all_is_well`.
  - `each_sticky_failure_is_fatal`: one case per field, each giving its name.
  - `sticky_failures_come_before_listeners`.
  - `each_finished_listener_is_fatal`: four cases.
- `the_server_reports_a_dead_http_listener` (in `serve.rs`'s tests, which bind a real server on port 0): `bind` a server and `abort()` the `serve` handle. `running.fatal()` returns `"HTTP listener"` within 3 s. `running.shutdown()` then returns `Err(ServeError::Serve(_))`, because `drain` reports the aborted task.
- `healthz_names_a_failed_flush`: in `health.rs`'s tests, `sticky_failures` with `spans_flush_failed: true` gives `["spans flush"]`.
- `storage_failed_lists_the_flush_checks`: in `telemetry.rs`'s tests, the render contains `cetra_storage_failed{check="spans_flush"} 0` and `cetra_storage_failed{check="scores_flush"} 0`.
- `the_configuration_reference_matches_the_loader` and the docs tests still pass. No config key changes.

**Done when** (on macbook-m4-vm):
- `cargo clippy -p cetra-server -p cetra-cli --all-targets -- -D warnings`
- `cargo nextest run -p cetra-server serve::`
- `cargo nextest run -p cetra-server health`
- `cargo nextest run -p cetra-server telemetry::`

The docs content is checked by the coordinator's final `just check`.

**Commit:** `Exit when a failure needs a restart`

---

## After S3 (coordinator)

- Run `just check` once on macbook-m4-vm.
- Run a Sonnet code review of S1–S3.
- Open one PR.
- Send cetra-control (track Q) the metric name `cetra_task_restarts_total{task}` and the exit behaviour, for its `CellRestarted` and task-restart alerts.
