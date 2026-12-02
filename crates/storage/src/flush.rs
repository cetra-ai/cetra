//! One flush task per table.
//!
//! The task freezes the active memtable, writes one level-0 Parquet file per
//! partition, commits those files, and truncates WAL segments the commit
//! covers. A failure before the commit keeps the frozen view and retries with
//! new file names. Truncation failure is remembered and retried without
//! writing the files again.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::BufWriter;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use cetra_column::{Batch, CancelToken, Column, DataType, FlatData, ScalarValue, Selection};
use cetra_core::ids::ProjectId;
use cetra_statam::{StatamFileMeta, TaskExecutor};
use futures::FutureExt as _;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tracing::Instrument as _;

use crate::QeRuntime;
use crate::anchor::{AnchorPlan, Anchors};
use crate::catalog::{Catalog, CatalogEdit, Committer, FileId, FileMeta, FileTable};
use crate::dedup;
use crate::deletion::{Tombstones, applicable, drop_covered_batch, to_tombstone_specs};
use crate::engine::WorkerPoolExecutor;
use crate::error::{FlushError, ObjectError};
use crate::hooks::{HookPoint, Hooks};
use crate::memtable::{FrozenView, MemBatch, Memtable, PartitionKey};
use crate::objects::{Objects, OutputTarget, discard_temp};
use crate::partials::partials_from_spans_batch;
use crate::projects::ProjectStates;
use crate::read_state::{Published, ReadState};
use crate::statam_io::{
    WriteParallelism, write_file_batch, write_file_batch_to_sink, write_file_batch_with_parallel,
};
use crate::wal::writer::{RotateError, WriterShared};
use crate::wal::{Table, truncate_segments};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How often an idle task looks for a memtable the size notify did not report.
///
/// The writer notifies only at `flush.max_bytes`. A smaller memtable still has
/// to start its age deadline.
const IDLE_POLL: Duration = Duration::from_millis(50);
/// Minimum batch bytes and rows for enabling parallel `write_threads` on a single-partition flush.
const LARGE_FLUSH_MIN_BYTES: usize = 16 * 1024 * 1024;
const LARGE_FLUSH_MIN_ROWS: usize = 16_384;

/// Unlinks a local temp file if dropped before ownership moves to [`LocalTempGuard`].
struct TempPathGuard(Option<PathBuf>);

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            discard_temp(&path);
        }
    }
}

/// RAII guard for a locally streamed temp file; closes `file` and unlinks `target.temp()`
/// on drop if the flush is discarded, retried, invalidated, or aborted before publish.
struct LocalTempGuard {
    inner: Option<(OutputTarget, crate::fs::File)>,
}

impl LocalTempGuard {
    fn new(target: OutputTarget, file: crate::fs::File) -> Self {
        Self {
            inner: Some((target, file)),
        }
    }

    fn take(&mut self) -> Option<(OutputTarget, crate::fs::File)> {
        self.inner.take()
    }

    #[cfg(test)]
    fn temp(&self) -> &std::path::Path {
        self.inner
            .as_ref()
            .expect("temp guard holds an unpublished file")
            .0
            .temp()
    }
}

impl Drop for LocalTempGuard {
    fn drop(&mut self) {
        if let Some((target, file)) = self.inner.take() {
            drop(file);
            discard_temp(target.temp());
        }
    }
}

enum PreparedPayload {
    Memory(Bytes),
    LocalTemp(LocalTempGuard),
}

#[cfg(test)]
impl PreparedPayload {
    fn read_bytes(&self) -> Bytes {
        match self {
            Self::Memory(bytes) => bytes.clone(),
            Self::LocalTemp(guard) => {
                Bytes::from(std::fs::read(guard.temp()).expect("read local temp file"))
            }
        }
    }
}

type WarmMeta = (FileId, Arc<StatamFileMeta>);

struct PreparedFile {
    meta: FileMeta,
    statam_meta: Arc<StatamFileMeta>,
    payload: PreparedPayload,
}

/// Files to stage and write, plus the `(traces, spans)` pairs for the commit.
///
/// `files` is in partition order; each spans file is immediately followed by
/// its traces file.
struct Prepared {
    files: Vec<PreparedFile>,
    sources: Vec<(FileId, FileId)>,
    /// Planned anchor changes, applied only after the commit succeeds.
    anchor_plan: Option<AnchorPlan>,
}

struct FlushParams {
    table: Table,
    dir: PathBuf,
    shared: Arc<WriterShared>,
    committer: Arc<Committer>,
    objects: Arc<Objects>,
    published: Arc<Published>,
    hooks: Hooks,
    max_bytes: u64,
    max_age: Duration,
    upload_concurrency: usize,
    /// Present only on the spans flush task.
    anchors: Option<Arc<Mutex<Anchors>>>,
    /// Shared query runtime providing `flush_workers` for large single-partition flushes.
    qe_runtime: Arc<QeRuntime>,
    stop: watch::Receiver<bool>,
    notify: Arc<Notify>,
}

/// What one flush task needs. Split out so `spawn` stays under the argument limit.
#[derive(Debug)]
pub(crate) struct FlushStart {
    /// Table this task flushes.
    pub table: Table,
    /// WAL directory for `table`.
    pub dir: PathBuf,
    /// Writer state, including the memtable and the size notify.
    pub shared: Arc<WriterShared>,
    /// Catalog writer. Shared with the other table's task.
    pub committer: Arc<Committer>,
    /// Where the Parquet files are written.
    pub objects: Arc<Objects>,
    /// Published memtables and catalog.
    pub published: Arc<Published>,
    /// Pause and fault points.
    pub hooks: Hooks,
    /// `flush.max_bytes`.
    pub max_bytes: u64,
    /// `flush.max_age`.
    pub max_age: Duration,
    /// `flush.upload_concurrency`.
    pub upload_concurrency: usize,
    /// The spans task's anchor state. `None` for scores.
    pub anchors: Option<Arc<Mutex<Anchors>>>,
    /// Shared query runtime providing `flush_workers` for large single-partition flushes.
    pub qe_runtime: Arc<QeRuntime>,
}

/// A running flush task. Shutdown asks it to finish; drop cancels it.
#[derive(Debug)]
pub(crate) struct FlushHandle {
    stop: watch::Sender<bool>,
    notify: Arc<Notify>,
    /// Set when the task panicked (D198). Nothing flushes until a restart.
    failed: Arc<AtomicBool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl FlushHandle {
    /// The task panicked, so nothing more will flush (D198).
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Wakes the task and tells it to flush once more, then exit.
    pub(crate) fn request_stop(&self) {
        let _ = self.stop.send(true);
        self.notify.notify_waiters();
    }

    /// Takes the task so the caller can wait for it.
    pub(crate) fn take_task(&self) -> Option<JoinHandle<()>> {
        self.task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Cancels the task. A task already taken by shutdown is left alone.
    ///
    /// The stop is not requested: it would wake the task into a last flush,
    /// which a worker may run before the abort lands. A drop without shutdown
    /// stands for a crash, after which no flush may commit.
    pub(crate) fn abort(&self) {
        if let Some(task) = self.take_task() {
            task.abort();
        }
    }
}

/// Starts the task. It loops until [`FlushHandle::request_stop`] and the
/// memtable has been committed, retrying a failed flush until then.
pub(crate) fn spawn(start: FlushStart) -> FlushHandle {
    let (stop_tx, stop) = watch::channel(false);
    let notify = Arc::clone(&start.shared.flush_notify);
    let params = FlushParams {
        table: start.table,
        dir: start.dir,
        shared: start.shared,
        committer: start.committer,
        objects: start.objects,
        published: start.published,
        hooks: start.hooks,
        max_bytes: start.max_bytes,
        max_age: start.max_age,
        upload_concurrency: start.upload_concurrency,
        anchors: start.anchors,
        qe_runtime: start.qe_runtime,
        stop,
        notify: Arc::clone(&notify),
    };
    let failed = Arc::new(AtomicBool::new(false));
    let task_failed = Arc::clone(&failed);
    let start_table = params.table;
    let task = tokio::spawn(async move {
        let work: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(run(params));
        if AssertUnwindSafe(work).catch_unwind().await.is_err() {
            task_failed.store(true, Ordering::Release);
            tracing::error!(
                table = start_table.name(),
                "flush task panicked; nothing is flushed until a restart"
            );
        }
    });
    FlushHandle {
        stop: stop_tx,
        notify,
        failed,
        task: Mutex::new(Some(task)),
    }
}

/// Aborts a spawned child task if the owning flush task is dropped/aborted.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Speculatively prepared `N+1` flush output, validated against the frozen
/// partitions and published tombstone/project `Arc` identities before reuse.
struct PrePrepared {
    max_seq: u64,
    partitions: Arc<BTreeMap<PartitionKey, Vec<MemBatch>>>,
    tombstones: Arc<Tombstones>,
    projects: Arc<ProjectStates>,
    handle: AbortOnDrop<Result<Prepared, FlushError>>,
}

#[derive(Clone)]
struct TruncateCtx {
    table: Table,
    dir: PathBuf,
    shared: Arc<WriterShared>,
    hooks: Hooks,
}

async fn reap_finished_truncate(
    table: Table,
    truncate_in_flight: &mut Option<(u64, AbortOnDrop<Result<(), std::io::Error>>)>,
    pending_truncate: &mut Option<u64>,
    truncate_backoff: &mut Duration,
) -> bool {
    if truncate_in_flight
        .as_ref()
        .is_some_and(|(_, handle)| handle.is_finished())
    {
        let Some((seq, handle)) = truncate_in_flight.take() else {
            return false;
        };
        match handle.join().await {
            Ok(Ok(())) => {
                *truncate_backoff = INITIAL_BACKOFF;
                false
            }
            Ok(Err(error)) => {
                log_truncate(table, &error);
                *pending_truncate = Some(pending_truncate.map_or(seq, |p| p.max(seq)));
                true
            }
            Err(_) => {
                *pending_truncate = Some(pending_truncate.map_or(seq, |p| p.max(seq)));
                true
            }
        }
    } else {
        false
    }
}

fn maybe_spawn_truncate(
    ctx: &TruncateCtx,
    truncate_in_flight: &mut Option<(u64, AbortOnDrop<Result<(), std::io::Error>>)>,
    pending_truncate: &mut Option<u64>,
) {
    if truncate_in_flight.is_none()
        && let Some(seq) = pending_truncate.take()
    {
        let ctx = ctx.clone();
        let handle = tokio::spawn(async move { truncate_flushed(&ctx, seq).await });
        *truncate_in_flight = Some((seq, AbortOnDrop(handle)));
    }
}

async fn run(mut params: FlushParams) {
    let mut pre_prepared: Option<PrePrepared> = None;
    let mut truncate_in_flight: Option<(u64, AbortOnDrop<Result<(), std::io::Error>>)> = None;
    let mut pending_truncate: Option<u64> = None;
    let mut backoff = INITIAL_BACKOFF;
    let mut truncate_backoff = INITIAL_BACKOFF;
    // Production hooks are `Copy`; tests share one value and have to clone it.
    #[allow(clippy::clone_on_copy)]
    let hooks = params.hooks.clone();
    let truncate_ctx = TruncateCtx {
        table: params.table,
        dir: params.dir.clone(),
        shared: Arc::clone(&params.shared),
        hooks,
    };
    loop {
        // After a panic with the memtable half-updated, no flush starts (D198). Wait for the
        // stop. Without this check an `Ok(None)` from `flush_once` sends the loop to
        // `wait_until_due`, which returns at once while the memtable is due, so the task would
        // spin without yielding.
        // The break drops `pre_prepared` with the function's locals.
        if params.shared.panicked() {
            let _ = params.stop.wait_for(|stopped| *stopped).await;
            break;
        }
        let top_truncate_failed = reap_finished_truncate(
            params.table,
            &mut truncate_in_flight,
            &mut pending_truncate,
            &mut truncate_backoff,
        )
        .await;
        let started = std::time::Instant::now();
        match flush_once(&params, &mut pre_prepared).await {
            Ok(None) => {
                backoff = INITIAL_BACKOFF;
                let mut truncate_failed = top_truncate_failed;
                if let Some((seq, handle)) = truncate_in_flight.take() {
                    match handle.join().await {
                        Ok(Ok(())) => {
                            truncate_backoff = INITIAL_BACKOFF;
                        }
                        Ok(Err(error)) => {
                            log_truncate(params.table, &error);
                            pending_truncate = Some(pending_truncate.map_or(seq, |p| p.max(seq)));
                            truncate_failed = true;
                        }
                        Err(_) => {
                            pending_truncate = Some(pending_truncate.map_or(seq, |p| p.max(seq)));
                            truncate_failed = true;
                        }
                    }
                }
                if !truncate_failed && let Some(seq) = pending_truncate.take() {
                    match truncate_flushed(&truncate_ctx, seq).await {
                        Ok(()) => {
                            truncate_backoff = INITIAL_BACKOFF;
                        }
                        Err(error) => {
                            log_truncate(params.table, &error);
                            pending_truncate = Some(seq);
                            truncate_failed = true;
                        }
                    }
                }
                if stopping(&params.stop) {
                    break;
                }
                if truncate_failed {
                    sleep_backoff(&mut params.stop, &params.notify, truncate_backoff).await;
                    truncate_backoff = next_backoff(truncate_backoff);
                    continue;
                }
                wait_until_due(&params).await;
            }
            Ok(Some(seq)) => {
                backoff = INITIAL_BACKOFF;
                let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                params.committer.counters().flush_ok(params.table, nanos);
                pending_truncate = Some(pending_truncate.map_or(seq, |p| p.max(seq)));
                let _ = reap_finished_truncate(
                    params.table,
                    &mut truncate_in_flight,
                    &mut pending_truncate,
                    &mut truncate_backoff,
                )
                .await;
                maybe_spawn_truncate(
                    &truncate_ctx,
                    &mut truncate_in_flight,
                    &mut pending_truncate,
                );
            }
            Err(_) => {
                params.committer.counters().flush_failed(params.table);
                // After a failed local fsync or a fatal catalog I/O error, no retry can
                // succeed until a restart (D-R-6). At shutdown, stop instead of retrying
                // for the grace period.
                if stopping(&params.stop)
                    && (params.objects.sync_failed() || params.committer.stopped())
                {
                    break;
                }
                let failed = top_truncate_failed
                    || reap_finished_truncate(
                        params.table,
                        &mut truncate_in_flight,
                        &mut pending_truncate,
                        &mut truncate_backoff,
                    )
                    .await;
                if !failed {
                    maybe_spawn_truncate(
                        &truncate_ctx,
                        &mut truncate_in_flight,
                        &mut pending_truncate,
                    );
                }
                sleep_backoff(&mut params.stop, &params.notify, backoff).await;
                backoff = next_backoff(backoff);
            }
        }
    }
}

fn stopping(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow()
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_BACKOFF)
}

/// Waits out an error backoff. A forced flush (`notify`) ends the wait at once.
async fn sleep_backoff(stop: &mut watch::Receiver<bool>, notify: &Notify, backoff: Duration) {
    tokio::select! {
        () = tokio::time::sleep(backoff) => {}
        result = stop.changed() => {
            let _ = result;
        }
        () = notify.notified() => {}
    }
}

/// A forced flush is due only when there is something to flush (N M2, D-N-18).
/// Without this check an empty memtable would spin the task.
fn forced(memtable: &Memtable, shared: &WriterShared) -> bool {
    // The same emptiness test `Memtable::take_front_for_flush` makes before it freezes.
    shared.force_flush() && (memtable.has_frozen() || !memtable.partitions().is_empty())
}

async fn wait_until_due(params: &FlushParams) {
    loop {
        if stopping(&params.stop) {
            return;
        }
        let notified = params.notify.notified();
        tokio::pin!(notified);
        let (ready, due) = flush_wait(&params.shared, params.max_bytes, params.max_age);
        if ready {
            return;
        }
        let sleep_for = due.unwrap_or(IDLE_POLL);
        let sleep = tokio::time::sleep(sleep_for);
        tokio::pin!(sleep);
        let mut stop = params.stop.clone();
        tokio::select! {
            () = &mut notified => {}
            () = &mut sleep => {}
            result = stop.changed() => {
                let _ = result;
            }
        }
    }
}

fn flush_due(memtable: &Memtable, params: &FlushParams) -> bool {
    if memtable.has_frozen() || stopping(&params.stop) || forced(memtable, &params.shared) {
        return true;
    }
    let over_size = u64::try_from(memtable.active_bytes()).unwrap_or(u64::MAX) >= params.max_bytes;
    let aged = memtable
        .active_oldest()
        .is_some_and(|oldest| oldest.elapsed() >= params.max_age);
    over_size || aged
}

fn flush_wait(
    shared: &WriterShared,
    max_bytes: u64,
    max_age: Duration,
) -> (bool, Option<Duration>) {
    let memtable = shared
        .memtable()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let over_size = u64::try_from(memtable.active_bytes()).unwrap_or(u64::MAX) >= max_bytes;
    let aged = memtable
        .active_oldest()
        .is_some_and(|oldest| oldest.elapsed() >= max_age);
    let ready = memtable.has_frozen() || over_size || aged || forced(&memtable, shared);
    let due = memtable
        .active_oldest()
        .map(|oldest| max_age.saturating_sub(oldest.elapsed()));
    (ready, due)
}

/// `Some(seq)` was committed. `None` means there was nothing to freeze.
async fn flush_once(
    params: &FlushParams,
    pre_prepared: &mut Option<PrePrepared>,
) -> Result<Option<u64>, FlushError> {
    let taken = {
        let mut memtable = params
            .shared
            .memtable()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Under the lock, so a panic that poisoned it is seen with no window (D198).
        if params.shared.panicked() {
            return Ok(None);
        }
        let triggered = flush_due(&memtable, params);
        triggered.then(|| memtable.take_front_for_flush()).flatten()
    };
    let Some((view, fresh)) = taken else {
        *pre_prepared = None;
        return Ok(None);
    };
    let span = crate::spans::storage_flush(params.table.name());
    let result = flush_frozen(params, view, fresh, &span, pre_prepared)
        .instrument(span.clone())
        .await;
    span.record(
        crate::spans::OUTCOME,
        if result.is_ok() { "ok" } else { "error" },
    );
    if result.is_err() {
        *pre_prepared = None;
    }
    result.map(Some)
}

/// [`flush_once`] after taking the front frozen view: prepare, speculatively
/// pre-prepare the next frozen entry if anchor-safe, stage, write, and commit
/// `view` (`fresh`: this attempt has not fired `FlushAfterFreeze` yet). Runs in
/// the `storage.flush` span and records its counts there; returns the committed
/// sequence.
async fn flush_frozen(
    params: &FlushParams,
    view: FrozenView,
    fresh: bool,
    span: &tracing::Span,
    pre_prepared: &mut Option<PrePrepared>,
) -> Result<u64, FlushError> {
    let state = params.published.load();
    let tombstones = Arc::clone(&state.tombstones);
    let projects = Arc::clone(&state.projects);
    let partitions = view.partitions.len();
    span.record(crate::spans::PARTITIONS, crate::spans::count(partitions));
    let max_seq = view.max_seq;
    if fresh {
        params.hooks.pause(HookPoint::FlushAfterFreeze);
        if params.hooks.fail(HookPoint::FlushAfterFreeze).is_some() {
            return Err(log_retry(params.table, partitions, FlushError::Fault));
        }
    }
    let table = params.table;
    let prepared = if let Some(pp) = pre_prepared.take()
        && pp.max_seq == view.max_seq
        && Arc::ptr_eq(&pp.partitions, &view.partitions)
        && Arc::ptr_eq(&pp.tombstones, &tombstones)
        && Arc::ptr_eq(&pp.projects, &projects)
    {
        match pp.handle.join().await {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => return Err(log_retry(table, partitions, error)),
            Err(_) => return Err(log_retry(table, partitions, FlushError::Task)),
        }
    } else {
        let anchors = params.anchors.clone();
        let objects = Arc::clone(&params.objects);
        let qe_runtime = Arc::clone(&params.qe_runtime);
        match tokio::task::spawn_blocking(move || {
            prepare(
                table,
                &view,
                anchors.as_deref(),
                &tombstones,
                &projects,
                &objects,
                &qe_runtime,
            )
        })
        .await
        {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => return Err(log_retry(table, partitions, error)),
            Err(_) => return Err(log_retry(table, partitions, FlushError::Task)),
        }
    };
    let Prepared {
        files,
        sources,
        anchor_plan,
    } = prepared;
    let anchor_safe = match params.table {
        Table::Scores => true,
        Table::Spans => {
            anchor_plan.as_ref().is_none_or(AnchorPlan::is_empty)
                && params
                    .anchors
                    .as_ref()
                    .is_some_and(|a| a.lock().unwrap_or_else(PoisonError::into_inner).is_empty())
        }
    };
    if anchor_safe {
        let next_view = params
            .shared
            .memtable()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .peek_second_frozen();
        if let Some(next_view) = next_view {
            let next_state = params.published.load();
            let next_tombstones = Arc::clone(&next_state.tombstones);
            let next_projects = Arc::clone(&next_state.projects);
            let next_tombstones_keep = Arc::clone(&next_tombstones);
            let next_projects_keep = Arc::clone(&next_projects);
            let next_partitions = Arc::clone(&next_view.partitions);
            let next_max_seq = next_view.max_seq;
            let next_anchors = params.anchors.clone();
            let next_objects = Arc::clone(&params.objects);
            let next_qe_runtime = Arc::clone(&params.qe_runtime);
            // `pre_prepare(N+1)` holds `anchors.lock()` across `partition_with_workers` on a
            // blocking thread (`flush_workers`, never Tokio worker threads), so flush `N`'s
            // `anchors.lock().commit(plan)` is deadlock-free even on `current_thread` runtimes.
            let handle = tokio::task::spawn_blocking(move || {
                prepare(
                    table,
                    &next_view,
                    next_anchors.as_deref(),
                    &next_tombstones,
                    &next_projects,
                    &next_objects,
                    &next_qe_runtime,
                )
            });
            *pre_prepared = Some(PrePrepared {
                max_seq: next_max_seq,
                partitions: next_partitions,
                tombstones: next_tombstones_keep,
                projects: next_projects_keep,
                handle: AbortOnDrop(handle),
            });
        }
    }
    span.record(crate::spans::FILES, crate::spans::count(files.len()));
    span.record(
        crate::spans::BYTES,
        crate::spans::count(
            files
                .iter()
                .map(|file| usize::try_from(file.meta.size).unwrap_or(usize::MAX))
                .sum::<usize>(),
        ),
    );
    // A flush left with no file still commits: every row was covered by a
    // pending deletion (spec 03 §7), and the sequence must advance so the WAL
    // segments it covers can go.
    let (add, warm_metas) = if !files.is_empty() {
        let paths: Vec<String> = files.iter().map(|file| file.meta.path.clone()).collect();
        if let Err(error) = params.committer.stage(&paths).await {
            return Err(log_retry(
                params.table,
                partitions,
                FlushError::stage(error),
            ));
        }
        params.hooks.pause(HookPoint::FlushAfterStage);
        if params.hooks.fail(HookPoint::FlushAfterStage).is_some() {
            return Err(log_retry(params.table, partitions, FlushError::Fault));
        }
        let (add, warm_metas) =
            match put_all(&params.objects, files, params.upload_concurrency).await {
                Ok(res) => res,
                Err(error) => return Err(log_retry(params.table, partitions, error)),
            };
        params.hooks.pause(HookPoint::FlushAfterWrite);
        if params.hooks.fail(HookPoint::FlushAfterWrite).is_some() {
            return Err(log_retry(params.table, partitions, FlushError::Fault));
        }
        (add, warm_metas)
    } else {
        (Vec::new(), Vec::new())
    };
    let edit = CatalogEdit {
        add,
        flushed_seq: Some((params.table, max_seq)),
        sources,
        ..CatalogEdit::default()
    };
    let published = Arc::clone(&params.published);
    let shared = Arc::clone(&params.shared);
    let metadata_cache = Arc::clone(&params.qe_runtime.metadata_cache);
    let table = params.table;
    if let Err(error) = params
        .committer
        .commit(&edit, move |catalog| {
            for (id, meta) in warm_metas {
                metadata_cache.insert_statam(id, meta);
            }
            publish_flush(table, &shared, &published, catalog);
        })
        .await
    {
        return Err(log_retry(table, partitions, FlushError::commit(error)));
    }
    // The commit is durable. Only now may the anchor state change, so a failed
    // attempt retries from the same state and assigns the same days.
    if let (Some(anchors), Some(plan)) = (&params.anchors, anchor_plan) {
        anchors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .commit(plan);
    }
    params.hooks.pause(HookPoint::FlushAfterCommit);
    if let Some(error) = params.hooks.fail(HookPoint::FlushAfterCommit) {
        // The commit is durable. Retrying it would write a second copy.
        tracing::warn!(
            table = params.table.name(),
            %error,
            "flush commit hook failed after the catalog commit"
        );
    }
    Ok(max_seq)
}

fn log_retry(table: Table, partitions: usize, error: FlushError) -> FlushError {
    tracing::warn!(
        table = table.name(),
        partitions,
        %error,
        "flush failed; retrying"
    );
    error
}

fn publish_flush(
    table: Table,
    shared: &WriterShared,
    published: &Published,
    catalog: &Arc<Catalog>,
) {
    // Lock order: memtable, then `Published`. The committer mutex is already held.
    let mut memtable = shared
        .memtable()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    memtable.drop_frozen();
    let snapshot = memtable.snapshot();
    let bytes = u64::try_from(memtable.bytes()).unwrap_or(u64::MAX);
    published.replace(|state| match table {
        Table::Spans => ReadState {
            spans: Arc::clone(&snapshot),
            scores: Arc::clone(&state.scores),
            catalog: Arc::clone(catalog),
            tombstones: Arc::clone(&state.tombstones),
            projects: Arc::clone(&state.projects),
        },
        Table::Scores => ReadState {
            spans: Arc::clone(&state.spans),
            scores: Arc::clone(&snapshot),
            catalog: Arc::clone(catalog),
            tombstones: Arc::clone(&state.tombstones),
            projects: Arc::clone(&state.projects),
        },
    });
    shared.set_memtable_bytes(bytes);
}

fn flush_write_parallelism(
    qe_runtime: &QeRuntime,
    partition_count: usize,
    batch_bytes: usize,
    batch_rows: usize,
) -> WriteParallelism {
    if partition_count != 1
        || batch_bytes < LARGE_FLUSH_MIN_BYTES
        || batch_rows < LARGE_FLUSH_MIN_ROWS
    {
        return WriteParallelism::default();
    }
    let Ok(flush_workers) = qe_runtime.flush_workers() else {
        return WriteParallelism::default();
    };
    if flush_workers.num_workers() <= 1 {
        return WriteParallelism::default();
    }
    let write_threads = flush_workers.num_workers().clamp(2, 12);
    let executor: Arc<dyn TaskExecutor> = Arc::new(WorkerPoolExecutor::new(
        flush_workers,
        CancelToken::new(),
        write_threads,
    ));
    WriteParallelism {
        write_threads,
        executor: Some(executor),
    }
}

fn prepare(
    table: Table,
    view: &FrozenView,
    anchors: Option<&Mutex<Anchors>>,
    tombstones: &Tombstones,
    projects: &ProjectStates,
    objects: &Objects,
    qe_runtime: &QeRuntime,
) -> Result<Prepared, FlushError> {
    let file_table = FileTable::from(table);
    let known_seq = tombstones.known_seq();
    let mut files = Vec::new();
    let mut sources = Vec::new();
    let mut anchor_plan = None;
    match table {
        Table::Spans => {
            let anchors = anchors.ok_or_else(|| FlushError::dedup("missing anchor state"))?;
            let total_batches: usize = view.partitions.values().map(Vec::len).sum();
            let total_bytes: usize = view
                .partitions
                .values()
                .flat_map(|batches| batches.iter())
                .fold(0usize, |acc, b| acc.saturating_add(b.bytes));
            let flush_workers = if total_batches > 1 && total_bytes >= LARGE_FLUSH_MIN_BYTES {
                qe_runtime.flush_workers().ok()
            } else {
                None
            };
            let (partitions, plan) = anchors
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .partition_with_workers(view, flush_workers.as_deref())?;
            anchor_plan = Some(plan);
            let partition_count = partitions.len();
            for partition in partitions {
                // A partition of a day the project's retention watermark has
                // dropped never reaches a file (spec 03 §8).
                if projects.drops(partition.key.project, partition.key.day) {
                    continue;
                }
                // Rows covered when the flush starts never reach a file
                // (spec 03 §7). The partition's rows go through the filter
                // before the duplicate collapsing.
                let min_ingest = min_ingest_time(&partition.batch, table)?;
                let batch = uncovered_rows(
                    file_table,
                    partition.batch,
                    tombstones,
                    partition.key.project,
                    min_ingest,
                )?;
                if batch.num_rows() == 0 {
                    continue;
                }
                let batch = dedup::latest_spans_batch(&batch)
                    .map_err(|error| FlushError::dedup(error.reason()))?;
                let parallel = flush_write_parallelism(
                    qe_runtime,
                    partition_count,
                    batch.memory_bytes(),
                    batch.num_rows(),
                );
                push_spans_files(
                    objects,
                    &mut files,
                    &mut sources,
                    &partition.key,
                    batch,
                    known_seq,
                    parallel,
                )?;
            }
        }
        Table::Scores => {
            let partition_count = view.partitions.len();
            for (key, batches) in view.partitions.iter() {
                if projects.drops(key.project, key.day) {
                    continue;
                }
                if batches.is_empty() {
                    continue;
                }
                let refs: Vec<&Batch> = batches.iter().map(|batch| batch.batch.as_ref()).collect();
                let combined = Batch::concat(FileTable::Scores.column_schema(), &refs, None)
                    .map_err(|source| {
                        FlushError::prepare(crate::error::FileWriteError::from_column(source))
                    })?;
                let min_ingest = min_ingest_time(&combined, table)?;
                let combined =
                    uncovered_rows(file_table, combined, tombstones, key.project, min_ingest)?;
                if combined.num_rows() == 0 {
                    continue;
                }
                let parallel = flush_write_parallelism(
                    qe_runtime,
                    partition_count,
                    combined.memory_bytes(),
                    combined.num_rows(),
                );
                let (path, id) = Objects::table_file_path(file_table, key.project, key.day, 0);
                let encoded =
                    encode_l0_table(objects, file_table, &path, Arc::new(combined), parallel)?;
                files.push(prepared_file(id, file_table, key, path, encoded, known_seq));
            }
        }
    }
    Ok(Prepared {
        files,
        sources,
        anchor_plan,
    })
}

/// The minimum `ingest_time` of `batch`. An empty, missing or all-null column
/// fails the flush: the covered-row rule cannot skip the batch.
fn min_ingest_time(batch: &Batch, table: Table) -> Result<i64, FlushError> {
    let column = table.ingest_column();
    let missing = || FlushError::dedup("missing ingest time");
    let col = batch.column_by_name(column).ok_or_else(missing)?;
    if !matches!(col.data_type(), DataType::TimestampNs { .. }) {
        return Err(missing());
    }
    let mut best: Option<i64> = None;
    match batch.selection() {
        Selection::All => {
            for row in 0..batch.raw_len() {
                if let Some(v) = read_ts(col, row) {
                    best = Some(best.map_or(v, |cur| cur.min(v)));
                }
            }
        }
        Selection::Mask(mask) => {
            for row in mask.iter_ones() {
                if let Some(v) = read_ts(col, row) {
                    best = Some(best.map_or(v, |cur| cur.min(v)));
                }
            }
        }
        Selection::Indices(indices) => {
            for &row in indices {
                if let Some(v) = read_ts(col, row as usize) {
                    best = Some(best.map_or(v, |cur| cur.min(v)));
                }
            }
        }
    }
    best.ok_or_else(missing)
}

fn read_ts(col: &Column, row: usize) -> Option<i64> {
    match col {
        Column::Flat(flat) => {
            if flat.is_null(row) {
                return None;
            }
            match flat.data() {
                FlatData::TimestampNs { values, .. } => values.get(row).copied(),
                _ => None,
            }
        }
        Column::Const { value, len } => (row < *len).then_some(value).and_then(|val| match val {
            ScalarValue::TimestampNs { value, .. } => Some(*value),
            _ => None,
        }),
        Column::Dict(dict) => {
            if dict.is_null(row) {
                return None;
            }
            let code = *dict.codes().get(row)? as usize;
            if dict.values().is_null(code) {
                return None;
            }
            match dict.values().data() {
                FlatData::TimestampNs { values, .. } => values.get(code).copied(),
                _ => None,
            }
        }
        Column::Rle(rle) => {
            if row >= rle.len() {
                return None;
            }
            let run = rle.run_ends().partition_point(|&end| (end as usize) <= row);
            if rle.values().is_null(run) {
                return None;
            }
            match rle.values().data() {
                FlatData::TimestampNs { values, .. } => values.get(run).copied(),
                _ => None,
            }
        }
    }
}

/// The rows of `batch` no pending deletion of `project` covers. Batches no
/// deletion can cover are returned as they are.
fn uncovered_rows(
    table: FileTable,
    batch: Batch,
    tombstones: &Tombstones,
    project: ProjectId,
    min_ingest: i64,
) -> Result<Batch, FlushError> {
    let deletions = applicable(&tombstones.for_project(project), None, min_ingest);
    if deletions.is_empty() {
        return Ok(batch);
    }
    let tombstone_table = match table {
        FileTable::Spans => cetra_query::TombstoneTable::Spans,
        FileTable::Scores => cetra_query::TombstoneTable::Scores,
        FileTable::Traces => cetra_query::TombstoneTable::Traces,
    };
    let specs = to_tombstone_specs(&deletions);
    let Some(predicate) =
        cetra_query::tombstone::covered_predicate(tombstone_table, batch.schema(), &specs)
            .map_err(|_| FlushError::Deletion {
                reason: "building the deletion filter",
            })?
    else {
        return Ok(batch);
    };
    drop_covered_batch(&batch, &predicate).map_err(|_| FlushError::Deletion {
        reason: "applying the deletion filter",
    })
}

struct EncodedL0 {
    payload: PreparedPayload,
    size: u64,
    rows: u64,
    footer_size: u64,
    min_time: i64,
    max_time: i64,
    min_ingest_time: i64,
    max_ingest_time: i64,
    statam_meta: Arc<StatamFileMeta>,
}

fn encode_l0_table(
    objects: &Objects,
    table: FileTable,
    path: &str,
    batch: Arc<Batch>,
    parallel: WriteParallelism,
) -> Result<EncodedL0, FlushError> {
    if let Some((target, file)) = objects
        .create_local_output_sync(path)
        .map_err(FlushError::write)?
    {
        let mut path_guard = TempPathGuard(Some(target.temp().to_path_buf()));
        let buf_writer = BufWriter::with_capacity(1 << 20, file);
        let streamed = write_file_batch_to_sink(table, 0, &[batch], buf_writer, parallel)
            .map_err(FlushError::prepare)?;
        let file = streamed.sink.into_inner().map_err(|e| {
            FlushError::write(ObjectError::io(
                "flushing L0 temp file",
                target.temp(),
                e.into_error(),
            ))
        })?;
        let size = file
            .metadata()
            .map_err(|e| FlushError::write(ObjectError::io("stat L0 temp file", target.temp(), e)))?
            .len();
        path_guard.0 = None;
        Ok(EncodedL0 {
            payload: PreparedPayload::LocalTemp(LocalTempGuard::new(target, file)),
            size,
            rows: streamed.rows,
            footer_size: streamed.footer_size,
            min_time: streamed.min_time,
            max_time: streamed.max_time,
            min_ingest_time: streamed.min_ingest_time,
            max_ingest_time: streamed.max_ingest_time,
            statam_meta: streamed.statam_meta,
        })
    } else {
        let written = write_file_batch_with_parallel(table, 0, &[batch], parallel)
            .map_err(FlushError::prepare)?;
        let size = u64::try_from(written.bytes.len()).unwrap_or(u64::MAX);
        Ok(EncodedL0 {
            payload: PreparedPayload::Memory(written.bytes),
            size,
            rows: written.rows,
            footer_size: written.footer_size,
            min_time: written.min_time,
            max_time: written.max_time,
            min_ingest_time: written.min_ingest_time,
            max_ingest_time: written.max_ingest_time,
            statam_meta: written.statam_meta,
        })
    }
}

/// Writes a spans file and the traces partials derived from exactly its rows.
fn push_spans_files(
    objects: &Objects,
    files: &mut Vec<PreparedFile>,
    sources: &mut Vec<(FileId, FileId)>,
    key: &PartitionKey,
    batch: Batch,
    known_seq: u64,
    parallel: WriteParallelism,
) -> Result<(), FlushError> {
    let (spans_path, spans_id) =
        Objects::table_file_path(FileTable::Spans, key.project, key.day, 0);
    let (traces_path, traces_id) =
        Objects::table_file_path(FileTable::Traces, key.project, key.day, 0);
    let batch = Arc::new(batch);
    let encode_traces = |b: &Arc<Batch>| -> Result<EncodedL0, FlushError> {
        let partials = partials_from_spans_batch(b).map_err(FlushError::partials)?;
        let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(partials)])
            .map_err(FlushError::prepare)?;
        let size = u64::try_from(written.bytes.len()).unwrap_or(u64::MAX);
        Ok(EncodedL0 {
            payload: PreparedPayload::Memory(written.bytes),
            size,
            rows: written.rows,
            footer_size: written.footer_size,
            min_time: written.min_time,
            max_time: written.max_time,
            min_ingest_time: written.min_ingest_time,
            max_ingest_time: written.max_ingest_time,
            statam_meta: written.statam_meta,
        })
    };
    let (spans_encoded, traces_encoded) = if parallel.write_threads > 1 {
        std::thread::scope(|scope| {
            let traces_batch = Arc::clone(&batch);
            let spawned = std::thread::Builder::new()
                .name("cetra-flush-traces".to_owned())
                .spawn_scoped(scope, move || encode_traces(&traces_batch));
            match spawned {
                Ok(traces_handle) => {
                    let spans_res = encode_l0_table(
                        objects,
                        FileTable::Spans,
                        &spans_path,
                        Arc::clone(&batch),
                        parallel,
                    );
                    let traces_res = match traces_handle.join() {
                        Ok(res) => res,
                        Err(_) => Err(FlushError::Task),
                    };
                    Ok::<_, FlushError>((spans_res?, traces_res?))
                }
                Err(_) => {
                    let spans_encoded = encode_l0_table(
                        objects,
                        FileTable::Spans,
                        &spans_path,
                        Arc::clone(&batch),
                        parallel,
                    )?;
                    let traces_encoded = encode_traces(&batch)?;
                    Ok((spans_encoded, traces_encoded))
                }
            }
        })?
    } else {
        let spans_encoded = encode_l0_table(
            objects,
            FileTable::Spans,
            &spans_path,
            Arc::clone(&batch),
            parallel,
        )?;
        let traces_encoded = encode_traces(&batch)?;
        (spans_encoded, traces_encoded)
    };
    files.push(prepared_file(
        spans_id,
        FileTable::Spans,
        key,
        spans_path,
        spans_encoded,
        known_seq,
    ));
    files.push(prepared_file(
        traces_id,
        FileTable::Traces,
        key,
        traces_path,
        traces_encoded,
        known_seq,
    ));
    sources.push((traces_id, spans_id));
    Ok(())
}

fn prepared_file(
    id: FileId,
    table: FileTable,
    key: &PartitionKey,
    path: String,
    encoded: EncodedL0,
    known_seq: u64,
) -> PreparedFile {
    PreparedFile {
        meta: FileMeta {
            id,
            table,
            project: key.project,
            day: key.day,
            level: 0,
            path,
            size: encoded.size,
            footer_size: encoded.footer_size,
            rows: encoded.rows,
            min_time: encoded.min_time,
            max_time: encoded.max_time,
            min_ingest_time: encoded.min_ingest_time,
            max_ingest_time: encoded.max_ingest_time,
            fully_merged: false,
            deletions_applied_seq: known_seq,
            pack: None,
        },
        statam_meta: encoded.statam_meta,
        payload: encoded.payload,
    }
}

/// Keeps the greatest `ingest_time` for each `(trace_id, span_id)`.
///
/// Batches are in WAL order. An equal `ingest_time` keeps the later row.
#[cfg(test)]
fn dedup_spans(batches: &[MemBatch]) -> Result<Batch, FlushError> {
    let schema = Arc::clone(batches[0].batch.schema());
    let refs: Vec<&Batch> = batches.iter().map(|batch| batch.batch.as_ref()).collect();
    let combined = Batch::concat(schema, &refs, None)
        .map_err(|source| FlushError::prepare(crate::error::FileWriteError::from_column(source)))?;
    dedup::latest_spans_batch(&combined).map_err(|error| FlushError::dedup(error.reason()))
}

async fn put_all(
    objects: &Arc<Objects>,
    files: Vec<PreparedFile>,
    concurrency: usize,
) -> Result<(Vec<FileMeta>, Vec<WarmMeta>), FlushError> {
    let concurrency = concurrency.max(1);
    let mut metas = Vec::with_capacity(files.len());
    let mut warm_metas = Vec::with_capacity(files.len());
    let mut iter = files.into_iter();
    loop {
        let chunk: Vec<PreparedFile> = iter.by_ref().take(concurrency).collect();
        if chunk.is_empty() {
            break;
        }
        let (chunk_metas, chunk_warm) = put_chunk(objects, chunk).await?;
        metas.extend(chunk_metas);
        warm_metas.extend(chunk_warm);
    }
    Ok((metas, warm_metas))
}

async fn put_chunk(
    objects: &Arc<Objects>,
    files: Vec<PreparedFile>,
) -> Result<(Vec<FileMeta>, Vec<WarmMeta>), FlushError> {
    let mut metas = Vec::with_capacity(files.len());
    let mut warm_metas = Vec::with_capacity(files.len());
    let mut set = tokio::task::JoinSet::new();
    for file in files {
        let PreparedFile {
            meta,
            statam_meta,
            payload,
        } = file;
        let path = meta.path.clone();
        warm_metas.push((meta.id, statam_meta));
        metas.push(meta);
        let objects = Arc::clone(objects);
        set.spawn(async move {
            match payload {
                PreparedPayload::Memory(bytes) => objects.put_durable(&path, bytes).await,
                PreparedPayload::LocalTemp(mut guard) => {
                    if let Some((target, file)) = guard.take() {
                        objects.publish_output(target, file).await.map(|_| ())
                    } else {
                        Ok(())
                    }
                }
            }
        });
    }
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(FlushError::write(error)),
            Err(_) => return Err(FlushError::Task),
        }
    }
    Ok((metas, warm_metas))
}

/// Asks the writer to start a new segment after a committed flush, so that the
/// truncation after it can delete every segment whose records are all flushed
/// (spec 03 §7). A segment that also holds newer records waits for the next flush.
///
/// Best effort. A failed rotation is logged and truncation still runs: it deletes
/// only segments whose records are all flushed, and the open segment is never one
/// of them.
async fn rotate_flushed(ctx: &TruncateCtx) {
    match ctx.shared.rotate().await {
        Ok(_) => {}
        Err(RotateError::Stopped) => {
            tracing::debug!(table = ctx.table.name(), "WAL writer stopped; not rotating");
        }
        Err(error) => {
            tracing::warn!(
                table = ctx.table.name(),
                %error,
                "WAL rotation failed; the drained segment waits for the next flush"
            );
        }
    }
}

async fn truncate_flushed(ctx: &TruncateCtx, seq: u64) -> Result<(), std::io::Error> {
    rotate_flushed(ctx).await;
    ctx.hooks.pause(HookPoint::FlushAfterRotate);
    let dir = ctx.dir.clone();
    let outcome = tokio::task::spawn_blocking(move || truncate_segments(&dir, seq))
        .await
        .map_err(std::io::Error::other)??;
    ctx.hooks.pause(HookPoint::FlushAfterTruncate);
    if let Some(error) = ctx.hooks.fail(HookPoint::FlushAfterTruncate) {
        tracing::warn!(
            table = ctx.table.name(),
            deleted = outcome.deleted,
            %error,
            "flush truncate hook failed after the directory was updated"
        );
    }
    Ok(())
}

fn log_truncate(table: Table, error: &std::io::Error) {
    tracing::warn!(
        table = table.name(),
        %error,
        "wal truncate failed; retrying on the next flush"
    );
}

#[cfg(test)]
mod tests {
    use crate::QueryOptions;
    use bytesize::ByteSize;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use cetra_column::{Batch, ScalarValue};
    use cetra_core::ids::ProjectId;
    use chrono::{Datelike, NaiveDate};

    use super::dedup_spans;
    use crate::Storage;
    use crate::anchor::DAY_NS;
    use crate::catalog::FileTable;
    use crate::config::{
        FlushConfig, MemtableConfig, QueryConfig, S3Config, StorageConfig, WalConfig,
    };
    use crate::hooks::HookPoint;
    use crate::memtable::MemBatch;
    use crate::reads::columns::{require_col, string_at};
    use crate::test_support::{object_rows, rows, trace_ids_of};
    use crate::views::QueryContext;
    use crate::wal::{Table, spans_named};

    fn batch(starts: &[i64], name: &str) -> MemBatch {
        MemBatch::from_batch(Table::Spans, spans_named(starts, name)).unwrap()
    }

    fn names(batch: &Batch) -> Vec<String> {
        let column = batch
            .column_by_name(cetra_core::schema::spans::NAME)
            .unwrap();
        (0..batch.num_rows())
            .map(|row| match column.get_scalar(row).unwrap() {
                ScalarValue::Utf8(s) => s,
                other => panic!("expected utf8 name, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn dedup_keeps_the_greatest_ingest_time_and_the_later_tie() {
        let older = batch(&[10], "old");
        let newer = batch(&[500], "new");
        let kept = dedup_spans(&[older, newer]).unwrap();
        assert_eq!(names(&kept), vec!["new".to_owned()]);

        let first = batch(&[10], "first");
        let second = batch(&[10], "second");
        let tied = dedup_spans(&[first, second]).unwrap();
        assert_eq!(names(&tied), vec!["second".to_owned()]);

        let both = batch(&[10, 11], "both");
        let distinct = dedup_spans(&[both]).unwrap();
        assert_eq!(distinct.num_rows(), 2);
    }

    fn project() -> ProjectId {
        "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap()
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, 5).unwrap()
    }

    fn at(day: NaiveDate, hour: i64, minute: i64, second: i64) -> i64 {
        (i64::from(day.num_days_from_ce()) - 719_163) * DAY_NS
            + (hour * 3_600 + minute * 60 + second) * 1_000_000_000
    }

    fn anchor_config(dir: &Path) -> StorageConfig {
        StorageConfig {
            delete_objects: true,
            data_dir: dir.to_path_buf(),
            min_free_bytes: ByteSize::b(0),
            object_store: None,
            s3: S3Config::default(),
            wal: WalConfig::default(),
            flush: FlushConfig {
                max_age: Duration::from_millis(100),
                ..FlushConfig::default()
            },
            memtable: MemtableConfig::default(),
            query: QueryConfig::default(),
            anchor: Default::default(),
            gc: Default::default(),
            compaction: Default::default(),
            deletion: Default::default(),
        }
    }

    /// A slow-age config: nothing flushes until shutdown, so a test can
    /// register a deletion before the flush starts.
    fn config_in(dir: &Path) -> StorageConfig {
        StorageConfig {
            delete_objects: true,
            data_dir: dir.to_path_buf(),
            min_free_bytes: ByteSize::b(0),
            object_store: None,
            s3: S3Config::default(),
            wal: WalConfig::default(),
            flush: FlushConfig::default(),
            memtable: MemtableConfig::default(),
            query: QueryConfig::default(),
            anchor: Default::default(),
            gc: Default::default(),
            compaction: Default::default(),
            deletion: Default::default(),
        }
    }

    /// One `Traces` deletion of the given traces, cut off at `cutoff`.
    fn traces_deletion(traces: &[u16], cutoff: i64) -> crate::deletion::Deletion {
        crate::deletion::Deletion {
            id: uuid::Uuid::now_v7(),
            project: project(),
            cutoff,
            scope: crate::deletion::DeletionScope::Traces {
                trace_ids: traces
                    .iter()
                    .map(|trace| crate::test_support::span_row(*trace, 0, 0, 0).trace_id)
                    .collect(),
            },
        }
    }

    fn values_of(batch: &Batch, column: &str) -> Vec<String> {
        let col = require_col(batch, column).unwrap();
        (0..batch.num_rows())
            .map(|row| string_at(batch, col, row).unwrap().unwrap())
            .collect()
    }

    async fn wait_rows(storage: &Storage, rows: u64) {
        let started = Instant::now();
        loop {
            if storage.catalog_rows(Table::Spans) == rows
                && storage.published_rows(Table::Spans) == 0
            {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "flush did not commit {rows} rows"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn span_days(storage: &Storage) -> Vec<NaiveDate> {
        storage
            .catalog_files(Table::Spans)
            .iter()
            .map(|file| file.day)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_commit_retries_with_the_same_anchor_days() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        // Arm the failure on the FIRST flush — the one that creates the anchor
        // entry. A failed attempt must not write it; the retry recomputes the
        // same days with an untouched anchor state and commits it.
        storage.hooks().arm_fail(HookPoint::CatalogCommit);
        let early = at(day(), 23, 59, 50);
        storage
            .append_spans(project(), spans_named(&[early], "a"))
            .await
            .unwrap();
        wait_rows(&storage, 1).await;
        let late = at(day().succ_opt().unwrap(), 0, 0, 10);
        storage
            .append_spans(project(), spans_named(&[late], "b"))
            .await
            .unwrap();
        wait_rows(&storage, 2).await;
        assert_eq!(span_days(&storage), vec![day(), day()]);
        // Both a spans and a traces file are committed for each day.
        assert_eq!(storage.catalog_paths(FileTable::Spans).len(), 2);
        assert_eq!(storage.catalog_paths(FileTable::Traces).len(), 2);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rebuild_uses_a_partials_end_time_near_midnight() {
        let dir = tempfile::tempdir().unwrap();
        let config = anchor_config(dir.path());
        let storage = Storage::open(config.clone()).await.unwrap();
        // One flush: root at 22:00, child at 23:30. At runtime the child's
        // start makes the entry; the partial's start_time is 22:00, so only
        // its end_time (23:30) restores the entry after a restart.
        let root = at(day(), 22, 0, 0);
        let child = at(day(), 23, 30, 0);
        storage
            .append_spans(project(), spans_named(&[root, child], "a"))
            .await
            .unwrap();
        wait_rows(&storage, 2).await;
        drop(storage);
        let storage = Storage::open(config).await.unwrap();
        let late = at(day().succ_opt().unwrap(), 0, 0, 10);
        storage
            .append_spans(project(), spans_named(&[late], "b"))
            .await
            .unwrap();
        wait_rows(&storage, 3).await;
        assert_eq!(span_days(&storage), vec![day(), day()]);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn restart_rebuilds_the_anchor_entry() {
        let dir = tempfile::tempdir().unwrap();
        let config = anchor_config(dir.path());
        let storage = Storage::open(config.clone()).await.unwrap();
        let early = at(day(), 23, 59, 50);
        storage
            .append_spans(project(), spans_named(&[early], "a"))
            .await
            .unwrap();
        wait_rows(&storage, 1).await;
        drop(storage);
        // The rebuild reads the traces file and restores the entry, so the
        // late row after the reopen still lands in day D.
        let storage = Storage::open(config).await.unwrap();
        assert_eq!(span_days(&storage), vec![day()]);
        let late = at(day().succ_opt().unwrap(), 0, 0, 10);
        storage
            .append_spans(project(), spans_named(&[late], "b"))
            .await
            .unwrap();
        wait_rows(&storage, 2).await;
        assert_eq!(span_days(&storage), vec![day(), day()]);
        storage.shutdown().await.unwrap();
    }

    /// The ingest time the deletion tests use for start and `ingest_time`.
    fn ingest() -> i64 {
        at(day(), 12, 0, 0)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_drops_the_rows_a_pending_deletion_covers() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let storage = Storage::open(config.clone()).await.unwrap();
        let rows = crate::test_support::span_rows(&[
            crate::test_support::span_row(1, 0, ingest(), ingest()),
            crate::test_support::span_row(2, 0, ingest(), ingest()),
        ]);
        storage.append_spans(project(), rows).await.unwrap();
        storage
            .register_deletion(traces_deletion(&[1], ingest()))
            .await
            .unwrap();
        storage.shutdown().await.unwrap();

        let storage = Storage::open(config).await.unwrap();
        let spans_files = storage.catalog_files(Table::Spans);
        assert_eq!(spans_files.len(), 1);
        assert_eq!(spans_files[0].deletions_applied_seq, 1);
        assert_eq!(
            trace_ids_of(&object_rows(dir.path(), &spans_files[0])),
            vec![
                *crate::test_support::span_row(2, 0, 0, 0)
                    .trace_id
                    .as_bytes()
            ],
            "the file holds only trace 2"
        );
        let traces_files = storage.catalog_files(FileTable::Traces);
        assert_eq!(traces_files.len(), 1);
        assert_eq!(traces_files[0].rows, 1, "one partial, for trace 2");
        assert_eq!(traces_files[0].deletions_applied_seq, 1);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_where_every_row_is_covered_commits_only_its_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let storage = Storage::open(config.clone()).await.unwrap();
        let rows = crate::test_support::span_rows(&[crate::test_support::span_row(
            1,
            0,
            ingest(),
            ingest(),
        )]);
        let receipt = storage.append_spans(project(), rows).await.unwrap();
        storage
            .register_deletion(traces_deletion(&[1], ingest()))
            .await
            .unwrap();
        storage.shutdown().await.unwrap();

        let storage = Storage::open(config).await.unwrap();
        assert!(storage.catalog_files(Table::Spans).is_empty());
        assert!(storage.catalog_files(FileTable::Traces).is_empty());
        assert_eq!(storage.catalog_rows(Table::Spans), 0);
        // The empty flush advanced the sequence and dropped the frozen rows:
        // nothing replays at open, so the WAL it covered is gone for good.
        assert_eq!(storage.flushed_seq(Table::Spans).await, receipt.seq);
        assert_eq!(storage.published_rows(Table::Spans), 0);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_keeps_a_session_score_and_drops_a_covered_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let storage = Storage::open(config.clone()).await.unwrap();
        let covered = crate::test_support::score_row(
            0x11,
            1,
            ingest(),
            ingest(),
            ingest(),
            false,
            "on-trace-1",
        );
        let mut session = crate::test_support::score_row(
            0x22,
            0,
            ingest(),
            ingest(),
            ingest(),
            false,
            "session-score",
        );
        session.target = cetra_core::score::ScoreTarget::Session {
            session_id: "s".to_owned(),
        };
        storage
            .append_scores(
                project(),
                crate::test_support::score_rows(&[covered, session]),
            )
            .await
            .unwrap();
        storage
            .register_deletion(traces_deletion(&[1], ingest()))
            .await
            .unwrap();
        storage.shutdown().await.unwrap();

        let storage = Storage::open(config).await.unwrap();
        let files = storage.catalog_files(Table::Scores);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].deletions_applied_seq, 1);
        assert_eq!(
            values_of(
                &object_rows(dir.path(), &files[0]),
                cetra_core::schema::scores::NAME
            ),
            vec!["session-score".to_owned()],
            "the score on trace 1 is not flushed; the session score is"
        );
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_prepared_before_a_registration_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        let hooks = storage.hooks().clone();
        hooks.hold(HookPoint::FlushAfterStage);
        storage
            .append_spans(
                project(),
                crate::test_support::span_rows(&[crate::test_support::span_row(
                    1,
                    0,
                    ingest(),
                    ingest(),
                )]),
            )
            .await
            .unwrap();
        let started = Instant::now();
        while storage.hooks().waiting_at(HookPoint::FlushAfterStage) == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "flush did not reach FlushAfterStage"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Registered while the flush is parked: it was prepared before the
        // registration, so the file keeps the row and records no sequence.
        storage
            .register_deletion(traces_deletion(&[1], ingest()))
            .await
            .unwrap();
        hooks.release(HookPoint::FlushAfterStage);

        let started = Instant::now();
        loop {
            let files = storage.catalog_files(Table::Spans);
            if files.len() == 1 && storage.published_rows(Table::Spans) == 0 {
                assert_eq!(files[0].deletions_applied_seq, 0);
                assert_eq!(
                    trace_ids_of(&object_rows(dir.path(), &files[0])),
                    vec![
                        *crate::test_support::span_row(1, 0, 0, 0)
                            .trace_id
                            .as_bytes()
                    ],
                    "the file was prepared before the registration"
                );
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "flush did not commit"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The tombstones still hide the row: the file is gated at query time.
        let query = storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .unwrap();
        let ctx = QueryContext::new(query, None).unwrap();
        let counted = rows(&ctx, "SELECT count(*) AS n FROM spans").await;
        assert_eq!(counted[0]["n"].as_i64().unwrap(), 0);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_that_drains_the_wal_leaves_only_a_new_segment() {
        const MARKER: &[u8] = b"wal-flush-marker-8e21";
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        storage
            .append_spans(
                project(),
                spans_named(&[at(day(), 12, 0, 0)], "wal-flush-marker-8e21"),
            )
            .await
            .unwrap();
        wait_rows(&storage, 1).await;
        let wal = dir.path().join("wal").join("spans");
        // The append was record 1, so the drained segment goes and segment 2 stays.
        let started = Instant::now();
        loop {
            let names: Vec<String> = std::fs::read_dir(&wal)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            if names == vec![crate::wal::segment_name(2)] {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "WAL segments after the flush: {names:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            std::fs::read(wal.join(crate::wal::segment_name(2))).unwrap(),
            crate::wal::segment::segment_header(),
            "the new segment holds only its header"
        );
        for entry in std::fs::read_dir(dir.path().join("wal")).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap_or_default();
            assert!(
                !bytes.windows(MARKER.len()).any(|window| window == MARKER),
                "a WAL file still holds the appended record"
            );
        }
        storage.shutdown().await.unwrap();
    }

    fn wal_names(wal: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(wal)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Whether any spans WAL file of `dir` holds `marker`.
    fn wal_holds(dir: &Path, marker: &[u8]) -> bool {
        std::fs::read_dir(dir.join("wal").join("spans"))
            .unwrap()
            .any(|entry| {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap_or_default();
                bytes.windows(marker.len()).any(|window| window == marker)
            })
    }

    async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let started = Instant::now();
        while !ready() {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "timed out: {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_for_pause(hooks: &crate::hooks::Hooks, point: HookPoint) {
        wait_until("flush reached a held point", || hooks.waiting_at(point) > 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_idle_instance_creates_no_segments() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        storage
            .append_spans(project(), spans_named(&[at(day(), 12, 0, 0)], "idle"))
            .await
            .unwrap();
        let wal = dir.path().join("wal").join("spans");
        wait_until("the first flush drains the WAL", || {
            wal_names(&wal) == vec![crate::wal::segment_name(2)]
        })
        .await;
        // Long enough for several idle polls. With no rows there is no flush, so
        // no rotation: the directory must not grow.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(wal_names(&wal), vec![crate::wal::segment_name(2)]);
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_record_appended_during_a_flush_leaves_the_wal_by_the_next_flush() {
        const FIRST: &[u8] = b"first-during-flush-5a7c";
        const SECOND: &[u8] = b"second-during-flush-9d03";
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        let hooks = storage.hooks().clone();
        let wal = dir.path().join("wal").join("spans");

        // Flush 1 freezes record 1 and parks at its freeze.
        hooks.hold(HookPoint::FlushAfterFreeze);
        storage
            .append_spans(
                project(),
                spans_named(&[at(day(), 12, 0, 0)], "first-during-flush-5a7c"),
            )
            .await
            .unwrap();
        wait_for_pause(&hooks, HookPoint::FlushAfterFreeze).await;
        // Record 2 lands after the freeze, so flush 1 cannot cover it.
        storage
            .append_spans(
                project(),
                spans_named(&[at(day(), 12, 0, 1)], "second-during-flush-9d03"),
            )
            .await
            .unwrap();
        // Park flush 1 after its write, and park flush 2 at its freeze, so the
        // state between the two flushes can be checked.
        hooks.hold(HookPoint::FlushAfterWrite);
        hooks.release(HookPoint::FlushAfterFreeze);
        wait_for_pause(&hooks, HookPoint::FlushAfterWrite).await;
        hooks.hold(HookPoint::FlushAfterFreeze);
        hooks.release(HookPoint::FlushAfterWrite);

        // Flush 1 committed record 1 and rotated: segment 1 still holds record 2,
        // and segment 3 is the new open one.
        wait_until("flush 1 rotates", || {
            wal_names(&wal) == vec![crate::wal::segment_name(1), crate::wal::segment_name(3)]
        })
        .await;
        assert!(wal_holds(dir.path(), FIRST), "segment 1 holds record 1");
        assert!(wal_holds(dir.path(), SECOND), "segment 1 holds record 2");

        // Flush 2 drains through record 2 and deletes segment 1. Record 3 goes to
        // the open segment, so its bytes wait for flush 3.
        storage
            .append_spans(
                project(),
                spans_named(&[at(day(), 12, 0, 2)], "third-during-flush-2e41"),
            )
            .await
            .unwrap();
        hooks.release(HookPoint::FlushAfterFreeze);
        wait_until("flush 2 deletes the drained segment", || {
            !wal_holds(dir.path(), FIRST) && !wal_holds(dir.path(), SECOND)
        })
        .await;
        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_flush_runs_in_a_storage_flush_span() {
        use tracing_subscriber::layer::SubscriberExt;

        let dir = tempfile::tempdir().unwrap();
        let capture = crate::spans::capture::Capture::default();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(capture.clone()));
        let _guard = tracing::dispatcher::set_default(&dispatch);

        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        storage
            .append_spans(project(), spans_named(&[at(day(), 12, 0, 0)], "one"))
            .await
            .unwrap();
        storage.flush_now(Duration::from_secs(10)).await.unwrap();
        storage.shutdown().await.unwrap();

        let closed = capture.closed();
        let flushes: Vec<_> = closed
            .iter()
            .filter(|span| span.name == "storage.flush")
            .collect();
        assert!(
            flushes.iter().any(
                |span| span.fields.get("outcome").map(String::as_str) == Some("ok")
                    && span.fields.get("table").map(String::as_str) == Some("spans")
                    && span
                        .fields
                        .get("files")
                        .and_then(|files| files.parse::<i64>().ok())
                        .is_some_and(|files| files >= 1)
                    && span
                        .fields
                        .get("bytes")
                        .and_then(|bytes| bytes.parse::<i64>().ok())
                        .is_some_and(|bytes| bytes > 0)
            ),
            "a committed flush span with files and bytes: {flushes:?}"
        );
        assert!(
            !flushes
                .iter()
                .any(|span| span.fields.get("outcome").map(String::as_str) == Some("error")),
            "no flush span failed: {flushes:?}"
        );
    }

    #[test]
    fn large_flush_parallel_spans_and_traces_match_sequential() {
        use std::sync::Arc;

        use cetra_column::CancelToken;
        use cetra_core::ids::SpanId;

        use super::{
            LARGE_FLUSH_MIN_BYTES, LARGE_FLUSH_MIN_ROWS, flush_write_parallelism, push_spans_files,
        };
        use crate::engine::WorkerPoolExecutor;
        use crate::memtable::PartitionKey;
        use crate::statam_io::WriteParallelism;
        use crate::test_support::{span_row, span_rows, statam_rows};
        use crate::{QeRuntime, QueryMemory, engine};

        fn assert_batches_equal(left: &Batch, right: &Batch) {
            assert_eq!(left.schema().fields(), right.schema().fields());
            assert_eq!(left.num_rows(), right.num_rows());
            assert_eq!(left.selection(), right.selection());
            for col_idx in 0..left.schema().len() {
                let lc = left.column(col_idx).unwrap();
                let rc = right.column(col_idx).unwrap();
                for row in 0..left.num_rows() {
                    assert_eq!(
                        lc.get_scalar(row).unwrap(),
                        rc.get_scalar(row).unwrap(),
                        "column {col_idx} row {row} differs"
                    );
                }
            }
        }

        // Verify flush_write_parallelism uses flush_workers up to 12 without touching bg_workers.
        let runtime = QeRuntime::new(
            Arc::new(engine::admission::AsyncAdmissionPool::new(64 << 20)),
            Arc::new(engine::metadata_cache::MetadataCache::new(64 << 20)),
            Arc::new(cetra_query::exec::SpillManager::with_fixed_cap(
                std::path::PathBuf::new(),
                0,
            )),
            16,
            QueryMemory {
                initial: 1 << 20,
                cap: 64 << 20,
                wait: Duration::from_secs(1),
            },
        );
        let par_cfg =
            flush_write_parallelism(&runtime, 1, LARGE_FLUSH_MIN_BYTES, LARGE_FLUSH_MIN_ROWS);
        assert_eq!(par_cfg.write_threads, 12);
        assert!(par_cfg.executor.is_some());
        assert!(format!("{runtime:?}").contains("bg_workers_initialized: false"));

        let mut spans_vec = Vec::with_capacity(240);
        let base_ts = at(day(), 12, 0, 0);
        for trace in (0_u16..60).rev() {
            for span_idx in (0_u8..4).rev() {
                let mut s = span_row(
                    trace,
                    span_idx,
                    base_ts + i64::from(trace) * 1_000 + i64::from(span_idx),
                    base_ts + 500_000 + i64::from(trace) * 10 + i64::from(span_idx),
                );
                s.span_id = SpanId::from_bytes([
                    (trace >> 8) as u8,
                    trace as u8,
                    span_idx + 1,
                    1,
                    2,
                    3,
                    4,
                    5,
                ])
                .unwrap();
                s.name = format!("span-{trace}-{span_idx}");
                s.input = Some(format!("input-payload-{trace}-{span_idx}-").repeat(32));
                spans_vec.push(s);
            }
        }
        let batch = span_rows(&spans_vec);
        let key = PartitionKey {
            project: project(),
            day: day(),
        };

        let temp_dir = tempfile::tempdir().unwrap();
        let objects = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::objects::Objects::new(
                &config_in(temp_dir.path()),
                crate::hooks::Hooks::default(),
            ))
            .unwrap();

        let mut seq_files = Vec::new();
        let mut seq_sources = Vec::new();
        push_spans_files(
            &objects,
            &mut seq_files,
            &mut seq_sources,
            &key,
            batch.clone(),
            7,
            WriteParallelism::default(),
        )
        .unwrap();

        let pool = runtime.flush_workers().unwrap();
        let mut par_files = Vec::new();
        let mut par_sources = Vec::new();
        push_spans_files(
            &objects,
            &mut par_files,
            &mut par_sources,
            &key,
            batch,
            7,
            WriteParallelism {
                write_threads: 4,
                executor: Some(Arc::new(WorkerPoolExecutor::new(
                    pool,
                    CancelToken::new(),
                    4,
                ))),
            },
        )
        .unwrap();

        assert_eq!(seq_files.len(), 2);
        assert_eq!(par_files.len(), 2);
        assert_eq!(seq_sources.len(), 1);
        assert_eq!(par_sources.len(), 1);
        assert_eq!(par_sources[0], (par_files[1].meta.id, par_files[0].meta.id));

        for idx in 0..2 {
            let sm = &seq_files[idx].meta;
            let pm = &par_files[idx].meta;
            assert_eq!(pm.table, sm.table);
            assert_eq!(pm.rows, sm.rows);
            assert_eq!(pm.min_time, sm.min_time);
            assert_eq!(pm.max_time, sm.max_time);
            assert_eq!(pm.min_ingest_time, sm.min_ingest_time);
            assert_eq!(pm.max_ingest_time, sm.max_ingest_time);
            assert_eq!(pm.deletions_applied_seq, sm.deletions_applied_seq);

            let seq_decoded = statam_rows(seq_files[idx].payload.read_bytes(), None);
            let par_decoded = statam_rows(par_files[idx].payload.read_bytes(), None);
            assert_batches_equal(&seq_decoded, &par_decoded);
        }
    }

    fn temp_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return found;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(temp_files(&path));
            } else if crate::objects::is_temp_name(&entry.file_name()) {
                found.push(path);
            }
        }
        found
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn local_flush_streams_via_temp_and_cleans_up_on_stage_fault() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(anchor_config(dir.path())).await.unwrap();
        let hooks = storage.hooks().clone();
        hooks.arm_fail(HookPoint::FlushAfterStage);
        hooks.hold(HookPoint::FlushAfterStage);

        storage
            .append_spans(
                project(),
                crate::test_support::span_rows(&[
                    crate::test_support::span_row(1, 0, ingest(), ingest()),
                    crate::test_support::span_row(2, 0, ingest(), ingest()),
                ]),
            )
            .await
            .unwrap();
        wait_for_pause(&hooks, HookPoint::FlushAfterStage).await;

        let objects_dir = dir.path().join("objects");
        assert!(
            !temp_files(&objects_dir).is_empty(),
            "spans L0 flush streams into a temp file before staging"
        );

        hooks.hold(HookPoint::FlushAfterWrite);
        hooks.release(HookPoint::FlushAfterStage);
        wait_until("failed flush cleans up temp files", || {
            temp_files(&objects_dir).is_empty()
        })
        .await;
        assert!(
            storage.catalog_files(Table::Spans).is_empty(),
            "failed flush did not commit"
        );

        hooks.release(HookPoint::FlushAfterWrite);
        storage.flush_now(Duration::from_secs(15)).await.unwrap();

        assert!(hooks.hits(HookPoint::FlushAfterStage) >= 2);
        assert!(temp_files(&objects_dir).is_empty());
        assert_eq!(storage.catalog_files(Table::Spans).len(), 1);

        let query = storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .unwrap();
        let ctx = QueryContext::new(query, None).unwrap();
        let counted = rows(&ctx, "SELECT count(*) AS n FROM spans").await;
        assert_eq!(counted[0]["n"].as_i64().unwrap(), 2);

        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pipelined_flush_drains_multiple_prefrozen_memtables_and_deletes_wal() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_in(dir.path());
        config.flush.max_bytes = ByteSize::mib(1);
        config.memtable.hard_limit = ByteSize::mib(64);
        let storage = Storage::open(config).await.unwrap();
        let hooks = storage.hooks().clone();
        hooks.hold(HookPoint::FlushAfterFreeze);

        let large_input = "x".repeat(1024 * 1024);
        let mut expected_traces = Vec::new();
        for trace in 1_u16..=3 {
            let mut row = crate::test_support::span_row(trace, 0, ingest(), ingest());
            row.input = Some(large_input.clone());
            expected_traces.push(*row.trace_id.as_bytes());
            storage
                .append_spans(project(), crate::test_support::span_rows(&[row]))
                .await
                .unwrap();
        }
        wait_for_pause(&hooks, HookPoint::FlushAfterFreeze).await;

        hooks.release(HookPoint::FlushAfterFreeze);
        storage.flush_now(Duration::from_secs(15)).await.unwrap();

        let query = storage
            .query(project(), QueryOptions::new(None, None))
            .await
            .unwrap();
        let ctx = QueryContext::new(query, None).unwrap();
        let counted = rows(&ctx, "SELECT count(*) AS n FROM spans").await;
        assert_eq!(counted[0]["n"].as_i64().unwrap(), 3);

        let mut actual_traces = Vec::new();
        for file in storage.catalog_files(Table::Spans) {
            actual_traces.extend(trace_ids_of(&object_rows(dir.path(), &file)));
        }
        actual_traces.sort();
        expected_traces.sort();
        assert_eq!(actual_traces, expected_traces);

        let wal_dir = dir.path().join("wal").join("spans");
        wait_until("WAL drained", || {
            wal_names(&wal_dir) == vec![crate::wal::segment_name(4)]
        })
        .await;

        storage.shutdown().await.unwrap();

        let entries: Vec<String> = wal_names(&wal_dir);
        assert_eq!(
            entries.len(),
            1,
            "only the empty open segment remains: {entries:?}"
        );
        assert_eq!(
            std::fs::read(wal_dir.join(&entries[0])).unwrap(),
            crate::wal::segment::segment_header()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pre_prepared_is_discarded_when_deletion_registers_between_flushes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_in(dir.path());
        config.flush.max_bytes = ByteSize::mib(1);
        config.memtable.hard_limit = ByteSize::mib(64);
        config.flush.max_age = Duration::from_secs(3_600);
        let storage = Storage::open(config).await.unwrap();
        let hooks = storage.hooks().clone();
        hooks.hold(HookPoint::FlushAfterFreeze);

        let large_input = "x".repeat(1024 * 1024);
        let mut row1 = crate::test_support::span_row(1, 0, ingest(), ingest());
        row1.input = Some(large_input.clone());
        storage
            .append_spans(project(), crate::test_support::span_rows(&[row1]))
            .await
            .unwrap();
        wait_for_pause(&hooks, HookPoint::FlushAfterFreeze).await;

        let mut row2 = crate::test_support::span_row(2, 0, ingest(), ingest());
        row2.input = Some(large_input);
        let row3 = crate::test_support::span_row(3, 0, ingest(), ingest());
        storage
            .append_spans(project(), crate::test_support::span_rows(&[row2, row3]))
            .await
            .unwrap();

        hooks.hold(HookPoint::FlushAfterWrite);
        hooks.release(HookPoint::FlushAfterFreeze);
        wait_for_pause(&hooks, HookPoint::FlushAfterWrite).await;

        storage
            .register_deletion(traces_deletion(&[2], ingest()))
            .await
            .unwrap();

        hooks.release(HookPoint::FlushAfterWrite);
        storage.flush_now(Duration::from_secs(15)).await.unwrap();

        let mut flushed_traces = Vec::new();
        for file in storage.catalog_files(Table::Spans) {
            flushed_traces.extend(trace_ids_of(&object_rows(dir.path(), &file)));
        }
        let trace1 = *crate::test_support::span_row(1, 0, 0, 0)
            .trace_id
            .as_bytes();
        let trace2 = *crate::test_support::span_row(2, 0, 0, 0)
            .trace_id
            .as_bytes();
        let trace3 = *crate::test_support::span_row(3, 0, 0, 0)
            .trace_id
            .as_bytes();
        assert!(flushed_traces.contains(&trace1), "trace 1 must be flushed");
        assert!(!flushed_traces.contains(&trace2), "trace 2 must be dropped");
        assert!(flushed_traces.contains(&trace3), "trace 3 must be flushed");
        assert_eq!(flushed_traces.len(), 2);

        storage.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_warms_metadata_cache_on_commit_and_not_on_failed_commit() {
        // 1. Committed flush immediately warms MetadataCache for both `spans` and `traces` L0 files.
        let dir1 = tempfile::tempdir().unwrap();
        let storage1 = Storage::open(anchor_config(dir1.path())).await.unwrap();
        storage1
            .append_spans(
                project(),
                crate::test_support::span_rows(&[
                    crate::test_support::span_row(1, 0, ingest(), ingest()),
                    crate::test_support::span_row(2, 0, ingest(), ingest()),
                ]),
            )
            .await
            .unwrap();
        storage1.flush_now(Duration::from_secs(15)).await.unwrap();

        let spans_files = storage1.catalog_files(Table::Spans);
        let traces_files = storage1.catalog_files(FileTable::Traces);
        assert_eq!(spans_files.len(), 1);
        assert_eq!(traces_files.len(), 1);
        for file in spans_files.iter().chain(traces_files.iter()) {
            assert!(
                storage1
                    .qe_runtime
                    .metadata_cache
                    .get_statam(file.id)
                    .is_some(),
                "committed L0 file {} must be pre-warmed in MetadataCache",
                file.path
            );
        }
        storage1.shutdown().await.unwrap();

        // 2. Failed flush attempt after object write does NOT pollute MetadataCache; retry commits
        //    and warms only the committed files.
        let dir2 = tempfile::tempdir().unwrap();
        let storage2 = Storage::open(anchor_config(dir2.path())).await.unwrap();
        let hooks = storage2.hooks().clone();
        hooks.arm_fail(HookPoint::FlushAfterWrite);
        hooks.hold(HookPoint::FlushAfterWrite);

        storage2
            .append_spans(
                project(),
                crate::test_support::span_rows(&[
                    crate::test_support::span_row(10, 0, ingest(), ingest()),
                    crate::test_support::span_row(11, 0, ingest(), ingest()),
                ]),
            )
            .await
            .unwrap();
        wait_for_pause(&hooks, HookPoint::FlushAfterWrite).await;

        hooks.hold(HookPoint::FlushAfterStage);
        hooks.release(HookPoint::FlushAfterWrite);
        wait_for_pause(&hooks, HookPoint::FlushAfterStage).await;

        assert_eq!(
            storage2.qe_runtime.metadata_cache.bytes(),
            0,
            "failed flush attempt must not pollute MetadataCache"
        );
        assert!(storage2.catalog_files(Table::Spans).is_empty());

        hooks.release(HookPoint::FlushAfterStage);
        storage2.flush_now(Duration::from_secs(15)).await.unwrap();

        let committed_spans = storage2.catalog_files(Table::Spans);
        let committed_traces = storage2.catalog_files(FileTable::Traces);
        assert_eq!(committed_spans.len(), 1);
        assert_eq!(committed_traces.len(), 1);
        for file in committed_spans.iter().chain(committed_traces.iter()) {
            assert!(
                storage2
                    .qe_runtime
                    .metadata_cache
                    .get_statam(file.id)
                    .is_some(),
                "committed retry L0 file {} must be pre-warmed in MetadataCache",
                file.path
            );
        }
        assert!(storage2.qe_runtime.metadata_cache.bytes() > 0);

        storage2.shutdown().await.unwrap();
    }
}
