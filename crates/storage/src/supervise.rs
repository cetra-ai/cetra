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
/// dropped) during a wait ends the task instead of restarting it, and a panic after a stop ends
/// the task without counting it. A panic in `make` itself counts as a panic of the run.
/// `on_restart` runs once per panic that is restarted, before the wait. `task` is a fixed name
/// (D-N-29); the panic message is never logged.
pub fn spawn_restarting<F, Fut>(
    task: &'static str,
    stop: Option<watch::Receiver<bool>>,
    on_restart: impl Fn() + Send + Sync + 'static,
    make: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut make = make;
        let mut stop = stop;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let started = Instant::now();
            let outcome = match std::panic::catch_unwind(AssertUnwindSafe(&mut make)) {
                Ok(future) => AssertUnwindSafe(future).catch_unwind().await,
                Err(payload) => Err(payload),
            };
            match outcome {
                Ok(()) => return,
                Err(payload) => drop(payload),
            }
            if started.elapsed() >= HEALTHY_AFTER {
                backoff = FIRST_BACKOFF;
            }
            // A panic after a stop ends the task without a restart, so it is neither counted nor
            // logged.
            if stop.as_ref().is_some_and(|stop| *stop.borrow()) {
                return;
            }
            on_restart();
            tracing::error!(
                task,
                restart_in_ms = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
                "background task panicked; restarting"
            );
            match stop.as_mut() {
                Some(stop) => {
                    tokio::select! {
                        () = tokio::time::sleep(backoff) => {}
                        result = stop.wait_for(|stopped| *stopped) => {
                            // A stop, or a dropped sender, ends the task.
                            let _ = result;
                            return;
                        }
                    }
                }
                None => tokio::time::sleep(backoff).await,
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Runs `make` once per entry of `script`, each run sleeping its entry and then panicking.
    /// The run after the script returns. Returns the task, the start instant of every run and
    /// the number of restarts counted.
    fn scripted(
        script: Vec<Duration>,
        stop: Option<watch::Receiver<bool>>,
    ) -> (JoinHandle<()>, Arc<Mutex<Vec<Instant>>>, Arc<AtomicUsize>) {
        let starts = Arc::new(Mutex::new(Vec::new()));
        let restarts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::clone(&starts);
        let counted = Arc::clone(&restarts);
        let handle = spawn_restarting(
            "test",
            stop,
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                let index = {
                    let mut starts = runs.lock().unwrap();
                    starts.push(Instant::now());
                    starts.len() - 1
                };
                let after = script.get(index).copied();
                async move {
                    if let Some(after) = after {
                        tokio::time::sleep(after).await;
                        panic!("scripted panic");
                    }
                }
            },
        );
        (handle, starts, restarts)
    }

    fn gaps(starts: &Mutex<Vec<Instant>>) -> Vec<Duration> {
        starts
            .lock()
            .unwrap()
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_task_restarts_after_the_backoff() {
        let (handle, starts, restarts) = scripted(vec![Duration::ZERO], None);
        tokio::time::sleep(Duration::from_millis(999)).await;
        assert_eq!(
            starts.lock().unwrap().len(),
            1,
            "restarted before the backoff"
        );
        handle.await.unwrap();
        assert_eq!(gaps(&starts), vec![Duration::from_secs(1)]);
        assert_eq!(restarts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_backoff_doubles_up_to_the_cap() {
        let (handle, starts, restarts) = scripted(vec![Duration::ZERO; 11], None);
        handle.await.unwrap();
        let expected: Vec<Duration> = [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]
            .into_iter()
            .map(Duration::from_secs)
            .collect();
        assert_eq!(gaps(&starts), expected);
        assert_eq!(restarts.load(Ordering::SeqCst), 11);
    }

    #[tokio::test(start_paused = true)]
    async fn the_backoff_resets_after_a_healthy_run() {
        let (handle, starts, _) = scripted(
            vec![Duration::ZERO, Duration::ZERO, Duration::from_secs(601)],
            None,
        );
        handle.await.unwrap();
        // The third run lived 601 s, so its wait is 1 s again: the gap is 601 s + 1 s.
        assert_eq!(
            gaps(&starts),
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(602),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_in_make_is_restarted() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let started = Instant::now();
        let handle = spawn_restarting(
            "test",
            None,
            || {},
            move || {
                let call = counted.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    panic!("make panicked");
                }
                async {}
            },
        );
        handle.await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_normal_return_ends_supervision() {
        let (handle, starts, restarts) = scripted(Vec::new(), None);
        handle.await.unwrap();
        assert_eq!(starts.lock().unwrap().len(), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_backoff_ends_supervision() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let (handle, starts, _) = scripted(vec![Duration::ZERO; 5], Some(stop_rx));
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop_tx.send(true).unwrap();
        handle.await.unwrap();
        assert_eq!(starts.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_after_the_stop_is_not_counted() {
        let (stop_tx, stop_rx) = watch::channel(false);
        stop_tx.send(true).unwrap();
        let (handle, starts, restarts) = scripted(vec![Duration::ZERO], Some(stop_rx));
        handle.await.unwrap();
        assert_eq!(starts.lock().unwrap().len(), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_stop_sender_ends_supervision() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let (handle, starts, _) = scripted(vec![Duration::ZERO; 5], Some(stop_rx));
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(stop_tx);
        handle.await.unwrap();
        assert_eq!(starts.lock().unwrap().len(), 1);
    }
}
