//! Daemon status reporting: assembles the wire [`ExtendedStatusReport`] served by
//! the `Status` IPC arm from the daemon's own storage (`DaemonState`
//! counters, debt classification, work in progress). `daemon status`
//! reports TRUTH from this storage, not liveness.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use super::debt;
use super::ipc::{self, ExtendedStatusReport, MissingFolder, StatusReport, TaskName, TaskStatus};
use super::state::DaemonState;

pub(super) fn report(state: &DaemonState) -> ExtendedStatusReport {
    ExtendedStatusReport {
        report: base_report(state),
        missing_folders: missing_folders(state),
    }
}

fn base_report(state: &DaemonState) -> StatusReport {
    let (events, reindexes, noop_reindexes) = state.watcher_counters_snapshot();
    let mut per_task = Vec::new();
    for task in [
        TaskName::Maintenance,
        TaskName::CatchUp,
        TaskName::WatcherPump,
        TaskName::IdleExit,
        TaskName::Signal,
    ] {
        per_task.push(TaskStatus {
            task,
            restarts: state.supervisor().restart_count(task),
        });
    }
    let (waiting_files, waiting_for) = state.waiting_files();
    StatusReport {
        per_task,
        debt: debt::level(),
        defer_count: state.defer_count(),
        watcher: ipc::WatcherCounters {
            events,
            reindexes,
            noop_reindexes,
        },
        degraded_watch_roots: state.watch_registry().degraded_count(),
        waiting_files,
        waiting_secs: waiting_for.map(|waited| waited.as_secs()),
        maintenance_blocking_secs: state.maintenance_in_lane_for().map(|held| held.as_secs()),
        recent_watchdog_aborts: state.recent_watchdog_aborts(),
    }
}

/// The missing folders of all registered corpora. Several config sources can
/// register one corpus, so the result holds each folder once.
fn missing_folders(state: &DaemonState) -> Vec<MissingFolder> {
    let mut folders: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for (path, corpus) in state.watch_registry().missing_folders() {
        folders.entry(path).or_default().insert(corpus);
    }
    let mut missing = Vec::new();
    for (path, corpora) in folders {
        missing.push(MissingFolder {
            path: path.display().to_string(),
            corpora: corpora.into_iter().collect(),
        });
    }
    missing
}

/// Logs a warning for each kind of work that has run for longer than `limit`.
/// It stops nothing: slow work can still finish, and only a frozen process
/// justifies an abort (see `watchdog`).
pub(super) fn warn_about_slow_work(state: &DaemonState, limit: Duration) {
    let (waiting_files, waiting_for) = state.waiting_files();
    if let Some(waited) = waiting_for
        && waited >= limit
    {
        tracing::warn!(
            target: "hallouminate::daemon",
            waiting_files,
            waiting_secs = waited.as_secs(),
            "changed files are still waiting to be indexed",
        );
    }
    if let Some(held) = state.maintenance_in_lane_for()
        && held >= limit
    {
        tracing::warn!(
            target: "hallouminate::daemon",
            blocking_secs = held.as_secs(),
            "maintenance still blocks writes",
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use hallouminate_config::Config;

    async fn test_state() -> DaemonState {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        DaemonState::open(cfg, None).await.expect("open")
    }

    #[tokio::test]
    async fn report_on_fresh_state_is_default_shaped() {
        // WHY: `daemon status` must report TRUTH from DaemonState storage —
        // a fresh daemon has recorded nothing, so every field must be its
        // zero/none shape, not an invented value.
        let state = test_state().await;
        let report = base_report(&state);
        assert_eq!(report.per_task.len(), 5);
        assert!(
            report.per_task.iter().all(|t| t.restarts == 0),
            "a fresh daemon has restarted nothing, got {:?}",
            report.per_task,
        );
        // `debt::level()` is a process-wide last-observation static (curd 2's
        // backpressure design), so parallel tests may have observed Soft/Hard
        // by the time this runs — assert the report MIRRORS the level rather
        // than pinning the global's value.
        assert_eq!(report.debt, debt::level());
        assert_eq!(report.defer_count, 0);
        assert_eq!(report.watcher, ipc::WatcherCounters::default());
        assert_eq!(report.degraded_watch_roots, 0);
        assert_eq!(report.waiting_files, 0);
        assert_eq!(report.waiting_secs, None);
        assert_eq!(report.maintenance_blocking_secs, None);
        assert_eq!(report.recent_watchdog_aborts, 0);
    }

    #[tokio::test]
    async fn report_snapshots_defer_and_watcher_counters_from_state_storage() {
        let state = test_state().await;
        state.increment_defer_count();
        state.increment_defer_count();
        state.record_watcher_events(3);
        state.record_watcher_reindexes(2, 1, std::path::Path::new("/w/a.md"));

        let report = base_report(&state);
        assert_eq!(report.defer_count, 2);
        assert_eq!(
            report.watcher,
            ipc::WatcherCounters {
                events: 3,
                reindexes: 2,
                noop_reindexes: 1,
            },
        );
    }

    #[tokio::test]
    async fn report_shows_maintenance_only_while_it_holds_the_write_lane() {
        let state = test_state().await;
        let lane = state
            .acquire_maintenance_lane(state.shutdown_token())
            .await
            .expect("maintenance lane");
        assert_eq!(base_report(&state).maintenance_blocking_secs, Some(0));
        drop(lane);
        assert_eq!(base_report(&state).maintenance_blocking_secs, None);
    }

    #[tokio::test(start_paused = true)]
    async fn report_reflects_supervisor_restart_counts() {
        // WHY: `restart_count` feeds StatusReport's per-task restart total;
        // a task that has actually restarted must show that exact count in
        // the report.
        let state = test_state().await;
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&attempts);
        state.supervisor().spawn(TaskName::Maintenance, move || {
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    panic!("boom {attempt}");
                }
                std::future::pending::<()>().await
            }
        });

        tokio::time::sleep(Duration::from_secs(30)).await;

        for status in base_report(&state).per_task {
            let expected = if status.task == TaskName::Maintenance {
                2
            } else {
                0
            };
            assert_eq!(status.restarts, expected, "{:?}", status.task);
        }
    }
}
