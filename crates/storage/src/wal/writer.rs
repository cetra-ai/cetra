//! One writer task per table.
//!
//! Spec 03 §1. Appends are queued, grouped, written, and acknowledged in
//! sequence order. The task owns the open segment and is the only inserter
//! into the memtable. A write that fails ends the task and truncates the
//! group. A sync that fails ends the task without touching the file again, so
//! the group may be replayed after a restart. Nothing is retried.

use std::io;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cetra_column::Batch;
use cetra_core::ids::ProjectId;
use futures::FutureExt as _;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::AppendReceipt;
use crate::config::WalSync;
use crate::error::{AppendError, WalError};
use crate::fs::{self, OpenOptions};
use crate::hooks::{HookPoint, Hooks};
use crate::memtable::Memtable;
use crate::read_state::{Published, ReadState};
use crate::wal::record::{HEADER_LEN, encode_header, encode_payload};
use crate::wal::segment::{SEGMENT_HEADER_LEN, SegmentWriter};
use crate::wal::{Table, segment_name};

/// Queue depth for appends waiting on the writer.
///
/// A full channel makes `append` wait. That is the backpressure for a burst
/// that outruns group commit.
pub(crate) const CHANNEL_CAPACITY: usize = 1024;

/// One append waiting for the writer.
pub(crate) struct AppendRequest {
    /// Project that owns the rows.
    pub project: ProjectId,
    /// Rows to write. The schema is the table's columnar schema.
    pub batch: Batch,
    /// Pre-encoded WAL batch payload from [`encode_payload`].
    pub payload: Vec<u8>,
    /// Completed when the group is acknowledged, or when it fails.
    pub ack: oneshot::Sender<Result<AppendReceipt, AppendError>>,
}

/// Why [`WriterShared::rotate`] did not start a new segment.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RotateError {
    /// The writer task has exited, so it cannot rotate.
    #[error("the WAL writer stopped before rotating")]
    Stopped,
    /// The old segment could not be synced, or the new one not created.
    #[error(transparent)]
    Wal(#[from] WalError),
}

/// A flush asking the writer to start a new segment. See [`WriterShared::rotate`].
struct RotateRequest {
    ack: oneshot::Sender<Result<bool, WalError>>,
}

/// Queue depth for rotation requests. Only the table's flush task sends them, one at a time.
const ROTATE_CAPACITY: usize = 1;

/// State the append path reads without taking the memtable lock.
#[derive(Debug)]
pub(crate) struct WriterShared {
    failed: AtomicBool,
    /// The writer task panicked (D198). Also sets `failed`. The memtable may be half-updated,
    /// so the flush task takes nothing from it any more; the restart replays the WAL.
    panicked: AtomicBool,
    /// Set by [`crate::Storage::flush_now`]: the flush task flushes whatever the
    /// memtable holds, regardless of `flush.max_bytes` and `flush.max_age`.
    force_flush: AtomicBool,
    memtable_bytes: AtomicU64,
    memtable: Mutex<Memtable>,
    /// Rotation requests from the flush task.
    rotate_tx: mpsc::Sender<RotateRequest>,
    /// Wakes the table's flush task once the active memtable reaches `flush.max_bytes`.
    ///
    /// [`insert_all`] pre-freezes `active` once it reaches `flush.max_bytes` and
    /// wakes the flush task. A notify with no waiter is kept, so a flush that is
    /// between waits still sees it. A memtable that is already over the
    /// threshold at open does not notify until the next group; the flush task
    /// also reads `active_bytes` and `has_frozen`.
    pub(crate) flush_notify: Arc<Notify>,
}

impl WriterShared {
    /// The writer task has stopped on an I/O error.
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// The memtable may be half-updated: the writer task panicked, or a panic poisoned the
    /// memtable lock (D198). The flush task takes nothing from it once this is true.
    pub(crate) fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire) || self.memtable.is_poisoned()
    }

    /// Set or clear the forced flush of [`crate::Storage::flush_now`].
    pub(crate) fn set_force_flush(&self, on: bool) {
        self.force_flush.store(on, Ordering::Release);
    }

    /// A forced flush is requested.
    pub(crate) fn force_flush(&self) -> bool {
        self.force_flush.load(Ordering::Acquire)
    }

    /// Bytes of the active and frozen memtables, for the backpressure check.
    pub(crate) fn memtable_bytes(&self) -> u64 {
        self.memtable_bytes.load(Ordering::Acquire)
    }

    /// Stores the byte count last computed under the memtable lock.
    pub(crate) fn set_memtable_bytes(&self, bytes: u64) {
        self.memtable_bytes.store(bytes, Ordering::Release);
    }

    /// The live memtable. Only the writer inserts.
    pub(crate) fn memtable(&self) -> &Mutex<Memtable> {
        &self.memtable
    }

    /// Asks the writer to start a new segment when the open one holds records, so
    /// the flush that follows can delete the segment it leaves behind.
    ///
    /// The writer rotates between groups. It answers `Ok(false)` and creates
    /// nothing when the open segment is empty. A writer that has exited answers
    /// [`RotateError::Stopped`].
    pub(crate) async fn rotate(&self) -> Result<bool, RotateError> {
        let (ack, rx) = oneshot::channel();
        self.rotate_tx
            .send(RotateRequest { ack })
            .await
            .map_err(|_| RotateError::Stopped)?;
        rx.await
            .map_err(|_| RotateError::Stopped)?
            .map_err(RotateError::Wal)
    }
}

/// Handle to a running writer task.
///
/// The sender and the task sit behind a mutex so [`Self::shutdown`] can run
/// while other tasks still call [`Self::append`].
#[derive(Debug)]
pub(crate) struct WalWriterHandle {
    tx: Mutex<Option<mpsc::Sender<AppendRequest>>>,
    state: Arc<WriterShared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

/// Why [`WalWriterHandle::shutdown`] did not finish cleanly.
#[derive(Debug)]
pub(crate) enum WriterExit {
    /// The task stopped after a WAL error.
    Failed,
    /// The task was cancelled or aborted; a panic is caught and reported as `Failed` (D198).
    Panicked,
}

/// Encodes a batch's sequence-independent WAL payload frame for off-reactor preparation.
pub(crate) fn encode_batch_payload(batch: &Batch) -> Result<Vec<u8>, AppendError> {
    encode_payload(batch).map_err(|_| AppendError::InvalidBatch {
        reason: "unencodable batch",
    })
}

impl WalWriterHandle {
    /// Shared flags and the memtable.
    pub(crate) fn shared(&self) -> &Arc<WriterShared> {
        &self.state
    }

    fn open_tx(&self) -> Result<mpsc::Sender<AppendRequest>, AppendError> {
        if self.state.failed() {
            return Err(AppendError::WalFailed);
        }
        let tx = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.as_ref().cloned()
        };
        tx.ok_or_else(|| {
            if self.state.failed() {
                AppendError::WalFailed
            } else {
                AppendError::ShuttingDown
            }
        })
    }

    async fn send_encoded(
        &self,
        tx: mpsc::Sender<AppendRequest>,
        project: ProjectId,
        batch: Batch,
        payload: Vec<u8>,
    ) -> Result<AppendReceipt, AppendError> {
        let (ack, rx) = oneshot::channel();
        let request = AppendRequest {
            project,
            batch,
            payload,
            ack,
        };
        if tx.send(request).await.is_err() {
            return Err(if self.state.failed() {
                AppendError::WalFailed
            } else {
                AppendError::ShuttingDown
            });
        }
        rx.await.unwrap_or(Err(AppendError::WalFailed))
    }

    /// Queues `batch` and waits for its acknowledgement.
    ///
    /// A closed channel is `ShuttingDown` when the writer is healthy, and
    /// `WalFailed` when the task has already failed. A dropped ack is
    /// `WalFailed`.
    pub(crate) async fn append(
        &self,
        project: ProjectId,
        batch: Batch,
    ) -> Result<AppendReceipt, AppendError> {
        let tx = self.open_tx()?;
        let payload = encode_batch_payload(&batch)?;
        self.send_encoded(tx, project, batch, payload).await
    }

    /// Queues `batch` with a pre-encoded WAL frame payload and waits for its acknowledgement.
    pub(crate) async fn append_encoded(
        &self,
        project: ProjectId,
        batch: Batch,
        payload: Vec<u8>,
    ) -> Result<AppendReceipt, AppendError> {
        let tx = self.open_tx()?;
        self.send_encoded(tx, project, batch, payload).await
    }

    /// Clones the queue sender. Dropping every clone is what ends the task.
    #[cfg(test)]
    fn sender(&self) -> Option<mpsc::Sender<AppendRequest>> {
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .cloned()
    }

    /// Drops the sender and cancels the task.
    ///
    /// [`Storage`](crate::Storage)'s `Drop` uses this so a dropped value does
    /// not keep appending. Shutdown takes the task first; a later abort is a
    /// no-op.
    pub(crate) fn abort(&self) {
        drop(
            self.tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }

    /// Drops the sender and waits for the task to drain and exit.
    ///
    /// Interval mode syncs a dirty segment before the task finishes. The
    /// caller still has to drop every other sender; this drops the one the
    /// handle owns. A second call finds the task already finished. The failure
    /// flag is read after the task exits, so a sync that fails while shutting
    /// down is reported.
    pub(crate) async fn shutdown(&self) -> Result<(), WriterExit> {
        let state = Arc::clone(&self.state);
        drop(
            self.tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match task {
            None if state.failed() => Err(WriterExit::Failed),
            None => Ok(()),
            Some(task) => match task.await {
                Ok(()) if state.failed() => Err(WriterExit::Failed),
                Ok(()) => Ok(()),
                Err(_) => Err(WriterExit::Panicked),
            },
        }
    }
}

/// Inputs for [`spawn`]. The segment is already created at `next_seq`.
pub(crate) struct WriterParams {
    /// Table this task writes.
    pub table: Table,
    /// Directory of this table's segments.
    pub dir: PathBuf,
    /// Open segment named with `next_seq`.
    pub segment: SegmentWriter,
    /// Sequence number of the next record.
    pub next_seq: u64,
    /// When to call `fdatasync`.
    pub sync: WalSync,
    /// Soft cap on a group's WAL wire bytes (`HEADER_LEN + payload.len()`).
    pub group_max_bytes: u64,
    /// How long to wait for more requests after the first of a group.
    pub group_max_wait: Duration,
    /// Rotate once a segment reaches this size. A group may exceed it.
    pub segment_bytes: u64,
    /// Notify the flush task when the active memtable reaches this many bytes.
    pub flush_max_bytes: u64,
    /// Pause and fault points. A no-op outside tests.
    pub hooks: Hooks,
    /// Read state this table publishes into.
    pub published: Arc<Published>,
    /// Memtable restored by replay, or empty.
    pub memtable: Memtable,
}

/// Spawns the writer on the current runtime.
pub(crate) fn spawn(mut params: WriterParams) -> WalWriterHandle {
    let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (rotate_tx, rotate_rx) = mpsc::channel(ROTATE_CAPACITY);
    let bytes = u64::try_from(params.memtable.bytes()).unwrap_or(u64::MAX);
    // `run` reads the memtable from `state`. The empty table left behind is dropped.
    let memtable = std::mem::replace(&mut params.memtable, Memtable::new(params.table));
    let state = Arc::new(WriterShared {
        failed: AtomicBool::new(false),
        panicked: AtomicBool::new(false),
        force_flush: AtomicBool::new(false),
        memtable_bytes: AtomicU64::new(bytes),
        memtable: Mutex::new(memtable),
        rotate_tx,
        flush_notify: Arc::new(Notify::new()),
    });
    let task_state = Arc::clone(&state);
    let table = params.table;
    let panic_state = Arc::clone(&state);
    let task = tokio::spawn(async move {
        // A panic is a sticky WAL failure (D198): the memtable may be half-updated, so no
        // flush takes from it, and appends are refused until a restart replays the WAL.
        let outcome = AssertUnwindSafe(run(params, rx, rotate_rx, task_state))
            .catch_unwind()
            .await;
        if outcome.is_err() {
            panic_state.panicked.store(true, Ordering::Release);
            panic_state.failed.store(true, Ordering::Release);
            tracing::error!(
                table = table.name(),
                "WAL writer panicked; appends are refused until a restart"
            );
        }
    });
    WalWriterHandle {
        tx: Mutex::new(Some(tx)),
        state,
        task: Mutex::new(Some(task)),
    }
}

struct Prepared {
    project: ProjectId,
    batch: Option<Batch>,
    rows: usize,
    seq: u64,
    ack: oneshot::Sender<Result<AppendReceipt, AppendError>>,
}

struct Written {
    segment: SegmentWriter,
    /// Previous segment, when this commit rotated. Its bytes past `mark` are
    /// the group, and they are not acknowledged yet.
    previous: Option<PathBuf>,
    mark: u64,
    /// `fdatasync` ran. In interval mode the new group itself is still dirty.
    did_sync: bool,
    /// The group was synced before the ack. Only `WalSync::Always`.
    group_synced: bool,
}

struct IoJob {
    segment: SegmentWriter,
    headers: Vec<[u8; HEADER_LEN]>,
    payloads: Vec<Vec<u8>>,
    sync_first: bool,
    sync_after: bool,
    dir: PathBuf,
    next_seq: u64,
    segment_bytes: u64,
    hooks: Hooks,
}

/// A segment kept after a failed write or sync, so the task can log and stop.
struct KeptSegment {
    segment: SegmentWriter,
    error: WalError,
}

impl IoJob {
    /// Writes the group. A failed write leaves the segment back at `mark`. A
    /// failed sync leaves the file as written, with no second sync: the writer
    /// stops, and the group may be replayed after a restart.
    fn commit(mut self) -> Result<Written, Box<KeptSegment>> {
        let mark = self.segment.len();
        if self.sync_first
            && let Err(error) = self.segment.sync()
        {
            return Err(Box::new(KeptSegment {
                segment: self.segment,
                error,
            }));
        }
        if let Err(error) = self.segment.write_vectored(&self.headers, &self.payloads) {
            rewind_to(&mut self.segment, mark);
            return Err(Box::new(KeptSegment {
                segment: self.segment,
                error,
            }));
        }
        drop(std::mem::take(&mut self.payloads));
        if self.sync_after
            && let Err(error) = self.segment.sync()
        {
            return Err(Box::new(KeptSegment {
                segment: self.segment,
                error,
            }));
        }
        if self.segment.needs_rotation() {
            // Only the last segment may have an unsynced tail (spec 03 § 1), so
            // interval mode syncs the group before a newer segment exists. The
            // sync makes the group durable, so `Written` reports it synced.
            let rotation_synced = !self.sync_after;
            if rotation_synced && let Err(error) = self.segment.sync() {
                return Err(Box::new(KeptSegment {
                    segment: self.segment,
                    error,
                }));
            }
            let old_path = self.segment.path();
            match SegmentWriter::create(
                &self.dir,
                self.next_seq,
                self.segment_bytes,
                copy_hooks(&self.hooks),
            ) {
                Ok(next) => {
                    return Ok(Written {
                        segment: next,
                        previous: Some(old_path),
                        mark,
                        did_sync: self.sync_first || self.sync_after || rotation_synced,
                        group_synced: self.sync_after || rotation_synced,
                    });
                }
                Err(error) => {
                    rewind_to(&mut self.segment, mark);
                    return Err(Box::new(KeptSegment {
                        segment: self.segment,
                        error,
                    }));
                }
            }
        }
        Ok(Written {
            segment: self.segment,
            previous: None,
            mark,
            did_sync: self.sync_first || self.sync_after,
            group_synced: self.sync_after,
        })
    }
}

/// Production hooks are `Copy`. Tests share one value and have to clone it.
fn copy_hooks(hooks: &Hooks) -> Hooks {
    #[allow(clippy::clone_on_copy)]
    hooks.clone()
}

fn rewind_to(segment: &mut SegmentWriter, mark: u64) {
    if segment.len() == mark {
        return;
    }
    if let Err(err) = segment.rewind(mark) {
        tracing::error!(%err, "truncating unacknowledged WAL group");
    }
}

/// Drops a group that was written and then not acknowledged.
///
/// `dir` is the table's segment directory. The removed segment's unlink is
/// synced, so a power loss cannot bring the empty file back to sort after the
/// real active segment (spec 03 § 1).
fn discard_unacked(written: Written, dir: &Path) {
    if let Some(old) = written.previous {
        let new_path = written.segment.path();
        drop(written.segment);
        if let Err(err) = truncate_path(&old, written.mark) {
            tracing::error!(%err, "truncating unacknowledged WAL group");
        }
        if let Err(err) = fs::remove_file(&new_path) {
            tracing::error!(%err, "removing empty WAL segment");
        } else if let Err(err) = fs::sync_dir(dir) {
            tracing::error!(%err, "syncing WAL directory after removing a segment");
        }
        return;
    }
    let mut segment = written.segment;
    rewind_to(&mut segment, written.mark);
}

fn truncate_path(path: &Path, len: u64) -> Result<(), WalError> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|source| WalError::io("truncating WAL segment", path, source))?;
    file.set_len(len)
        .map_err(|source| WalError::io("truncating WAL segment", path, source))?;
    file.sync_all()
        .map_err(|source| WalError::io("syncing WAL segment", path, source))?;
    Ok(())
}

async fn sync_segment(mut segment: SegmentWriter) -> Result<SegmentWriter, Box<KeptSegment>> {
    let joined = tokio::task::spawn_blocking(move || match segment.sync() {
        Ok(()) => Ok(segment),
        Err(error) => Err(Box::new(KeptSegment { segment, error })),
    })
    .await;
    match joined {
        Ok(result) => result,
        // A panic in the blocking task is a bug. Propagate it; the segment
        // was dropped with the task. `spawn_blocking` is not cancelled.
        Err(err) => std::panic::resume_unwind(err.into_panic()),
    }
}

/// Removes the empty segment file that a failed rotation left at its name.
///
/// Replay and truncation read the next segment's name as the end of the open
/// one, so a stray file would make the open segment look finished. A missing
/// file needs nothing. A non-empty one is not ours to delete. Either an error
/// here, or a failed removal or directory fsync, returns `Err`, and the caller
/// stops the writer.
fn remove_stray_segment(dir: &Path, name: &str, hooks: &Hooks) -> Result<(), WalError> {
    let path = dir.join(name);
    let len = match fs::metadata(&path) {
        Ok(meta) => meta.len(),
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(WalError::io("removing WAL segment", &path, source)),
    };
    if len > SEGMENT_HEADER_LEN as u64 {
        return Err(WalError::io(
            "removing WAL segment",
            &path,
            io::Error::other("the segment is not empty"),
        ));
    }
    if let Some(source) = hooks.fail(HookPoint::WalSegmentCleanup) {
        return Err(WalError::io("removing WAL segment", &path, source));
    }
    fs::remove_file(&path).map_err(|source| WalError::io("removing WAL segment", &path, source))?;
    fs::sync_dir(dir).map_err(|source| WalError::io("syncing WAL directory", dir, source))
}

async fn run(
    params: WriterParams,
    mut rx: mpsc::Receiver<AppendRequest>,
    mut rotate_rx: mpsc::Receiver<RotateRequest>,
    shared: Arc<WriterShared>,
) {
    let WriterParams {
        table,
        dir,
        segment,
        mut next_seq,
        sync,
        group_max_bytes,
        group_max_wait,
        segment_bytes,
        flush_max_bytes,
        hooks,
        published,
        memtable: _,
    } = params;
    let mut segment = segment;
    let mut pending: Option<AppendRequest> = None;
    let mut rotate_now: Option<RotateRequest> = None;
    // A fast burst must not sync every group. The interval is measured from
    // task start, then from each sync.
    let mut last_sync = tokio::time::Instant::now();
    let mut dirty = false;
    let interval = match sync {
        WalSync::Always => None,
        WalSync::Interval(duration) => Some(duration),
    };

    loop {
        // The select below prefers appends, so under sustained load it never sees
        // a rotation. Take a pending one before the next group.
        if rotate_now.is_none()
            && let Ok(request) = rotate_rx.try_recv()
        {
            rotate_now = Some(request);
        }
        if let Some(request) = rotate_now.take() {
            let wanted = segment.has_records();
            if !wanted {
                let _ = request.ack.send(Ok(false));
                continue;
            }
            // Only unsynced bytes need a sync before the new file exists. A clean
            // segment already has every acknowledged byte on disk, and a failing
            // fdatasync on it must not stop the writer for an optional rotation.
            // A crash between the two files leaves both, and replay reads the old
            // one whole, so acknowledged records stay durable.
            if dirty {
                match sync_segment(segment).await {
                    Ok(synced) => segment = synced,
                    Err(kept) => {
                        segment = kept.segment;
                        let err = kept.error;
                        tracing::error!(
                            table = table.name(),
                            segment = segment.name(),
                            %err,
                            "WAL sync failed before rotation"
                        );
                        // Set the failed flag before the ack, so a caller that sees the error
                        // also sees the flag.
                        fail_queued(
                            &shared,
                            &mut rx,
                            pending.take(),
                            table,
                            segment.name(),
                            next_seq,
                            next_seq,
                        )
                        .await;
                        let _ = request.ack.send(Err(err));
                        break;
                    }
                }
                dirty = false;
                last_sync = tokio::time::Instant::now();
            }
            hooks.pause(HookPoint::WalRotate);
            let create_dir = dir.clone();
            let create_hooks = copy_hooks(&hooks);
            let created = tokio::task::spawn_blocking(move || {
                SegmentWriter::create(&create_dir, next_seq, segment_bytes, create_hooks)
            })
            .await;
            match created {
                Ok(Ok(next)) => {
                    // The old segment was synced above, so dropping it loses nothing.
                    segment = next;
                    let _ = request.ack.send(Ok(true));
                }
                Ok(Err(error)) => {
                    // The open segment is still in use, so the writer keeps going, but
                    // only once the failed create's empty file at the next name is gone.
                    tracing::warn!(table = table.name(), %error, "WAL rotation failed");
                    let stray = segment_name(next_seq);
                    let cleanup = remove_stray_segment(&dir, &stray, &hooks);
                    let cleaned = cleanup.is_ok();
                    if let Err(err) = cleanup {
                        tracing::error!(
                            table = table.name(),
                            segment = stray.as_str(),
                            %err,
                            "WAL rotation cleanup failed"
                        );
                    }
                    if !cleaned {
                        fail_queued(
                            &shared,
                            &mut rx,
                            pending.take(),
                            table,
                            segment.name(),
                            next_seq,
                            next_seq,
                        )
                        .await;
                        let _ = request.ack.send(Err(error));
                        break;
                    }
                    let _ = request.ack.send(Err(error));
                }
                // A panic in the blocking task is a bug. Propagate it, as `sync_segment` does.
                Err(err) => std::panic::resume_unwind(err.into_panic()),
            }
            continue;
        }
        let first = if let Some(request) = pending.take() {
            request
        } else {
            let sync_at = last_sync + interval.unwrap_or(Duration::from_secs(3600));
            let idle_sync = interval.is_some() && dirty;
            tokio::select! {
                biased;
                incoming = rx.recv() => {
                    match incoming {
                        Some(request) => request,
                        None => {
                            if dirty {
                                match sync_segment(segment).await {
                                    Ok(_) => {}
                                    Err(kept) => {
                                        segment = kept.segment;
                                        let err = kept.error;
                                        tracing::error!(
                                            table = table.name(),
                                            segment = segment.name(),
                                            %err,
                                            "WAL sync failed"
                                        );
                                        fail_queued(
                                            &shared,
                                            &mut rx,
                                            pending.take(),
                                            table,
                                            segment.name(),
                                            next_seq,
                                            next_seq,
                                        )
                                        .await;
                                    }
                                }
                            }
                            break;
                        }
                    }
                }
                _ = tokio::time::sleep_until(sync_at), if idle_sync => {
                    match sync_segment(segment).await {
                        Ok(synced) => {
                            segment = synced;
                            dirty = false;
                            last_sync = tokio::time::Instant::now();
                            continue;
                        }
                        Err(kept) => {
                            segment = kept.segment;
                            let err = kept.error;
                            tracing::error!(
                                table = table.name(),
                                segment = segment.name(),
                                %err,
                                "WAL sync failed"
                            );
                            fail_queued(
                                &shared,
                                &mut rx,
                                pending.take(),
                                table,
                                segment.name(),
                                next_seq,
                                next_seq,
                            )
                            .await;
                            break;
                        }
                    }
                }
                Some(request) = rotate_rx.recv() => {
                    rotate_now = Some(request);
                    continue;
                }
            }
        };

        let wire_len = |req: &AppendRequest| as_u64(HEADER_LEN.saturating_add(req.payload.len()));
        let arrived = tokio::time::Instant::now();
        let deadline = arrived + group_max_wait;
        let mut group_bytes = wire_len(&first);
        let mut requests = vec![first];
        let mut closed = false;
        while group_bytes < group_max_bytes {
            match rx.try_recv() {
                Ok(request) => {
                    let next = group_bytes.saturating_add(wire_len(&request));
                    // A group may exceed the cap only when it holds one request.
                    if next > group_max_bytes {
                        pending = Some(request);
                        break;
                    }
                    group_bytes = next;
                    requests.push(request);
                    continue;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(request)) => {
                    let next = group_bytes.saturating_add(wire_len(&request));
                    // A group may exceed the cap only when it holds one request.
                    if next > group_max_bytes {
                        pending = Some(request);
                        break;
                    }
                    group_bytes = next;
                    requests.push(request);
                }
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_elapsed) => break,
            }
        }

        let mut headers = Vec::with_capacity(requests.len());
        let mut payloads = Vec::with_capacity(requests.len());
        let mut prepared = Vec::with_capacity(requests.len());
        for request in requests {
            let seq = next_seq;
            next_seq = next_seq.saturating_add(1);
            headers.push(encode_header(seq, &request.payload));
            payloads.push(request.payload);
            prepared.push(Prepared {
                project: request.project,
                rows: request.batch.num_rows(),
                batch: Some(request.batch),
                seq,
                ack: request.ack,
            });
        }

        let first_seq = prepared[0].seq;
        let last_seq = prepared[prepared.len() - 1].seq;
        let sync_after = interval.is_none();
        let sync_first = match interval {
            Some(interval) => dirty && last_sync.elapsed() >= interval,
            None => false,
        };
        let segment_label = segment.name().to_owned();
        let job = IoJob {
            segment,
            headers,
            payloads,
            sync_first,
            sync_after,
            dir: dir.clone(),
            next_seq,
            segment_bytes,
            hooks: copy_hooks(&hooks),
        };
        let written = match tokio::task::spawn_blocking(move || job.commit()).await {
            Ok(Ok(written)) => written,
            Ok(Err(kept)) => {
                segment = kept.segment;
                let err = kept.error;
                tracing::error!(
                    table = table.name(),
                    segment = segment.name(),
                    first_seq,
                    last_seq,
                    %err,
                    "WAL group failed"
                );
                fail_group(&shared, prepared);
                fail_queued(
                    &shared,
                    &mut rx,
                    pending.take(),
                    table,
                    segment.name(),
                    first_seq,
                    last_seq,
                )
                .await;
                break;
            }
            Err(_join) => {
                tracing::error!(
                    table = table.name(),
                    segment = segment_label.as_str(),
                    first_seq,
                    last_seq,
                    "WAL group failed"
                );
                fail_group(&shared, prepared);
                fail_queued(
                    &shared,
                    &mut rx,
                    pending.take(),
                    table,
                    &segment_label,
                    first_seq,
                    last_seq,
                )
                .await;
                break;
            }
        };

        hooks.note_group(prepared.len(), group_bytes);
        hooks.pause(HookPoint::AfterWalSync);

        let inserted = match hooks.fail(HookPoint::AfterWalSync) {
            Some(err) => Err(err),
            None => insert_all(&shared, &mut prepared, flush_max_bytes).map_err(io::Error::other),
        };
        if let Err(err) = inserted {
            tracing::error!(
                table = table.name(),
                segment = written.segment.name(),
                first_seq,
                last_seq,
                %err,
                "WAL group failed"
            );
            discard_unacked(written, &dir);
            fail_group(&shared, prepared);
            fail_queued(
                &shared,
                &mut rx,
                pending.take(),
                table,
                &segment_label,
                first_seq,
                last_seq,
            )
            .await;
            break;
        }
        hooks.pause(HookPoint::BeforePublish);
        publish(table, &shared, &published);
        hooks.pause(HookPoint::AfterPublish);
        for item in prepared {
            let _ = item.ack.send(Ok(AppendReceipt {
                seq: item.seq,
                rows: item.rows,
            }));
        }

        if written.did_sync {
            last_sync = tokio::time::Instant::now();
        }
        dirty = !written.group_synced;
        segment = written.segment;

        if closed {
            if dirty {
                match sync_segment(segment).await {
                    Ok(_) => {}
                    Err(kept) => {
                        segment = kept.segment;
                        let err = kept.error;
                        tracing::error!(
                            table = table.name(),
                            segment = segment.name(),
                            %err,
                            "WAL sync failed"
                        );
                        fail_queued(
                            &shared,
                            &mut rx,
                            pending.take(),
                            table,
                            segment.name(),
                            next_seq,
                            next_seq,
                        )
                        .await;
                    }
                }
            }
            break;
        }
    }
}

fn insert_all(
    shared: &WriterShared,
    prepared: &mut [Prepared],
    flush_max_bytes: u64,
) -> Result<(), crate::error::MemtableError> {
    let notify = {
        let mut memtable = shared
            .memtable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for item in prepared {
            let batch = item.batch.take().ok_or_else(|| {
                crate::error::MemtableError::from_column(cetra_column::ColumnError::InvalidBatch {
                    reason: "prepared WAL batch already consumed",
                })
            })?;
            if let Err(error) = memtable.insert(item.project, batch, item.seq) {
                // The memtable may hold part of the group, so no flush takes from it (D198).
                shared.panicked.store(true, Ordering::Release);
                return Err(error);
            }
        }
        let threshold = usize::try_from(flush_max_bytes).unwrap_or(usize::MAX);
        let pre_froze = memtable.freeze_active_if_over(threshold);
        let bytes = u64::try_from(memtable.bytes()).unwrap_or(u64::MAX);
        let active = u64::try_from(memtable.active_bytes()).unwrap_or(u64::MAX);
        shared.set_memtable_bytes(bytes);
        pre_froze || active >= flush_max_bytes
    };
    if notify {
        shared.flush_notify.notify_one();
    }
    Ok(())
}

fn publish(table: Table, shared: &WriterShared, published: &Published) {
    // Lock order: this table's memtable, then `Published`.
    // `Committer::commit` holds the committer mutex across its `publish`
    // closure, and that closure may take these two. Never take `Published`
    // first, and never take a memtable lock while waiting for the committer.
    let memtable = shared
        .memtable
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let snapshot = memtable.snapshot();
    published.replace(|state| match table {
        Table::Spans => ReadState {
            spans: snapshot.clone(),
            scores: Arc::clone(&state.scores),
            catalog: Arc::clone(&state.catalog),
            tombstones: Arc::clone(&state.tombstones),
            projects: Arc::clone(&state.projects),
        },
        Table::Scores => ReadState {
            spans: Arc::clone(&state.spans),
            scores: snapshot.clone(),
            catalog: Arc::clone(&state.catalog),
            tombstones: Arc::clone(&state.tombstones),
            projects: Arc::clone(&state.projects),
        },
    });
    drop(memtable);
}

fn fail_group(shared: &WriterShared, prepared: Vec<Prepared>) {
    // Set the flag before the acks, so a caller that observes `WalFailed`
    // also observes `failed`.
    shared.failed.store(true, Ordering::Release);
    for item in prepared {
        let _ = item.ack.send(Err(AppendError::WalFailed));
    }
}

async fn fail_queued(
    shared: &WriterShared,
    rx: &mut mpsc::Receiver<AppendRequest>,
    pending: Option<AppendRequest>,
    table: Table,
    segment: &str,
    first_seq: u64,
    last_seq: u64,
) {
    shared.failed.store(true, Ordering::Release);
    tracing::error!(
        table = table.name(),
        segment,
        first_seq,
        last_seq,
        "WAL writer stopped"
    );
    if let Some(request) = pending {
        let _ = request.ack.send(Err(AppendError::WalFailed));
    }
    // Close before draining and await `recv()` until `None`: a caller whose
    // `tx.send().await` already reserved a permit before `close()` may push
    // its request after a synchronous `try_recv()` loop finishes. Waiting until
    // `recv().await` returns `None` guarantees every in-flight permit has either
    // sent (and been failed here) or dropped, so no `ack` oneshot stays
    // stranded in the channel while `WalWriterHandle` is alive.
    rx.close();
    while let Some(request) = rx.recv().await {
        let _ = request.ack.send(Err(AppendError::WalFailed));
    }
}

fn as_u64(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use cetra_column::{Column, FlatData};
    use cetra_core::ids::ProjectId;
    use cetra_core::schema::spans::START_TIME;

    use super::*;
    use crate::config::WalSync;
    use crate::hooks::HookPoint;
    use crate::read_state::{Published, ReadState};
    use crate::wal::replay::replay;
    use crate::wal::{Table, parse_segment_name, segment_name, spans_at, truncate_segments};

    struct Running {
        handle: WalWriterHandle,
        published: Arc<Published>,
        dir: tempfile::TempDir,
        hooks: Hooks,
    }

    fn open_writer(
        sync: WalSync,
        group_max_bytes: u64,
        group_max_wait: Duration,
        segment_bytes: u64,
    ) -> Running {
        open_writer_with_flush(
            sync,
            group_max_bytes,
            group_max_wait,
            segment_bytes,
            u64::MAX,
        )
    }

    fn open_writer_with_flush(
        sync: WalSync,
        group_max_bytes: u64,
        group_max_wait: Duration,
        segment_bytes: u64,
        flush_max_bytes: u64,
    ) -> Running {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks::default();
        let segment = SegmentWriter::create(dir.path(), 1, segment_bytes, hooks.clone()).unwrap();
        let published = Arc::new(Published::new(ReadState::empty()));
        let handle = spawn(WriterParams {
            table: Table::Spans,
            dir: dir.path().to_path_buf(),
            segment,
            next_seq: 1,
            sync,
            group_max_bytes,
            group_max_wait,
            segment_bytes,
            flush_max_bytes,
            hooks: hooks.clone(),
            published: Arc::clone(&published),
            memtable: Memtable::new(Table::Spans),
        });
        Running {
            handle,
            published,
            dir,
            hooks,
        }
    }

    fn project() -> ProjectId {
        "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap()
    }

    async fn append_at(handle: &WalWriterHandle, start: i64) -> Result<AppendReceipt, AppendError> {
        let batch = spans_at(&[start]);
        handle.append(project(), batch).await
    }

    fn batch_bytes() -> u64 {
        let batch = spans_at(&[0]);
        u64::try_from(batch.memory_bytes()).unwrap()
    }

    fn wal_record_bytes(start: i64) -> u64 {
        u64::try_from(HEADER_LEN + encode_payload(&spans_at(&[start])).unwrap().len()).unwrap()
    }

    async fn wait_for(mut ready: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "timed out waiting for the writer"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn published_rows(published: &Published) -> usize {
        published
            .load()
            .spans
            .partitions
            .values()
            .flatten()
            .map(|batch| batch.batch.num_rows())
            .sum()
    }

    fn memtable_starts(shared: &WriterShared) -> Vec<i64> {
        let guard = shared.memtable().lock().unwrap();
        let mut times = Vec::new();
        for batches in guard.partitions().values() {
            for batch in batches {
                let column = batch
                    .batch
                    .column_by_name(START_TIME)
                    .expect("start_time column");
                let Column::Flat(flat) = column else {
                    panic!("expected flat start_time column");
                };
                let FlatData::TimestampNs { values, .. } = flat.data() else {
                    panic!("expected timestamp ns column");
                };
                times.extend_from_slice(values);
            }
        }
        times
    }

    fn replay_seqs(dir: &Path) -> Vec<u64> {
        let mut seqs = Vec::new();
        replay(dir, Table::Spans, 0, false, &mut |seq, _batch| {
            seqs.push(seq);
            Ok(())
        })
        .unwrap();
        seqs
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_appends_land_in_seq_order() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(50),
            64 * 1024 * 1024,
        );
        let handle = Arc::new(running.handle);
        let mut tasks = Vec::new();
        for start in 0..16 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move {
                let receipt = append_at(&handle, start).await.unwrap();
                (start, receipt)
            }));
        }
        let mut pairs = Vec::new();
        for task in tasks {
            pairs.push(task.await.unwrap());
        }
        pairs.sort_by_key(|(_, receipt)| receipt.seq);
        let seqs: Vec<u64> = pairs.iter().map(|(_, receipt)| receipt.seq).collect();
        assert_eq!(seqs, (1..=16).collect::<Vec<_>>());
        let expected: Vec<i64> = pairs.iter().map(|(start, _)| *start).collect();
        assert_eq!(memtable_starts(handle.shared()), expected);
        assert_eq!(
            handle.shared().memtable_bytes(),
            u64::try_from(handle.shared().memtable().lock().unwrap().bytes()).unwrap()
        );
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_group_carries_several_requests() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_secs(1),
            64 * 1024 * 1024,
        );
        running.hooks.hold(HookPoint::AfterWalSync);
        let handle = Arc::new(running.handle);
        let mut tasks = Vec::new();
        for start in 0..8 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move {
                append_at(&handle, start).await.unwrap()
            }));
        }
        let hooks = running.hooks.clone();
        wait_for(|| hooks.groups().len() == 1 && hooks.waiting_at(HookPoint::AfterWalSync) > 0)
            .await;
        assert_eq!(hooks.groups()[0].0, 8);
        hooks.release(HookPoint::AfterWalSync);
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(hooks.groups().len(), 1);
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_group_stays_within_group_max_bytes() {
        let max_rec = (0..4).map(wal_record_bytes).max().unwrap();
        let running = open_writer(
            WalSync::Always,
            max_rec * 2,
            Duration::from_millis(500),
            64 * 1024 * 1024,
        );
        let handle = Arc::new(running.handle);
        let mut tasks = Vec::new();
        for start in 0..4 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move {
                append_at(&handle, start).await.unwrap()
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let groups = running.hooks.groups();
        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        for (requests, bytes) in groups {
            assert_eq!(requests, 2);
            assert!(bytes <= max_rec * 2);
        }
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();

        let running = open_writer(
            WalSync::Always,
            1,
            Duration::from_millis(10),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        let groups = running.hooks.groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, 1);
        assert!(groups[0].1 > 1);
        running.handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_batch_is_visible_after_publish_and_before_the_ack() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(20),
            64 * 1024 * 1024,
        );
        running.hooks.hold(HookPoint::AfterWalSync);
        running.hooks.hold(HookPoint::AfterPublish);
        let handle = Arc::new(running.handle);
        let append = {
            let handle = Arc::clone(&handle);
            tokio::spawn(async move { append_at(&handle, 5).await.unwrap() })
        };
        let hooks = running.hooks.clone();
        wait_for(|| hooks.waiting_at(HookPoint::AfterWalSync) > 0).await;
        assert_eq!(published_rows(&running.published), 0);
        hooks.release(HookPoint::AfterWalSync);
        wait_for(|| hooks.waiting_at(HookPoint::AfterPublish) > 0).await;
        assert_eq!(published_rows(&running.published), 1);
        assert!(!append.is_finished());
        hooks.release(HookPoint::AfterPublish);
        let receipt = append.await.unwrap();
        assert_eq!(receipt.rows, 1);
        assert_eq!(published_rows(&running.published), 1);
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_error_acks_wal_failed_and_replay_keeps_acked_records() {
        let size = (2..5).map(wal_record_bytes).min().unwrap();
        let running = open_writer(
            WalSync::Always,
            size,
            Duration::from_millis(50),
            64 * 1024 * 1024,
        );
        let first = append_at(&running.handle, 1).await.unwrap();
        running.hooks.arm_fail(HookPoint::WalWrite);
        let handle = Arc::new(running.handle);
        let mut tasks = Vec::new();
        for start in 2..5 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move { append_at(&handle, start).await }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), Err(AppendError::WalFailed));
        }
        assert!(handle.shared().failed());
        assert_eq!(append_at(&handle, 9).await, Err(AppendError::WalFailed));
        assert_eq!(replay_seqs(running.dir.path()), vec![first.seq]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sync_error_acks_wal_failed_and_replay_keeps_acked_records() {
        let size = (2..5).map(wal_record_bytes).min().unwrap();
        let running = open_writer(
            WalSync::Always,
            size,
            Duration::from_millis(50),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        running.hooks.arm_fail(HookPoint::WalSync);
        let handle = Arc::new(running.handle);
        let mut tasks = Vec::new();
        for start in 2..5 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move { append_at(&handle, start).await }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), Err(AppendError::WalFailed));
        }
        assert!(handle.shared().failed());
        // The group whose fsync failed is left as written and replays (spec 03 §1).
        assert_eq!(replay_seqs(running.dir.path()), vec![1, 2]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn interval_mode_syncs_while_idle_and_not_per_group() {
        let running = open_writer(
            WalSync::Interval(Duration::from_millis(200)),
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        for start in 0..3 {
            append_at(&running.handle, start).await.unwrap();
        }
        assert_eq!(running.hooks.hits(HookPoint::WalSync), 0);
        let hooks = running.hooks.clone();
        wait_for(|| hooks.hits(HookPoint::WalSync) >= 1).await;
        let after_idle = hooks.hits(HookPoint::WalSync);
        append_at(&running.handle, 10).await.unwrap();
        assert_eq!(hooks.hits(HookPoint::WalSync), after_idle);
        running.handle.shutdown().await.unwrap();
        assert!(hooks.hits(HookPoint::WalSync) > after_idle);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_idle_sync_error_keeps_acked_records() {
        let running = open_writer(
            WalSync::Interval(Duration::from_millis(50)),
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        running.hooks.arm_fail(HookPoint::WalSync);
        append_at(&running.handle, 1).await.unwrap();
        // The hook counts a sync before the writer records its failure, so wait for the flag.
        let shared = Arc::clone(running.handle.shared());
        wait_for(|| shared.failed()).await;
        assert_eq!(replay_seqs(running.dir.path()), vec![1]);
        assert_eq!(
            append_at(&running.handle, 2).await,
            Err(AppendError::WalFailed)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rotation_names_each_segment_with_its_first_seq() {
        let running = open_writer(WalSync::Always, u64::MAX, Duration::from_millis(5), 1);
        for start in 0..3 {
            append_at(&running.handle, start).await.unwrap();
        }
        running.handle.shutdown().await.unwrap();
        let mut nonempty = Vec::new();
        for entry in std::fs::read_dir(running.dir.path()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if parse_segment_name(&name).is_some()
                && entry.metadata().unwrap().len() > SEGMENT_HEADER_LEN as u64
            {
                nonempty.push(name.into_owned());
            }
        }
        nonempty.sort();
        let seqs: Vec<u64> = nonempty
            .iter()
            .map(|name| parse_segment_name(name).unwrap())
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        assert_eq!(replay_seqs(running.dir.path()), vec![1, 2, 3]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_drains_the_queued_group_and_ends_the_task() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_secs(1),
            64 * 1024 * 1024,
        );
        let hooks = running.hooks.clone();
        hooks.hold(HookPoint::AfterWalSync);
        let sender = running.handle.sender().unwrap();
        let state = Arc::clone(running.handle.shared());
        let mut tasks = Vec::new();
        for start in 0..4 {
            let sender = sender.clone();
            let state = Arc::clone(&state);
            tasks.push(tokio::spawn(async move {
                append_sender(&sender, &state, start).await
            }));
        }
        drop(sender);
        wait_for(|| hooks.groups().first().is_some_and(|group| group.0 == 4)).await;
        let shutdown = tokio::spawn(async move { running.handle.shutdown().await });
        hooks.release(HookPoint::AfterWalSync);
        for task in tasks {
            assert!(task.await.unwrap().is_ok());
        }
        shutdown.await.unwrap().unwrap();
    }

    async fn append_sender(
        tx: &mpsc::Sender<AppendRequest>,
        state: &WriterShared,
        start: i64,
    ) -> Result<AppendReceipt, AppendError> {
        if state.failed() {
            return Err(AppendError::WalFailed);
        }
        let batch = spans_at(&[start]);
        let payload = encode_payload(&batch).expect("encode test batch");
        let (ack, rx) = oneshot::channel();
        tx.send(AppendRequest {
            project: project(),
            batch,
            payload,
            ack,
        })
        .await
        .map_err(|_| {
            if state.failed() {
                AppendError::WalFailed
            } else {
                AppendError::ShuttingDown
            }
        })?;
        rx.await.unwrap_or(Err(AppendError::WalFailed))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_writer_notifies_at_the_size_threshold() {
        let size = batch_bytes();
        let quiet = open_writer_with_flush(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
            size.saturating_add(1),
        );
        append_at(&quiet.handle, 1).await.unwrap();
        let missed = tokio::time::timeout(
            Duration::from_millis(50),
            quiet.handle.shared().flush_notify.notified(),
        )
        .await;
        assert!(missed.is_err(), "notified below the threshold");

        let loud = open_writer_with_flush(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
            size,
        );
        append_at(&loud.handle, 1).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            loud.handle.shared().flush_notify.notified(),
        )
        .await
        .expect("notified at the threshold");
    }

    fn segment_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rotation_wants_a_segment_with_records() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        let shared = Arc::clone(running.handle.shared());
        assert!(!shared.rotate().await.unwrap());
        assert_eq!(segment_names(running.dir.path()), vec![segment_name(1)]);

        append_at(&running.handle, 1).await.unwrap();
        assert!(shared.rotate().await.unwrap());
        assert_eq!(
            segment_names(running.dir.path()),
            vec![segment_name(1), segment_name(2)]
        );
        // The new segment is empty, so asking again creates nothing.
        assert!(!shared.rotate().await.unwrap());
        assert_eq!(
            segment_names(running.dir.path()),
            vec![segment_name(1), segment_name(2)]
        );

        append_at(&running.handle, 2).await.unwrap();
        drop(shared);
        running.handle.shutdown().await.unwrap();
        assert_eq!(replay_seqs(running.dir.path()), vec![1, 2]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rotation_syncs_the_old_segment_before_creating_the_new_one() {
        // Interval mode leaves the group unsynced, so only the rotation can sync it.
        let running = open_writer(
            WalSync::Interval(Duration::from_secs(3600)),
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        assert_eq!(running.hooks.hits(HookPoint::WalSync), 0);
        let shared = Arc::clone(running.handle.shared());
        assert!(shared.rotate().await.unwrap());
        let points = running.hooks.points();
        let rotated_at = points
            .iter()
            .position(|point| *point == HookPoint::WalRotate)
            .expect("rotation reached the WalRotate point");
        assert!(
            points[..rotated_at].contains(&HookPoint::WalSync),
            "old segment not synced before the new one was created: {points:?}"
        );
        drop(shared);
        running.handle.shutdown().await.unwrap();
        assert_eq!(replay_seqs(running.dir.path()), vec![1]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn appends_racing_rotations_keep_every_acked_record_once_in_order() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(1),
            64 * 1024 * 1024,
        );
        let handle = Arc::new(running.handle);
        let shared = Arc::clone(handle.shared());
        let rotator = tokio::spawn(async move {
            let mut rotated = 0;
            for _ in 0..50 {
                if shared.rotate().await.unwrap() {
                    rotated += 1;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            rotated
        });
        let mut appenders = Vec::new();
        for start in 0..4 {
            let handle = Arc::clone(&handle);
            appenders.push(tokio::spawn(async move {
                let mut seqs = Vec::new();
                for step in 0..25 {
                    let receipt = append_at(&handle, start * 100 + step).await.unwrap();
                    seqs.push(receipt.seq);
                }
                seqs
            }));
        }
        let mut acked = Vec::new();
        for task in appenders {
            acked.extend(task.await.unwrap());
        }
        let rotated = rotator.await.unwrap();
        assert!(rotated > 0, "no rotation happened during the appends");
        acked.sort_unstable();
        assert_eq!(acked, (1..=100).collect::<Vec<u64>>());
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();
        assert_eq!(replay_seqs(running.dir.path()), acked);
        let segments = segment_names(running.dir.path()).len();
        assert!(segments > 1, "rotation left one segment: {segments}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replay_after_a_rotation_never_moves_next_seq_backwards() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        append_at(&running.handle, 2).await.unwrap();
        assert!(running.handle.shared().rotate().await.unwrap());
        running.handle.shutdown().await.unwrap();
        let dir = running.dir.path();
        let outcome = replay(dir, Table::Spans, 0, false, &mut |_, _| Ok(())).unwrap();
        assert_eq!(outcome.next_seq, 3);
        // Everything through 2 was flushed, and the newest segment is empty.
        let outcome = replay(dir, Table::Spans, 2, false, &mut |_, _| Ok(())).unwrap();
        assert_eq!(outcome.next_seq, 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_create_after_the_file_exists_leaves_no_stray_segment() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        let first = append_at(&running.handle, 1).await.unwrap();
        let shared = Arc::clone(running.handle.shared());
        running.hooks.arm_fail(HookPoint::WalSegmentDirSync);
        assert!(matches!(
            shared.rotate().await,
            Err(RotateError::Wal(WalError::Io { .. }))
        ));
        assert!(!shared.failed());
        assert_eq!(segment_names(running.dir.path()), vec![segment_name(1)]);

        // The writer keeps appending to segment 1, and a flush through record 1
        // must not delete it while record 2 is in it.
        let second = append_at(&running.handle, 2).await.unwrap();
        assert_eq!(second.seq, first.seq + 1);
        drop(shared);
        running.handle.shutdown().await.unwrap();
        let dir = running.dir.path();
        let outcome = truncate_segments(dir, first.seq).unwrap();
        assert_eq!(outcome.deleted, 0);
        assert_eq!(replay_seqs(dir), vec![first.seq, second.seq]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stray_segment_that_cannot_be_removed_stops_the_writer() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        let shared = Arc::clone(running.handle.shared());
        running.hooks.arm_fail(HookPoint::WalSegmentDirSync);
        running.hooks.arm_fail(HookPoint::WalSegmentCleanup);
        assert!(shared.rotate().await.is_err());
        assert!(shared.failed());
        assert_eq!(
            append_at(&running.handle, 2).await,
            Err(AppendError::WalFailed)
        );
        drop(shared);
        assert!(matches!(
            running.handle.shutdown().await,
            Err(WriterExit::Failed)
        ));
        assert_eq!(replay_seqs(running.dir.path()), vec![1]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_clean_segment_rotates_without_a_sync() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        append_at(&running.handle, 1).await.unwrap();
        let syncs = running.hooks.hits(HookPoint::WalSync);
        // The rotation must not reach this fault, because nothing is unsynced.
        running.hooks.arm_fail(HookPoint::WalSync);
        let shared = Arc::clone(running.handle.shared());
        assert!(shared.rotate().await.unwrap());
        assert_eq!(running.hooks.hits(HookPoint::WalSync), syncs);
        assert!(!shared.failed());
        drop(shared);
        running.handle.shutdown().await.unwrap();
        assert_eq!(replay_seqs(running.dir.path()), vec![1]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rotation_is_not_starved_by_queued_appends() {
        // One request per group, so the queue drains one group at a time.
        let size = wal_record_bytes(0);
        let running = open_writer(
            WalSync::Always,
            size,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        let hooks = running.hooks.clone();
        let handle = Arc::new(running.handle);
        hooks.hold(HookPoint::AfterWalSync);
        let mut appends = Vec::new();
        for start in 0..200 {
            let handle = Arc::clone(&handle);
            appends.push(tokio::spawn(async move { append_at(&handle, start).await }));
        }
        wait_for(|| hooks.waiting_at(HookPoint::AfterWalSync) > 0).await;
        // The writer is paused after its first group, so 199 requests are queued.
        hooks.hold(HookPoint::WalRotate);
        let shared = Arc::clone(handle.shared());
        let rotation = tokio::spawn(async move { shared.rotate().await });
        // Give the rotation request time to reach the writer while it is paused.
        tokio::time::sleep(Duration::from_millis(50)).await;
        hooks.release(HookPoint::AfterWalSync);
        wait_for(|| hooks.waiting_at(HookPoint::WalRotate) > 0).await;
        let groups = hooks.groups().len();
        assert!(groups <= 2, "the rotation waited behind {groups} groups");
        hooks.release(HookPoint::WalRotate);
        assert!(rotation.await.unwrap().unwrap());
        for append in appends {
            append.await.unwrap().unwrap();
        }
        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();
    }

    fn unencodable_const_batch() -> Batch {
        let base = spans_at(&[1]);
        let schema = Arc::clone(base.schema());
        let raw_len = base.raw_len();
        let name_idx = schema.index_of("name").unwrap();
        let mut cols = base.columns().to_vec();
        cols[name_idx] = Arc::new(Column::Const {
            value: cetra_column::ScalarValue::Utf8("const-name".to_owned()),
            len: raw_len,
        });
        Batch::try_new_shared(schema, cols, raw_len, cetra_column::Selection::All).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_rejects_unencodable_non_flat_batch_without_stopping_writer() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        let invalid = unencodable_const_batch();

        let err = running.handle.append(project(), invalid).await.unwrap_err();
        assert_eq!(
            err,
            AppendError::InvalidBatch {
                reason: "unencodable batch"
            }
        );
        assert!(!running.handle.shared().failed());

        let receipt = append_at(&running.handle, 2).await.unwrap();
        assert_eq!(receipt.seq, 1);
        assert_eq!(receipt.rows, 1);

        running.handle.shutdown().await.unwrap();
        assert_eq!(replay_seqs(running.dir.path()), vec![1]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_reports_shutting_down_before_unencodable_batch() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        running.handle.abort();
        let invalid = unencodable_const_batch();
        let err = running.handle.append(project(), invalid).await.unwrap_err();
        assert_eq!(err, AppendError::ShuttingDown);

        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        running.handle.shutdown().await.unwrap();
        let invalid = unencodable_const_batch();
        let err = running.handle.append(project(), invalid).await.unwrap_err();
        assert_eq!(err, AppendError::ShuttingDown);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn vectored_group_commit_replays_bit_identical_records() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_secs(1),
            64 * 1024 * 1024,
        );
        running.hooks.hold(HookPoint::WalWrite);
        let handle = Arc::new(running.handle);

        let first = {
            let handle = Arc::clone(&handle);
            tokio::spawn(async move { (0i64, append_at(&handle, 0).await.unwrap()) })
        };
        let hooks = running.hooks.clone();
        wait_for(|| hooks.waiting_at(HookPoint::WalWrite) > 0).await;

        let sender = handle.sender().unwrap();
        let mut tasks = vec![first];
        for start in 1..=8i64 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(async move {
                (start, append_at(&handle, start).await.unwrap())
            }));
        }
        wait_for(|| sender.capacity() == CHANNEL_CAPACITY - 8).await;
        drop(sender);

        hooks.release(HookPoint::WalWrite);

        let mut pairs = Vec::with_capacity(9);
        for task in tasks {
            pairs.push(task.await.unwrap());
        }
        pairs.sort_by_key(|(_, receipt)| receipt.seq);
        let expected_seqs: Vec<u64> = pairs.iter().map(|(_, r)| r.seq).collect();
        let expected_starts: Vec<i64> = pairs.iter().map(|(s, _)| *s).collect();
        assert_eq!(expected_seqs, (1..=9).collect::<Vec<_>>());

        let groups = hooks.groups();
        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        assert_eq!(groups[0].0, 1);
        assert_eq!(groups[1].0, 8);

        Arc::try_unwrap(handle).unwrap().shutdown().await.unwrap();

        let mut replayed_seqs = Vec::new();
        let mut replayed_starts = Vec::new();
        replay(
            running.dir.path(),
            Table::Spans,
            0,
            false,
            &mut |seq, batch| {
                replayed_seqs.push(seq);
                let col = batch.column_by_name(START_TIME).unwrap();
                let Column::Flat(flat) = col else {
                    panic!("expected flat start_time column");
                };
                let FlatData::TimestampNs { values, .. } = flat.data() else {
                    panic!("expected timestamp ns column");
                };
                replayed_starts.extend_from_slice(values);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(replayed_seqs, expected_seqs);
        assert_eq!(replayed_starts, expected_starts);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pre_reserved_permit_receives_wal_failed_while_handle_stays_alive() {
        let running = open_writer(
            WalSync::Always,
            u64::MAX,
            Duration::from_millis(5),
            64 * 1024 * 1024,
        );
        let sender = running.handle.sender().unwrap();
        let permit = sender.reserve().await.unwrap();

        running.hooks.arm_fail(HookPoint::WalWrite);
        assert_eq!(
            append_at(&running.handle, 1).await,
            Err(AppendError::WalFailed)
        );
        assert!(running.handle.shared().failed());

        let batch = spans_at(&[2]);
        let payload = encode_payload(&batch).unwrap();
        let (ack_tx, ack_rx) = oneshot::channel();
        permit.send(AppendRequest {
            project: project(),
            batch,
            payload,
            ack: ack_tx,
        });

        let result = tokio::time::timeout(Duration::from_secs(2), ack_rx).await;
        assert_eq!(result.unwrap(), Ok(Err(AppendError::WalFailed)));

        drop(sender);
        assert!(matches!(
            running.handle.shutdown().await,
            Err(WriterExit::Failed)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pending_spilled_request_receives_wal_failed_on_writer_error() {
        let batch1 = spans_at(&[1]);
        let payload1 = encode_payload(&batch1).unwrap();
        let wire1 = as_u64(HEADER_LEN + payload1.len());

        let batch2 = spans_at(&[2]);
        let payload2 = encode_payload(&batch2).unwrap();
        let wire2 = as_u64(HEADER_LEN + payload2.len());

        let group_max_bytes = wire1 + wire2 - 1;
        let running = open_writer(
            WalSync::Always,
            group_max_bytes,
            Duration::from_millis(50),
            64 * 1024 * 1024,
        );
        running.hooks.hold(HookPoint::AfterPublish);
        let handle = Arc::new(running.handle);

        let first = {
            let handle = Arc::clone(&handle);
            tokio::spawn(async move { append_at(&handle, 0).await })
        };
        let hooks = running.hooks.clone();
        wait_for(|| hooks.waiting_at(HookPoint::AfterPublish) > 0).await;

        let sender = handle.sender().unwrap();
        let (ack1_tx, ack1_rx) = oneshot::channel();
        sender
            .send(AppendRequest {
                project: project(),
                batch: batch1,
                payload: payload1,
                ack: ack1_tx,
            })
            .await
            .unwrap();
        let (ack2_tx, ack2_rx) = oneshot::channel();
        sender
            .send(AppendRequest {
                project: project(),
                batch: batch2,
                payload: payload2,
                ack: ack2_tx,
            })
            .await
            .unwrap();
        wait_for(|| sender.capacity() == CHANNEL_CAPACITY - 2).await;

        hooks.arm_fail(HookPoint::WalWrite);
        hooks.release(HookPoint::AfterPublish);

        assert!(first.await.unwrap().is_ok());
        let res1 = tokio::time::timeout(Duration::from_secs(2), ack1_rx).await;
        let res2 = tokio::time::timeout(Duration::from_secs(2), ack2_rx).await;
        assert_eq!(res1.unwrap(), Ok(Err(AppendError::WalFailed)));
        assert_eq!(res2.unwrap(), Ok(Err(AppendError::WalFailed)));
        assert!(handle.shared().failed());

        drop(sender);
        assert!(matches!(
            Arc::try_unwrap(handle).unwrap().shutdown().await,
            Err(WriterExit::Failed)
        ));
    }
}
