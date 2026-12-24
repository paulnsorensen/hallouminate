//! Task supervisor (ADR daemon-rework G5): owns the daemon's long-lived
//! loops. `spawn(name, factory)` monitors the task's `JoinError` — panics
//! and cancellations are observed and logged distinctly, never unwrapped.
//! A panicked task is rebuilt via its factory and restarted, forever, after
//! a delay that doubles from one second to one minute. A crash loop costs at
//! most one restart each minute and shows in the per-task restart count of
//! `daemon status`.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) use super::ipc::TaskName;

/// First restart happens this long after a panic.
const BACKOFF_FLOOR: Duration = Duration::from_secs(1);
/// The delay before a restart never exceeds this.
const BACKOFF_CAP: Duration = Duration::from_secs(60);
/// A task that ran this long before it panicked starts again at the floor.
const HEALTHY_UPTIME: Duration = Duration::from_secs(60);

const TASK_COUNT: usize = 5;

fn slot(task: TaskName) -> usize {
    match task {
        TaskName::Maintenance => 0,
        TaskName::CatchUp => 1,
        TaskName::WatcherPump => 2,
        TaskName::IdleExit => 3,
        TaskName::Signal => 4,
    }
}

/// Per-task lifetime restart counters, readable for status reporting.
#[derive(Debug)]
struct RestartCounters {
    counts: [AtomicU64; TASK_COUNT],
}

impl Default for RestartCounters {
    fn default() -> Self {
        Self {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

/// Supervises long-lived daemon tasks: restart-on-panic with backoff.
pub(crate) struct Supervisor {
    shutdown: CancellationToken,
    restarts: Arc<RestartCounters>,
}

impl Supervisor {
    /// `shutdown` is the daemon's shutdown token
    /// (`DaemonState::shutdown_token`).
    pub(crate) fn new(shutdown: CancellationToken) -> Self {
        Self {
            shutdown,
            restarts: Arc::new(RestartCounters::default()),
        }
    }

    /// Lifetime restart count for `task` (0 when never restarted). Read by
    /// `status::report` for the `StatusReport` per-task restart counts.
    pub(crate) fn restart_count(&self, task: TaskName) -> u64 {
        self.restarts.counts[slot(task)].load(Ordering::Relaxed)
    }

    /// Spawn `factory()` as a supervised task. The factory rebuilds the
    /// task future on every restart; the *future* may panic (that is what
    /// supervision is for) but the factory closure itself must not — a
    /// panicking factory kills the monitor. The returned handle is the monitor's:
    /// it resolves when the task exits normally, is cancelled, or the
    /// shutdown token fires — never because of a task panic.
    pub(crate) fn spawn<F, Fut>(&self, name: TaskName, mut factory: F) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let shutdown = self.shutdown.clone();
        let restarts = Arc::clone(&self.restarts);

        tokio::spawn(async move {
            let mut consecutive_quick_panics: u32 = 0;
            loop {
                let started = Instant::now();
                let mut handle = tokio::spawn(factory());
                let result = tokio::select! {
                    res = &mut handle => res,
                    () = shutdown.cancelled() => {
                        // Abort and observe the join — the cancellation arm
                        // below logs it; a JoinError is never unwrapped.
                        handle.abort();
                        handle.await
                    }
                };
                match result {
                    Ok(()) => {
                        tracing::info!(
                            target: "hallouminate::daemon",
                            task = ?name,
                            "supervised task exited normally; not restarting"
                        );
                        return;
                    }
                    Err(err) if err.is_panic() => {
                        let panic = panic_message(err.into_panic());
                        tracing::error!(
                            target: "hallouminate::daemon",
                            task = ?name,
                            panic = %panic,
                            "supervised task panicked"
                        );
                    }
                    Err(err) if err.is_cancelled() => {
                        tracing::info!(
                            target: "hallouminate::daemon",
                            task = ?name,
                            "supervised task cancelled; not restarting"
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::error!(
                            target: "hallouminate::daemon",
                            task = ?name,
                            error = %err,
                            "supervised task failed (neither panic nor cancellation); not restarting"
                        );
                        return;
                    }
                }

                if started.elapsed() >= HEALTHY_UPTIME {
                    consecutive_quick_panics = 0;
                }
                consecutive_quick_panics += 1;
                let restart = restarts.counts[slot(name)].fetch_add(1, Ordering::Relaxed) + 1;
                let delay = backoff_for(consecutive_quick_panics);
                tracing::warn!(
                    target: "hallouminate::daemon",
                    task = ?name,
                    restart,
                    delay_secs = delay.as_secs_f64(),
                    "restarting supervised task after backoff"
                );
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = shutdown.cancelled() => {
                        tracing::info!(
                            target: "hallouminate::daemon",
                            task = ?name,
                            "supervised task not restarted: daemon shutting down"
                        );
                        return;
                    }
                }
            }
        })
    }
}

/// Backoff for the nth consecutive quick panic: floor doubling to the cap.
/// Thin `Duration` adapter over the shared [`super::backoff`] curve, pinned to
/// this module's `BACKOFF_FLOOR`/`BACKOFF_CAP`.
fn backoff_for(consecutive: u32) -> Duration {
    Duration::from_secs(super::backoff::exponential_backoff_secs(
        BACKOFF_FLOOR.as_secs(),
        BACKOFF_CAP.as_secs(),
        consecutive,
    ))
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast_ref::<&str>() {
        Some(s) => (*s).to_owned(),
        None => match payload.downcast_ref::<String>() {
            Some(s) => s.clone(),
            None => "non-string panic payload".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn panicked_task_is_restarted_until_it_settles() {
        let sup = Supervisor::new(CancellationToken::new());
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        sup.spawn(TaskName::WatcherPump, move || {
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    panic!("boom {attempt}");
                }
                std::future::pending::<()>().await
            }
        });

        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "two panics must produce exactly two restarts, then the task settles",
        );
        assert_eq!(sup.restart_count(TaskName::WatcherPump), 2);
        assert_eq!(
            sup.restart_count(TaskName::Maintenance),
            0,
            "restarting WatcherPump must not count against other tasks",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn restart_backoff_doubles_per_consecutive_panic() {
        let sup = Supervisor::new(CancellationToken::new());
        let starts: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&starts);
        sup.spawn(TaskName::Maintenance, move || {
            record.lock().unwrap().push(Instant::now());
            async { panic!("always") }
        });

        // Starts at t=0 then after 1s, 2s, 4s of backoff.
        tokio::time::sleep(Duration::from_secs(8)).await;
        let starts = starts.lock().unwrap();
        let mut gaps = Vec::new();
        for w in starts.windows(2) {
            gaps.push(w[1] - w[0]);
        }
        assert_eq!(
            gaps[..3],
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ],
            "backoff must start at the floor and double per consecutive panic",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn healthy_uptime_resets_the_backoff_curve() {
        let sup = Supervisor::new(CancellationToken::new());
        let starts: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&starts);
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        sup.spawn(TaskName::CatchUp, move || {
            record.lock().unwrap().push(Instant::now());
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                match attempt {
                    // Quick panic, then a healthy run past the window, then
                    // another quick panic; the post-healthy backoff must be
                    // back at the floor.
                    0 => panic!("quick"),
                    1 => {
                        tokio::time::sleep(HEALTHY_UPTIME + Duration::from_secs(1)).await;
                        panic!("after healthy uptime");
                    }
                    2 => panic!("quick again"),
                    _ => std::future::pending::<()>().await,
                }
            }
        });

        tokio::time::sleep(Duration::from_secs(120)).await;
        let starts = starts.lock().unwrap();
        assert_eq!(starts.len(), 4, "expected exactly three restarts");
        assert_eq!(
            starts[2] - starts[1],
            HEALTHY_UPTIME + Duration::from_secs(1) + BACKOFF_FLOOR,
            "a panic after healthy uptime must back off at the floor again \
             (without the reset this gap would be a 2s second-step backoff)",
        );
        assert_eq!(
            starts[3] - starts[2],
            2 * BACKOFF_FLOOR,
            "the quick panic after the reset resumes the doubling curve",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn normal_exit_is_not_restarted() {
        let sup = Supervisor::new(CancellationToken::new());
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        let monitor = sup.spawn(TaskName::IdleExit, move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async {}
        });

        monitor.await.expect("monitor must not panic");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(sup.restart_count(TaskName::IdleExit), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_the_task_without_restart() {
        let shutdown = CancellationToken::new();
        let sup = Supervisor::new(shutdown.clone());
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        let monitor = sup.spawn(TaskName::Signal, move || {
            seen.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>()
        });

        tokio::time::sleep(Duration::from_secs(1)).await;
        shutdown.cancel();
        monitor
            .await
            .expect("monitor must exit cleanly on shutdown");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(sup.restart_count(TaskName::Signal), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_backoff_cancels_the_restart() {
        let shutdown = CancellationToken::new();
        let sup = Supervisor::new(shutdown.clone());
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        let monitor = sup.spawn(TaskName::WatcherPump, move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async { panic!("boom") }
        });

        // Cancel while the monitor is inside the first 1s backoff sleep.
        tokio::time::sleep(Duration::from_millis(500)).await;
        shutdown.cancel();
        monitor
            .await
            .expect("monitor must exit cleanly on shutdown");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "no restart may happen once shutdown fired",
        );
    }

    #[test]
    fn backoff_curve_is_floor_doubling_capped() {
        assert_eq!(backoff_for(1), Duration::from_secs(1));
        assert_eq!(backoff_for(2), Duration::from_secs(2));
        assert_eq!(backoff_for(6), Duration::from_secs(32));
        assert_eq!(backoff_for(7), Duration::from_secs(60), "capped at 60s");
        assert_eq!(backoff_for(u32::MAX), Duration::from_secs(60));
    }

    #[test]
    fn panic_message_extracts_str_and_string_payloads() {
        assert_eq!(panic_message(Box::new("static str")), "static str");
        assert_eq!(panic_message(Box::new(String::from("owned"))), "owned");
        assert_eq!(panic_message(Box::new(42_u32)), "non-string panic payload");
    }
}
