//! The background compaction task. It mirrors [`crate::gc`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::STORAGE_TASKS;
use crate::catalog::now_ns;
use crate::compaction::job::{CompactionReport, Compactor};
use crate::error::CompactionError;
#[cfg(test)]
use crate::hooks::HookPoint;
use crate::media::MediaGc;
use crate::supervise;

/// Maximum `compaction.interval` (`1h`); tests use this sentinel to disable
/// automatic background compaction until explicitly invoked.
const PASSIVE_INTERVAL: Duration = Duration::from_secs(3_600);

/// A running compaction task. Drop cancels it.
#[derive(Debug)]
pub(crate) struct CompactionHandle {
    stop: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl CompactionHandle {
    /// Asks the task to stop and cancels it.
    pub(crate) fn abort(&self) {
        let _ = self.stop.send(true);
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }

    /// Asks the task to stop and waits for the running pass to finish, for at
    /// most `limit`. On timeout the task is aborted.
    pub(crate) async fn stop_and_wait(&self, limit: Duration) {
        let _ = self.stop.send(true);
        let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let abort = task.abort_handle();
        if tokio::time::timeout(limit, task).await.is_err() {
            abort.abort();
        }
    }
}

fn log_compaction_pass(outcome: &Result<CompactionReport, CompactionError>) {
    match outcome {
        Ok(report) if report.jobs + report.failed > 0 => {
            tracing::debug!(
                jobs = report.jobs,
                failed = report.failed,
                input_files = report.input_files,
                output_files = report.output_files,
                input_bytes = report.input_bytes,
                output_bytes = report.output_bytes,
                "compaction pass"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "compaction pass failed");
        }
    }
}

/// Starts the periodic task. Each tick runs one pass at the wall clock, and
/// L0 catalog commits wake an L0-pressure pass when `interval < PASSIVE_INTERVAL`.
/// A panic restarts the loop after a backoff (D198); `restarts` counts those restarts.
pub(crate) fn spawn(
    compactor: Arc<Compactor>,
    media: MediaGc,
    interval: Duration,
    l0_notify: Arc<Notify>,
    restarts: Arc<[AtomicU64; 3]>,
) -> CompactionHandle {
    let (stop_tx, stop) = watch::channel(false);
    let task = supervise::spawn_restarting(
        STORAGE_TASKS[0],
        Some(stop.clone()),
        move || {
            restarts[0].fetch_add(1, Ordering::Relaxed);
        },
        move || {
            let compactor = Arc::clone(&compactor);
            let media = media.clone();
            let l0_notify = Arc::clone(&l0_notify);
            let mut stop = stop.clone();
            async move {
                let reactive = interval < PASSIVE_INTERVAL;
                let mut interval =
                    tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    if *stop.borrow() {
                        break;
                    }
                    tokio::select! {
                        biased;
                        changed = stop.changed() => {
                            if changed.is_err() || *stop.borrow() {
                                break;
                            }
                        }
                        _ = interval.tick() => {
                            #[cfg(test)]
                            compactor.hooks.pause(HookPoint::CompactionPass);
                            log_compaction_pass(&compactor.pass(now_ns()).await);
                            let now = now_ns();
                            let pass = compactor.deletion_pass(now).await;
                            match &pass {
                                Ok(report)
                                    if report.rewritten + report.raised + report.applied + report.failed
                                        > 0 =>
                                {
                                    tracing::debug!(
                                        rewritten = report.rewritten,
                                        raised = report.raised,
                                        applied = report.applied,
                                        failed = report.failed,
                                        "deletion pass"
                                    );
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    // The label only, so covered-row predicates never
                                    // leak literals into logs (spec 03 §7).
                                    tracing::warn!(error = error.label(), "deletion pass failed");
                                }
                            }
                            // A deletion's rows are gone: collect its project's
                            // unreferenced media at the pass's own `now` (D-A1-6).
                            if let Ok(report) = &pass {
                                for project in &report.applied_projects {
                                    if let Err(error) = media.collect(*project, now).await {
                                        // The label only: the error names an object
                                        // path, which holds the blob's hash.
                                        tracing::warn!(
                                            project = %project,
                                            error = error.label(),
                                            "media collection failed"
                                        );
                                    }
                                }
                            }
                            // Suspect files are read whole and corrupt ones quarantined
                            // (spec 03 §10).
                            let verify = compactor.verify_pass(now_ns()).await;
                            if verify.healthy + verify.quarantined + verify.repaired + verify.unavailable
                                + verify.failed
                                > 0
                            {
                                tracing::debug!(
                                    healthy = verify.healthy,
                                    quarantined = verify.quarantined,
                                    repaired = verify.repaired,
                                    unavailable = verify.unavailable,
                                    failed = verify.failed,
                                    "verify pass"
                                );
                            }
                        }
                        _ = l0_notify.notified(), if reactive => {
                            #[cfg(test)]
                            compactor.hooks.pause(HookPoint::CompactionPass);
                            log_compaction_pass(&compactor.pass_l0_pressure().await);
                        }
                    }
                }
            }
        },
    );
    CompactionHandle {
        stop: stop_tx,
        task: Mutex::new(Some(task)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::Storage;
    use crate::catalog::FileTable;
    use crate::compaction::job::tests::{at, config_in, project};
    use crate::config::{CompactionConfig, FlushConfig};
    use crate::hooks::HookPoint;
    use crate::test_support::{span_row, span_rows};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn compaction_restarts_after_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(
            dir.path(),
            CompactionConfig {
                interval: Duration::from_millis(100),
                l0_files: 2,
                ..CompactionConfig::default()
            },
            FlushConfig::default().max_age,
        );
        let storage = Storage::open(config).await.unwrap();
        storage.hooks().panic_at(HookPoint::CompactionPass);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while storage.stats().await.task_restarts[0] == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "compaction did not restart after the panic"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(storage.stats().await.task_restarts, [1, 0, 0]);

        // The restarted loop still compacts: two L0 files become one L1 file.
        for (seq, minute) in [(1, 0), (2, 5)] {
            storage
                .append_spans(
                    project(),
                    span_rows(&[span_row(seq, 0, at(12, minute, 0), at(12, minute, 1))]),
                )
                .await
                .unwrap();
            storage.flush_now(Duration::from_secs(5)).await.unwrap();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let files = storage.catalog_files(FileTable::Spans);
            let l0 = files.iter().filter(|file| file.level == 0).count();
            let l1 = files.iter().filter(|file| file.level == 1).count();
            if l0 == 0 && l1 >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "restarted compaction did not merge L0 files: l0={l0}, l1={l1}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        storage.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn l0_notify_triggers_l0_merge_before_interval_tick_without_day_close() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(
            dir.path(),
            CompactionConfig {
                interval: Duration::from_secs(600),
                l0_files: 2,
                ..CompactionConfig::default()
            },
            FlushConfig::default().max_age,
        );
        let storage = Storage::open(config).await.unwrap();

        storage
            .append_spans(
                project(),
                span_rows(&[span_row(1, 0, at(12, 0, 0), at(12, 0, 1))]),
            )
            .await
            .unwrap();
        storage.flush_now(Duration::from_secs(5)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let files = storage.catalog_files(FileTable::Spans);
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].level, 0,
            "single L0 on historical day must not trigger DayClose on reactive wakeup"
        );

        storage
            .append_spans(
                project(),
                span_rows(&[span_row(2, 0, at(12, 5, 0), at(12, 5, 1))]),
            )
            .await
            .unwrap();
        storage.flush_now(Duration::from_secs(5)).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let files = storage.catalog_files(FileTable::Spans);
            let l0 = files.iter().filter(|file| file.level == 0).count();
            let l1 = files.iter().filter(|file| file.level == 1).count();
            if l0 == 0 && l1 >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "reactive compaction did not merge L0 files in time: l0={l0}, l1={l1}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        storage.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn passive_one_hour_interval_ignores_l0_notify() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(
            dir.path(),
            CompactionConfig {
                interval: Duration::from_secs(3_600),
                l0_files: 2,
                ..CompactionConfig::default()
            },
            FlushConfig::default().max_age,
        );
        let storage = Storage::open(config).await.unwrap();

        storage
            .append_spans(
                project(),
                span_rows(&[span_row(1, 0, at(12, 0, 0), at(12, 0, 1))]),
            )
            .await
            .unwrap();
        storage.flush_now(Duration::from_secs(5)).await.unwrap();

        storage
            .append_spans(
                project(),
                span_rows(&[span_row(2, 0, at(12, 5, 0), at(12, 5, 1))]),
            )
            .await
            .unwrap();
        storage.flush_now(Duration::from_secs(5)).await.unwrap();

        tokio::time::sleep(Duration::from_millis(200)).await;
        let files = storage.catalog_files(FileTable::Spans);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|file| file.level == 0));

        storage.shutdown().await.unwrap();
    }
}
