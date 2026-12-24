use std::path::Path;

use notify::event::{AccessKind, EventKind};
use notify::{
    Config, Event, EventHandler, PathOp, RecommendedWatcher, RecursiveMode, Result,
    UpdatePathsError, WatchPathConfig, WatchedPath, Watcher, WatcherKind,
};

/// Info text of a rescan request that [`QueueRescans`] turned into an
/// ordinary event. Its first path is a queue key; the directories follow it.
pub(super) const RESCAN_INFO: &str = "hallouminate: rescan";

/// The platform watcher, with two repairs for the debouncer in front of it:
/// rescan requests survive it (see [`queueable_rescan`]), and on Linux a watch
/// that the kernel already removed counts as unwatched.
pub(super) struct NativeWatcher<W = RecommendedWatcher>(W);

/// Passes each event on as [`queueable_rescan`] returns it.
struct QueueRescans<F>(F);

impl<F: EventHandler> EventHandler for QueueRescans<F> {
    fn handle_event(&mut self, event: Result<Event>) {
        self.0.handle_event(event.map(queueable_rescan));
    }
}

/// Turns a rescan request that names paths into an event that the debouncer
/// queues.
///
/// The debouncer keeps only the latest rescan request, so a second request
/// for another directory would replace the first. A request without paths asks
/// for a full rescan and stays as it is. The event kind is one that no backend
/// reports, because the debouncer also merges queued events of equal kind.
///
/// The debouncer queues an event under its first path, and a removal discards
/// every queue at or below the removed path. The added first path is relative,
/// so no reported removal can match it.
pub(super) fn queueable_rescan(event: Event) -> Event {
    if !event.need_rescan() || event.paths.is_empty() {
        return event;
    }
    let mut key = std::ffi::OsString::from("rescan");
    for path in &event.paths {
        key.push(":");
        key.push(path);
    }
    let mut queueable = Event::new(EventKind::Access(AccessKind::Other)).set_info(RESCAN_INFO);
    queueable.paths = vec![key.into()];
    queueable.paths.extend(event.paths);
    queueable
}

impl<W: Watcher> Watcher for NativeWatcher<W> {
    fn new<F: EventHandler>(handler: F, config: Config) -> Result<Self> {
        W::new(QueueRescans(handler), config).map(Self)
    }
    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> Result<()> {
        self.0.watch(path, mode)
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        self.0.watch_with(path, config)
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.0.unwatch(path)
    }

    #[cfg(not(target_os = "linux"))]
    fn update_paths(&mut self, ops: Vec<PathOp>) -> std::result::Result<(), UpdatePathsError> {
        self.0.update_paths(ops)
    }

    #[cfg(target_os = "linux")]
    fn update_paths(&mut self, ops: Vec<PathOp>) -> std::result::Result<(), UpdatePathsError> {
        let mut result = self.0.update_paths(ops);
        loop {
            let Err(error) = result else {
                return Ok(());
            };
            let (Some(PathOp::Unwatch(_path)), notify::ErrorKind::WatchNotFound) =
                (&error.origin, &error.source.kind)
            else {
                return Err(error);
            };
            // The kernel already removed this watch. Report success so the debouncer forgets it.
            if error.remaining.is_empty() {
                return Ok(());
            }
            result = self.0.update_paths(error.remaining);
        }
    }

    fn configure(&mut self, config: Config) -> Result<bool> {
        self.0.configure(config)
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.0.watched_paths()
    }

    fn kind() -> WatcherKind {
        W::kind()
    }
}
