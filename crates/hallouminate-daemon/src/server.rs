//! Daemon accept loop.
//!
//! `run_daemon` binds the configured socket, takes a single-instance lock
//! via `flock`, and dispatches one request per connection. The protocol is
//! intentionally minimal: read one JSON line, write one JSON line, close.
//! Per-corpus serialization and the global write-lane live in
//! `dispatch::dispatch`; the accept loop is only responsible for surfacing
//! framing/IO errors.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::transport::{LocalListener, LocalStream};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::codec::LinesCodecError;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use hallouminate_config::{self, Config};

use super::dispatch::dispatch;
use super::failure_log::log_error_response;
use super::framing::{MAX_IPC_LINE_BYTES, ipc_lines};
use super::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, ErrorKind, TaskName};
use super::oplog::{self, Outcome, Reason, RequestId};
use super::socket::daemon_socket_path;
use super::state::{DaemonState, IdleClock, WorkClass};
use super::watchdog;

#[derive(Debug, Default, Clone)]
pub struct DaemonArgs {
    pub config: Option<PathBuf>,
}

/// How long `handle_connection` waits for a client to send its request
/// line before giving up and closing the connection. Guards against a
/// client that opens a connection and never writes, which would otherwise
/// pin the framed-line read forever and leak the per-connection task.
pub const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Cap on connections that can run any request at the same time. Bounds
/// memory and CPU when clients open many connections. When all of them are in
/// use, the accept loop takes further connections into the reserved lane.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Extra connections that serve only control requests, so that `status` and
/// `stop` still work when every normal slot is busy. When these are also in
/// use, the accept loop waits.
const RESERVED_CONNECTIONS: usize = 8;

/// Read and write limit in the reserved lane, so that a silent client cannot
/// hold it for [`IDLE_READ_TIMEOUT`].
const RESERVED_IO_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Clone, Copy)]
enum Lane {
    #[default]
    Normal,
    Reserved,
}

impl Lane {
    fn serves(self, payload: &DaemonRequestPayload) -> bool {
        match self {
            Lane::Normal => true,
            Lane::Reserved => match payload {
                DaemonRequestPayload::Ping
                | DaemonRequestPayload::Status
                | DaemonRequestPayload::Shutdown => true,
                DaemonRequestPayload::Ground(_)
                | DaemonRequestPayload::Index(_)
                | DaemonRequestPayload::ListCorpora
                | DaemonRequestPayload::ListFiles(_)
                | DaemonRequestPayload::ListTree(_)
                | DaemonRequestPayload::AddMarkdown(_)
                | DaemonRequestPayload::AddMarkdownBatch { .. }
                | DaemonRequestPayload::ReadMarkdown(_)
                | DaemonRequestPayload::DeleteMarkdown(_)
                | DaemonRequestPayload::Backlinks(_)
                | DaemonRequestPayload::CorpusStats { .. } => false,
            },
        }
    }
}

/// Shares the normal connection limit and the shutdown cut across both lanes.
#[derive(Debug, Clone)]
struct Admission {
    lane: Lane,
    normal_slots: Arc<Semaphore>,
    saturated_shutdown: CancellationToken,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            lane: Lane::Normal,
            normal_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
            saturated_shutdown: CancellationToken::new(),
        }
    }
}

impl Admission {
    fn close_idle_if_saturated(&self) {
        if self.normal_slots.available_permits() == 0 {
            self.saturated_shutdown.cancel();
        }
    }
}

/// Upper bound on how long shutdown waits for in-flight work before releasing
/// the socket and single-instance flock. A task that ignores this deadline is
/// aborted rather than allowed to block shutdown forever.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Boot the daemon and serve until SIGINT/SIGTERM (or stdin close on the
/// rare debug invocations). Returns `Ok` without serving when another daemon
/// already holds the single-instance lock on the configured socket: the
/// caller polls that socket, so losing the start race is not a failure.
///
/// The Tokio runtime must use the multi-thread scheduler because request
/// handlers use `block_in_place` for synchronous index and storage work.
pub async fn run_daemon(cfg: Config, args: DaemonArgs) -> anyhow::Result<()> {
    // `cfg` is the startup config the caller already loaded (once, in
    // `lib::run`) to initialize logging before dispatch — loading it a
    // second time here would re-read and re-validate the same file.
    //
    // Capture the baseline source path so the dispatcher can name it in
    // scalar-conflict diagnostics (AC #7). When the user passed
    // `--config PATH`, that path *is* the baseline; otherwise the XDG path
    // is what `load_startup` (via `load_xdg`) consulted.
    let xdg_path = args
        .config
        .clone()
        .unwrap_or_else(hallouminate_config::xdg_config_path);
    let socket_path = daemon_socket_path()?;
    serve_with_config(cfg, Some(xdg_path), &socket_path).await
}

/// Production wiring that takes the lock first, *then* opens the LanceDB
/// handle and model. Critical for the single-instance invariant: a second
/// daemon launched against the same socket must never briefly co-own the
/// ground directory before failing on the lock — that's exactly the
/// multi-process LanceDB race the daemon exists to prevent.
async fn serve_with_config(
    cfg: Config,
    xdg_path: Option<PathBuf>,
    socket_path: &Path,
) -> anyhow::Result<()> {
    // Crash-loop boot backoff (ADR daemon-rework-004): a recent watchdog
    // trip streak imposes an escalating wait before the daemon may bind.
    // Distinct exit code so wrappers can tell "backing off" from failure;
    // never a permanent refusal — trips decay after a quiet window.
    let trip_path = watchdog::default_trip_state_path()?;
    let backoff_floor = cfg.daemon.boot_backoff_floor_secs;
    let backoff_cap = cfg.daemon.boot_backoff_cap_secs;
    let now_unix = watchdog::unix_now_secs();
    if let watchdog::BootDecision::Backoff {
        retry_after_secs,
        backoff_secs,
        recent_trips,
    } = watchdog::check_boot_backoff(&trip_path, backoff_floor, backoff_cap, now_unix)
    {
        tracing::error!(
            target: "hallouminate::daemon",
            retry_after_secs,
            backoff_secs,
            recent_trips,
            "watchdog trip backoff active; refusing to start yet",
        );
        std::process::exit(watchdog::BOOT_BACKOFF_EXIT_CODE);
    }
    prepare_socket_dir(socket_path).await?;
    let lock_path = lock_path_for(socket_path);
    let lock = match acquire_single_instance_with_grace(&lock_path).await? {
        InstanceLock::Acquired(lock) => lock,
        InstanceLock::HeldByAnother => {
            tracing::info!(
                target: "hallouminate::daemon",
                lock = %lock_path.display(),
                "another hallouminate daemon holds the single-instance lock; exiting",
            );
            return Ok(());
        }
    };
    let state = DaemonState::open_with_socket(cfg, xdg_path, socket_path.to_path_buf()).await?;
    state.set_recent_watchdog_aborts(
        watchdog::trip_snapshot(&trip_path, backoff_floor, backoff_cap, now_unix).recent_trips,
    );
    remove_stale_socket(socket_path).await;
    {
        let sup = state.supervisor().clone();
        let factory_state = state.clone();
        sup.spawn(TaskName::WatcherPump, move || {
            let state = factory_state.clone();
            async move {
                match super::watch::spawn_corpus_watcher(&state) {
                    Some(handle) => {
                        state.watch_registry().mark_pump_available();
                        handle.join().await
                    }
                    // Creation failed on this (re)start: park instead of
                    // hot-looping the factory; a restart only helps after
                    // conditions change, which needs a daemon restart anyway.
                    None => {
                        state.watch_registry().mark_pump_unavailable();
                        std::future::pending::<()>().await
                    }
                }
            }
        });
    }
    spawn_signal_handlers(&state);
    spawn_idle_exit(&state, state.baseline().daemon.idle_exit_secs);
    {
        let sup = state.supervisor().clone();
        let factory_state = state.clone();
        state.watch_registry().mark_boot_catch_up_running();
        sup.spawn(TaskName::CatchUp, move || {
            super::dispatch::catch_up_index(factory_state.clone())
        });
    }
    spawn_watchdog(&state, trip_path, Box::new(|| std::process::abort()));
    #[cfg(target_os = "macos")]
    super::memory_release::spawn_memory_release(state.shutdown_token().clone());
    let (result, shutdown_deadline): (anyhow::Result<()>, Instant) =
        match serve_on_listener(&state, socket_path, IDLE_READ_TIMEOUT).await {
            Ok(deadline) => (Ok(()), deadline),
            Err(error) => (Err(error), Instant::now() + SHUTDOWN_DRAIN_TIMEOUT),
        };
    state.shutdown_token().cancel();
    let maintenance = state.take_maintenance_task().await;
    finish_shutdown(maintenance, lock, socket_path, shutdown_deadline).await;
    result
}

/// Wire SIGINT and SIGTERM onto the daemon's shutdown token so a `kill` (or
/// Ctrl-C in the foreground) drains the accept loop and runs the same
/// flock-drop + socket-removal cleanup as the IPC `Shutdown` request, rather
/// than dying on default signal disposition and leaving a stale socket.
///
/// The SIGTERM stream is registered **synchronously** (before the function
/// returns), so on return the process's default-terminate disposition is
/// already overridden — a `kill -TERM` after this returns reaches the token,
/// not the default killer. This synchronous postcondition is what the SIGTERM
/// integration test relies on to raise the signal without a spawn race.
#[cfg(unix)]
pub fn spawn_signal_handlers(state: &DaemonState) {
    let token = state.shutdown_token().clone();
    let sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "hallouminate::daemon", error = %e, "failed to install SIGTERM handler");
            return;
        }
    };
    // The Signal stream survives restarts inside the shared Mutex: the
    // supervisor factory can't re-register (registration is the synchronous
    // postcondition above), so each (re)start re-locks the same stream.
    let sigterm = Arc::new(tokio::sync::Mutex::new(sigterm));
    state.supervisor().spawn(TaskName::Signal, move || {
        let token = token.clone();
        let sigterm = Arc::clone(&sigterm);
        async move {
            let mut sigterm = sigterm.lock().await;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!(target: "hallouminate::daemon", "received SIGINT; shutting down");
                }
                _ = sigterm.recv() => {
                    tracing::info!(target: "hallouminate::daemon", "received SIGTERM; shutting down");
                }
            }
            token.cancel();
        }
    });
}

/// Registers Windows console shutdown handling for the daemon.
#[cfg(windows)]
pub fn spawn_signal_handlers(state: &DaemonState) {
    let token = state.shutdown_token().clone();
    state.supervisor().spawn(TaskName::Signal, move || {
        let token = token.clone();
        async move {
            match console_shutdown_event().await {
                Ok(event) => {
                    tracing::info!(
                        target: "hallouminate::daemon",
                        event,
                        "received console event; shutting down",
                    );
                    token.cancel();
                }
                Err(error) => tracing::warn!(
                    target: "hallouminate::daemon",
                    %error,
                    "failed to wait for console shutdown",
                ),
            }
        }
    });
}

/// Waits for Ctrl-C, console close, logoff, or system shutdown.
#[cfg(windows)]
async fn console_shutdown_event() -> std::io::Result<&'static str> {
    use tokio::signal::windows;

    let mut close = windows::ctrl_close()?;
    let mut shutdown = windows::ctrl_shutdown()?;
    let mut logoff = windows::ctrl_logoff()?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.map(|()| "Ctrl-C"),
        _ = close.recv() => Ok("console close"),
        _ = shutdown.recv() => Ok("system shutdown"),
        _ = logoff.recv() => Ok("logoff"),
    }
}

/// Spawn the process-level idle-exit watcher (ADR-001/003). When the activity
/// clock is quiet for `idle_exit_secs` and no connection is active, cancel the
/// shutdown token — the same clean exit SIGTERM drives — so the OS reclaims all
/// memory (the ONNX BFCArena included); the next CLI/MCP use respawns the
/// daemon. `idle_exit_secs == 0` disables it.
fn spawn_idle_exit(state: &DaemonState, idle_exit_secs: u64) {
    if idle_exit_secs == 0 {
        return;
    }
    let sup = state.supervisor().clone();
    let factory_state = state.clone();
    sup.spawn(TaskName::IdleExit, move || {
        let state = factory_state.clone();
        async move {
            let cancel = state.shutdown_token().clone();
            loop {
                // Sleep to the deadline, not a fixed period: recomputing the
                // remaining window each iteration bounds idle-exit overshoot
                // to ~one short sleep regardless of `idle_exit_secs`. The
                // `.max(1)` floor avoids a busy-loop when the deadline has
                // already passed but a connection is still active
                // (`should_idle_exit` false).
                let secs = state.secs_until_idle(idle_exit_secs).max(1);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                }
                if state.should_idle_exit(idle_exit_secs) {
                    tracing::info!(
                        target: "hallouminate::daemon",
                        idle_secs = idle_exit_secs,
                        "daemon idle-exit; exiting so the OS reclaims all memory",
                    );
                    state.shutdown_token().cancel();
                    break;
                }
            }
        }
    });
}

/// Starts the watchdog and the task that sends its heartbeat (ADR
/// daemon-rework-005). The task does no work of its own, so the heartbeat
/// stops only when the runtime can run no task at all. The same task warns
/// about work that takes longer than `watchdog_stall_secs`; zero disables
/// both. The watchdog stops with the daemon's shutdown token.
fn spawn_watchdog(state: &DaemonState, trip_path: PathBuf, abort: watchdog::TripAction) {
    let stall_secs = state.baseline().daemon.watchdog_stall_secs;
    if stall_secs == 0 {
        tracing::info!(
            target: "hallouminate::daemon",
            "watchdog disabled (daemon.watchdog_stall_secs = 0)",
        );
        return;
    }
    // A quarter of the window keeps detection latency within ~1.25x the
    // window; the bounds keep tiny windows polling and huge ones not quiet.
    let poll = Duration::from_secs((stall_secs / 4).clamp(1, 60));
    let stall = Duration::from_secs(stall_secs);
    let beat = Arc::new(AtomicU64::new(0));
    let watchdog = watchdog::Watchdog::spawn(Arc::clone(&beat), stall, poll, trip_path, abort);
    let state = state.clone();
    tokio::spawn(async move {
        let shutdown = state.shutdown_token().clone();
        let mut warned_at = tokio::time::Instant::now();
        // Twice per poll, so a poll never falls between two beats.
        while shutdown
            .run_until_cancelled(tokio::time::sleep(poll / 2))
            .await
            .is_some()
        {
            beat.fetch_add(1, Ordering::Relaxed);
            if warned_at.elapsed() >= stall {
                warned_at = tokio::time::Instant::now();
                super::status::warn_about_slow_work(&state, stall);
            }
        }
        watchdog.stop();
    });
}

async fn finish_shutdown(
    maintenance: Option<JoinHandle<()>>,
    lock: std::fs::File,
    socket_path: &Path,
    deadline: Instant,
) {
    if let Some(mut task) = maintenance {
        tracing::info!(
            target: "hallouminate::daemon",
            "draining periodic maintenance before releasing daemon resources",
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %error,
                    "periodic maintenance task exited unexpectedly during shutdown",
                );
            }
            Err(_elapsed) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    timeout_secs = remaining.as_secs_f64(),
                    "shutdown drain timed out; aborting periodic maintenance",
                );
                task.abort();
                drop(task.await);
            }
        }
    }
    cleanup(lock, socket_path).await;
}

/// Remove the socket file, then release the single-instance lock (dropping
/// the `File` releases it). This order matters: if the
/// flock were released first, a respawning daemon could win it, remove the
/// stale socket, and bind a fresh one — which this process's trailing
/// `remove_file` would then delete, leaving the new daemon bound but
/// unreachable. Removing the socket first instead costs only a benign window
/// where a racing respawn sees the socket gone while the flock is briefly
/// still held and bounces with a clear "already holds" error.
async fn cleanup(lock: std::fs::File, socket_path: &Path) {
    let _ = tokio::fs::remove_file(socket_path).await;
    drop(lock);
}

async fn prepare_socket_dir(socket_path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        #[cfg(windows)]
        let parent_existed = tokio::fs::try_exists(parent).await.unwrap_or(true);
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| anyhow::anyhow!("create socket parent dir {}: {e}", parent.display()))?;
        // 0o700: owner-only access. The daemon has no peer-credential auth
        // on the wire, so a socket directory that isn't owner-only would let
        // another local user on a shared machine traverse it, connect to the
        // socket, and issue mutating requests — refuse to start rather than
        // silently degrade.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            tokio::fs::set_permissions(parent, perms)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "failed to set owner-only permissions (0o700) on socket parent dir {}: {e}",
                        parent.display(),
                    )
                })?;
        }
        // Rewrite the DACL only for a directory that the daemon created or
        // that holds the default socket path. Any other existing directory
        // belongs to the caller; the endpoint marker and pipe carry their
        // own owner-only DACLs.
        #[cfg(windows)]
        if !parent_existed
            || super::socket::default_windows_socket_path()
                .is_ok_and(|default_path| default_path == socket_path)
        {
            crate::windows_security::restrict_path(parent).map_err(|e| {
                anyhow::anyhow!(
                    "failed to set owner-only DACL on socket parent dir {}: {e}",
                    parent.display(),
                )
            })?;
        }
    }
    Ok(())
}

/// Remove a leftover socket before binding, tolerating a missing file.
///
/// A `NotFound` error is the common, benign case (no prior daemon) and is
/// silently ignored. Any other error — typically `PermissionDenied` — is
/// logged at `warn`: it leaves the stale socket in place, so the subsequent
/// `bind` fails with a confusing `EADDRINUSE`, and the log is the only breadcrumb
/// pointing at the real (permissions) cause.
async fn remove_stale_socket(socket_path: &Path) {
    if let Err(e) = tokio::fs::remove_file(socket_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            target: "hallouminate::daemon",
            socket = %socket_path.display(),
            error = %e,
            "failed to remove stale socket before bind; bind may fail with address-in-use",
        );
    }
}

/// Public for tests: drive the accept loop against an already-opened
/// `DaemonState` and a known socket path. The accept loop breaks when
/// `state.shutdown_token()` is cancelled — the IPC `Shutdown` request
/// cancels that token. Before returning, the server drains connection handlers
/// and periodic maintenance, then removes the socket and releases the flock.
///
/// The Tokio runtime must use the multi-thread scheduler because request
/// handlers use `block_in_place` for synchronous index and storage work.
pub async fn serve(state: &DaemonState, socket_path: &Path) -> anyhow::Result<()> {
    serve_with_idle_timeout(state, socket_path, IDLE_READ_TIMEOUT).await
}

/// Same as [`serve`], but with an explicit per-connection idle-read
/// timeout instead of the production [`IDLE_READ_TIMEOUT`] default. Public
/// so integration tests can exercise the timeout behavior without waiting
/// out the real 30s default.
///
/// Unlike `serve_with_config`, which exits quietly with `Ok` when another
/// daemon holds the startup lock, this returns an error in that case.
///
/// The Tokio runtime must use the multi-thread scheduler because request
/// handlers use `block_in_place` for synchronous index and storage work.
pub async fn serve_with_idle_timeout(
    state: &DaemonState,
    socket_path: &Path,
    idle_timeout: Duration,
) -> anyhow::Result<()> {
    prepare_socket_dir(socket_path).await?;
    let lock_path = lock_path_for(socket_path);
    let lock = match acquire_single_instance(&lock_path)? {
        InstanceLock::Acquired(lock) => lock,
        InstanceLock::HeldByAnother => anyhow::bail!(
            "another hallouminate daemon already holds {}",
            lock_path.display()
        ),
    };
    // Stale socket cleanup. If a previous daemon crashed without removing
    // its socket, the next bind would fail with EADDRINUSE. Holding the
    // flock above guarantees only one daemon is alive, so removing the
    // socket here is safe.
    remove_stale_socket(socket_path).await;
    let watcher = super::watch::spawn_corpus_watcher(state);
    spawn_idle_exit(state, state.baseline().daemon.idle_exit_secs);
    let (result, shutdown_deadline): (anyhow::Result<()>, Instant) =
        match serve_on_listener(state, socket_path, idle_timeout).await {
            Ok(deadline) => (Ok(()), deadline),
            Err(error) => (Err(error), Instant::now() + SHUTDOWN_DRAIN_TIMEOUT),
        };
    state.shutdown_token().cancel();
    if let Some(watcher) = watcher {
        let remaining = shutdown_deadline.saturating_duration_since(Instant::now());
        if tokio::time::timeout(remaining, watcher.abort())
            .await
            .is_err()
        {
            tracing::warn!(
                target: "hallouminate::daemon",
                "watcher teardown exceeded the shutdown drain budget; abandoning it",
            );
        }
    }
    let maintenance = state.take_maintenance_task().await;
    finish_shutdown(maintenance, lock, socket_path, shutdown_deadline).await;
    result
}

async fn serve_on_listener(
    state: &DaemonState,
    socket_path: &Path,
    idle_timeout: Duration,
) -> anyhow::Result<Instant> {
    let listener = LocalListener::bind(socket_path).map_err(|e| {
        tracing::error!(
            target: "hallouminate::daemon",
            socket = %socket_path.display(),
            error = %e,
            "failed to bind daemon socket",
        );
        anyhow::anyhow!("bind {}: {e}", socket_path.display())
    })?;
    // Tighten the socket itself to owner-only access — belt to the parent
    // dir's 0o700 suspenders. The daemon has no peer-credential auth on the
    // wire, so refuse to start rather than serve on a socket another local
    // user could connect to.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        tokio::fs::set_permissions(socket_path, perms)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to set owner-only permissions (0o600) on socket {}: {e}",
                    socket_path.display(),
                )
            })?;
    }
    tracing::info!(
        target: "hallouminate::daemon",
        socket = %socket_path.display(),
        "daemon listening"
    );

    let shutdown = state.shutdown_token().clone();
    let admission = Admission::default();
    let reserved = Arc::new(Semaphore::new(RESERVED_CONNECTIONS));
    let mut handlers: JoinSet<()> = JoinSet::new();
    loop {
        // Drain semantics (spec Curd 1 open question): cancelling the token
        // stops accepting *new* connections. Handlers are retained in
        // `handlers` (a `JoinSet`) so shutdown can drain or abort them under
        // a bounded deadline before the caller releases the socket and
        // single-instance flock — see the drain below.
        let (stream, _addr) = tokio::select! {
            _ = shutdown.cancelled() => {
                tracing::info!(target: "hallouminate::daemon", "shutdown requested; stopping accept loop");
                break;
            }
            // Reap finished handlers so the set holds only live ones.
            Some(_) = handlers.join_next(), if !handlers.is_empty() => continue,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(target: "hallouminate::daemon", error = %e, "accept error");
                    continue;
                }
            },
        };
        // Gate concurrently active handlers so unlimited clients can't spend
        // unbounded memory/CPU at once. The permit is acquired here, before
        // spawning, so an accepted-but-unhandled `LocalStream` and its task
        // never accumulate unbounded while waiting for a permit; it is
        // acquired against `shutdown.cancelled()` so waiting for a permit
        // never blocks drain/shutdown. `biased` takes a normal slot first.
        let (lane, permit) = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                tracing::info!(target: "hallouminate::daemon", "shutdown requested; stopping accept loop");
                break;
            }
            acquired = Arc::clone(&admission.normal_slots).acquire_owned() => match acquired {
                Ok(permit) => (Lane::Normal, permit),
                Err(_closed) => break,
            },
            acquired = Arc::clone(&reserved).acquire_owned() => match acquired {
                Ok(permit) => (Lane::Reserved, permit),
                Err(_closed) => break,
            },
        };
        let state = state.clone();
        let conn = state.enter_connection(WorkClass::External);
        let admission = Admission {
            lane,
            ..admission.clone()
        };
        handlers.spawn(
            async move {
                // Held for the handler's lifetime; decrements the active-connection
                // count on drop so idle-exit never fires mid-request (ADR-003).
                let _conn = conn;
                let _permit = permit;
                if let Err(e) = handle_connection(state, stream, idle_timeout, admission).await {
                    tracing::warn!(
                        target: "hallouminate::daemon",
                        error = %e,
                        "connection handler errored"
                    );
                }
            }
            .with_current_subscriber(),
        );
    }
    admission.close_idle_if_saturated();
    let shutdown_deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    drain_handlers(&mut handlers, shutdown_deadline).await;
    Ok(shutdown_deadline)
}

/// Wait for in-flight connection handlers to finish before the caller
/// releases the socket and single-instance flock — without this, a
/// replacement daemon could open the same LanceDB while an old mutation is
/// still running. Bounded by `deadline`: handlers that don't finish in time
/// are aborted so shutdown can never hang forever on a wedged handler.
async fn drain_handlers(handlers: &mut JoinSet<()>, deadline: Instant) {
    while handlers.try_join_next().is_some() {}
    if handlers.is_empty() {
        return;
    }
    let pending = handlers.len();
    tracing::info!(
        target: "hallouminate::daemon",
        pending,
        "draining in-flight connection handlers before releasing daemon resources",
    );
    let remaining = deadline.saturating_duration_since(Instant::now());
    let drained = tokio::time::timeout(remaining, async {
        while handlers.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            target: "hallouminate::daemon",
            timeout_secs = remaining.as_secs_f64(),
            "shutdown drain timed out; aborting remaining in-flight handlers",
        );
        handlers.abort_all();
        while handlers.join_next().await.is_some() {}
    }
}

async fn handle_connection(
    state: DaemonState,
    stream: LocalStream,
    idle_timeout: Duration,
    admission: Admission,
) -> anyhow::Result<()> {
    let io_timeout = match admission.lane {
        Lane::Normal => idle_timeout,
        Lane::Reserved => idle_timeout.min(RESERVED_IO_TIMEOUT),
    };
    // Best-effort peer identity, checked below against the mutating-request
    // allowlist (B6 defense-in-depth). Captured before `into_split` since the
    // whole `LocalStream` (not either half) exposes the peer: `AsRawFd` on
    // Unix, the pipe handle on Windows.
    #[cfg(unix)]
    let peer_identity = peer_credential_uid(&stream);
    #[cfg(unix)]
    let effective_uid = state.authorized_uid();
    #[cfg(unix)]
    let daemon_identity = Some(effective_uid);
    #[cfg(windows)]
    let peer_identity = stream.peer_user().ok();
    #[cfg(windows)]
    let daemon_identity = crate::windows_security::current_user_sid()
        .inspect_err(|error| {
            tracing::warn!(
                target: "hallouminate::daemon",
                error = %error,
                "daemon account lookup failed; refusing mutating requests on this connection",
            );
        })
        .ok()
        .cloned();
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = ipc_lines(read_half);
    let frame = tokio::select! {
        // A request that has already arrived wins over the shutdown cut.
        biased;
        read = tokio::time::timeout(io_timeout, lines.next()) => match read {
            Ok(frame) => frame,
            Err(_) => {
                tracing::debug!(
                    target: "hallouminate::daemon",
                    timeout_secs = io_timeout.as_secs_f64(),
                    "connection idle timeout waiting for request line; closing",
                );
                return Ok(());
            }
        },
        _ = admission.saturated_shutdown.cancelled() => return Ok(()),
    };
    let Some(frame) = frame else {
        return Ok(());
    };
    let request = match frame {
        Ok(line) => match serde_json::from_str::<DaemonRequest>(&line) {
            Ok(req) => Ok(req),
            Err(e) => Err(DaemonResponse::invalid_params(format!(
                "invalid request: {e}"
            ))),
        },
        Err(LinesCodecError::MaxLineLengthExceeded) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                cap_bytes = MAX_IPC_LINE_BYTES,
                "request line exceeded the size cap; returning structured error",
            );
            Err(DaemonResponse::invalid_params(format!(
                "request line exceeds {MAX_IPC_LINE_BYTES}-byte cap"
            )))
        }
        Err(LinesCodecError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => Err(
            DaemonResponse::invalid_params(format!("invalid request: {error}")),
        ),
        Err(LinesCodecError::Io(error)) => return Err(error.into()),
    };
    let (span, op) = match &request {
        Ok(req) => {
            let request_id = match &req.request_id {
                Some(request_id) => request_id.clone(),
                None => RequestId::generate(),
            };
            let op = req.payload.op_name();
            (
                oplog::root_span(&request_id, op, req.payload.corpus()),
                Some(op),
            )
        }
        Err(_rejected) => (
            oplog::root_span(&RequestId::generate(), oplog::UNKNOWN_OP, None),
            None,
        ),
    };
    let mut outcome = OutcomeGuard::new(span.clone(), state.shutdown_token().clone());
    state.note_dispatch();
    let mut idle_clock = IdleClock::Keep;
    let response = match request {
        Ok(req) => match authorize_peer(
            peer_identity.as_ref(),
            daemon_identity.as_ref(),
            &req.payload,
        ) {
            Some(denied) => {
                #[cfg(unix)]
                tracing::warn!(
                    target: "hallouminate::daemon",
                    op,
                    peer_uid = ?peer_identity,
                    effective_uid,
                    "mutating request denied by peer authorization",
                );
                #[cfg(windows)]
                tracing::warn!(
                    target: "hallouminate::daemon",
                    op,
                    peer_sid = ?peer_identity,
                    daemon_sid = ?daemon_identity,
                    "mutating request denied by peer authorization",
                );
                denied
            }
            None if !admission.lane.serves(&req.payload) => DaemonResponse::retryable(format!(
                "the daemon is busy: all {MAX_CONCURRENT_CONNECTIONS} connections are in use; retry later"
            )),
            None => {
                if let DaemonRequestPayload::Shutdown = req.payload {
                    admission.close_idle_if_saturated();
                }
                let candidate_idle_clock = idle_clock_for(&req.payload);
                let response = dispatch(&state, req).instrument(span).await;
                idle_clock = idle_clock_for_response(candidate_idle_clock, &response);
                response
            }
        },
        Err(rejected) => rejected,
    };
    // Request completed. Every request stamps the External clock; only
    // inference-bearing requests restart the idle-exit window (ADR-004).
    state.touch_activity(WorkClass::External, idle_clock);
    let Frame {
        response,
        text,
        fit,
    } = response_frame(response)?;
    log_error_response(op, &response);
    match fit {
        FrameFit::Fits => {
            let WarningSummary { count, codes } = warning_summary(&response);
            oplog::record_warnings(outcome.span(), count, &codes);
            outcome.record(response_outcome(&response));
        }
        FrameFit::Oversize => outcome.record(Outcome::InvalidParams),
    }
    let write_result = tokio::time::timeout(io_timeout, async {
        write_half.write_all(text.as_bytes()).await?;
        write_half.flush().await
    })
    .await;
    match write_result {
        Ok(res) => res?,
        Err(_) => {
            tracing::debug!(
                target: "hallouminate::daemon",
                timeout_secs = io_timeout.as_secs_f64(),
                "connection idle timeout writing response; closing",
            );
        }
    }
    Ok(())
}

/// Records the outcome of one operation on its root span. An operation that
/// ends without a recorded outcome is `cancelled`/`shutdown` when the daemon
/// is shutting down, and `internal` otherwise.
struct OutcomeGuard {
    span: tracing::Span,
    shutdown: CancellationToken,
    state: OutcomeState,
}

enum OutcomeState {
    Open,
    Recorded,
}

impl OutcomeGuard {
    fn new(span: tracing::Span, shutdown: CancellationToken) -> Self {
        Self {
            span,
            shutdown,
            state: OutcomeState::Open,
        }
    }

    fn span(&self) -> &tracing::Span {
        &self.span
    }

    fn record(&mut self, outcome: Outcome) {
        oplog::record_outcome(&self.span, outcome);
        self.state = OutcomeState::Recorded;
    }
}

impl Drop for OutcomeGuard {
    fn drop(&mut self) {
        match self.state {
            OutcomeState::Recorded => {}
            OutcomeState::Open => {
                let outcome = match self.shutdown.is_cancelled() {
                    true => Outcome::Cancelled(Reason::Shutdown),
                    false => Outcome::Internal,
                };
                oplog::record_outcome(&self.span, outcome);
            }
        }
    }
}

fn response_outcome(response: &DaemonResponse) -> Outcome {
    match response {
        DaemonResponse::Ok { .. } => Outcome::Ok,
        DaemonResponse::Err { kind, .. } => match kind {
            ErrorKind::InvalidParams => Outcome::InvalidParams,
            ErrorKind::Internal => Outcome::Internal,
            ErrorKind::Retryable => Outcome::Retryable,
        },
    }
}

struct WarningSummary {
    count: u64,
    codes: Vec<String>,
}

/// Counts the warnings of a success response. `ground` nests its coded
/// warnings under `response`; other operations return free-text warnings at
/// the top level, which have no code. Free text never leaves this function.
fn warning_summary(response: &DaemonResponse) -> WarningSummary {
    let mut summary = WarningSummary {
        count: 0,
        codes: Vec::new(),
    };
    let DaemonResponse::Ok { result } = response else {
        return summary;
    };
    if let Some(serde_json::Value::Array(items)) = result.get("results") {
        for item in items {
            let Some(serde_json::Value::Array(warnings)) = item.pointer("/result/warnings") else {
                continue;
            };
            summary.count = summary
                .count
                .saturating_add(u64::try_from(warnings.len()).unwrap_or(u64::MAX));
        }
        return summary;
    }
    let warnings = match result.pointer("/response/warnings") {
        Some(warnings) => Some(warnings),
        None => result.get("warnings"),
    };
    let Some(serde_json::Value::Array(warnings)) = warnings else {
        return summary;
    };
    summary.count = u64::try_from(warnings.len()).unwrap_or(u64::MAX);
    for warning in warnings {
        if let Some(code) = warning.get("code").and_then(serde_json::Value::as_str) {
            summary.codes.push(code.to_owned());
        }
    }
    summary
}

struct Frame {
    response: DaemonResponse,
    text: String,
    fit: FrameFit,
}

enum FrameFit {
    Fits,
    Oversize,
}

/// Serializes one response line and returns it with the response it encodes.
/// A response that cannot fit one IPC frame becomes an `invalid_params` error
/// that names the byte counts, because the client would otherwise fail on the
/// frame limit without a reason.
fn response_frame(response: DaemonResponse) -> serde_json::Result<Frame> {
    let mut text = serde_json::to_string(&response)?;
    text.push('\n');
    if text.len() <= MAX_IPC_LINE_BYTES {
        return Ok(Frame {
            response,
            text,
            fit: FrameFit::Fits,
        });
    }
    let oversize = text.len();
    let response = DaemonResponse::invalid_params(format!(
        "response is {oversize} bytes; the IPC limit is {MAX_IPC_LINE_BYTES} bytes. Narrow the request, for example with a smaller limit or corpus"
    ));
    let mut text = serde_json::to_string(&response)?;
    text.push('\n');
    Ok(Frame {
        response,
        text,
        fit: FrameFit::Oversize,
    })
}

/// Classify a request for the idle-exit window (ADR daemon-idle-exit-004).
/// Requests that embed or rerank restart it. Listings, reads, status, and
/// row pruning keep it, so a fleet of cheap polls cannot starve idle-exit.
fn idle_clock_for(payload: &super::ipc::DaemonRequestPayload) -> IdleClock {
    use super::ipc::DaemonRequestPayload;
    match payload {
        DaemonRequestPayload::Ground(_)
        | DaemonRequestPayload::Index(_)
        | DaemonRequestPayload::AddMarkdown(_)
        | DaemonRequestPayload::AddMarkdownBatch { .. } => IdleClock::Restart,
        DaemonRequestPayload::Ping
        | DaemonRequestPayload::ListCorpora
        | DaemonRequestPayload::ListFiles(_)
        | DaemonRequestPayload::ListTree(_)
        | DaemonRequestPayload::ReadMarkdown(_)
        | DaemonRequestPayload::DeleteMarkdown(_)
        | DaemonRequestPayload::Backlinks(_)
        | DaemonRequestPayload::CorpusStats { .. }
        | DaemonRequestPayload::Status
        | DaemonRequestPayload::Shutdown => IdleClock::Keep,
    }
}

fn idle_clock_for_response(
    candidate_idle_clock: IdleClock,
    response: &DaemonResponse,
) -> IdleClock {
    match response {
        DaemonResponse::Ok { .. } => candidate_idle_clock,
        DaemonResponse::Err { .. } => IdleClock::Keep,
    }
}

pub(super) fn lock_path_for(socket_path: &Path) -> PathBuf {
    let mut s = socket_path.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

pub(super) enum InstanceLock {
    Acquired(std::fs::File),
    HeldByAnother,
}

/// Retries a held lock briefly, so a short probe of the lock by `stop`
/// never makes a freshly spawned daemon exit before the lock frees.
async fn acquire_single_instance_with_grace(lock_path: &Path) -> anyhow::Result<InstanceLock> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    loop {
        match acquire_single_instance(lock_path)? {
            InstanceLock::HeldByAnother if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            outcome @ (InstanceLock::Acquired(_) | InstanceLock::HeldByAnother) => {
                return Ok(outcome);
            }
        }
    }
}

/// Take a non-blocking exclusive lock on the lockfile next to the socket.
/// The acquired file holds the lock; closing it releases the lock. A second
/// daemon on the same socket fails `File::try_lock` with `WouldBlock` and
/// gets `HeldByAnother`. Any other open or lock failure is an error.
pub(super) fn acquire_single_instance(lock_path: &Path) -> anyhow::Result<InstanceLock> {
    use std::fs::TryLockError;

    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(lock_path)
        .map_err(|error| anyhow::anyhow!("open lockfile {}: {error}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock::Acquired(file)),
        Err(TryLockError::WouldBlock) => Ok(InstanceLock::HeldByAnother),
        Err(TryLockError::Error(error)) => {
            Err(anyhow::anyhow!("lock {}: {error}", lock_path.display()))
        }
    }
}

/// Reports whether no daemon holds the lock at `lock_path`.
///
/// A missing lockfile counts as released. A lock that this call can take
/// counts as released, and the call drops it at once. A lock that another
/// handle holds counts as held. This probe never creates the lockfile.
///
/// # Errors
///
/// Returns [`std::io::Error`] if the lockfile cannot be opened or locked for
/// a reason other than absence or contention.
///
/// [`std::io::Error`]: std::io::Error
pub(super) fn daemon_lock_released(lock_path: &Path) -> std::io::Result<bool> {
    use std::fs::TryLockError;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Reject mutating requests (`AddMarkdown`/`DeleteMarkdown`/`Index`/
/// `Shutdown`) from a peer whose identity (uid on Unix, SID on Windows)
/// doesn't match the daemon's (B6 defense-in-depth). The endpoint is already
/// owner-only (0o600 / 0o700 on Unix, owner-only DACLs on Windows, set in
/// [`serve_on_listener`]/[`prepare_socket_dir`]),
/// so this only matters if those perms are loosened after boot on a shared
/// machine. Read-only requests (Ping/Ground/List*/Backlinks/ReadMarkdown/
/// CorpusStats) are unrestricted. A `None` identity (peer credential or
/// daemon account lookup unsupported or failed) fails closed for mutating
/// requests rather than silently allowing them.
fn authorize_peer<T: std::fmt::Display + PartialEq>(
    peer_identity: Option<T>,
    daemon_identity: Option<T>,
    payload: &super::ipc::DaemonRequestPayload,
) -> Option<DaemonResponse> {
    if !is_mutating_payload(payload) {
        return None;
    }
    match (peer_identity, daemon_identity) {
        (Some(identity), Some(daemon)) if identity == daemon => None,
        (Some(identity), Some(daemon)) => Some(DaemonResponse::invalid_params(format!(
            "peer identity {identity} is not authorized for mutating requests (daemon identity {daemon})"
        ))),
        (None, Some(_)) => Some(DaemonResponse::invalid_params(
            "peer credentials unavailable; refusing mutating request",
        )),
        (_, None) => Some(DaemonResponse::invalid_params(
            "daemon identity unavailable; refusing mutating request",
        )),
    }
}

fn is_mutating_payload(payload: &super::ipc::DaemonRequestPayload) -> bool {
    use super::ipc::DaemonRequestPayload;
    match payload {
        DaemonRequestPayload::AddMarkdown(_)
        | DaemonRequestPayload::AddMarkdownBatch { .. }
        | DaemonRequestPayload::DeleteMarkdown(_)
        | DaemonRequestPayload::Index(_)
        | DaemonRequestPayload::Shutdown => true,
        DaemonRequestPayload::Ping
        | DaemonRequestPayload::Ground(_)
        | DaemonRequestPayload::ListCorpora
        | DaemonRequestPayload::ListFiles(_)
        | DaemonRequestPayload::ListTree(_)
        | DaemonRequestPayload::ReadMarkdown(_)
        | DaemonRequestPayload::Backlinks(_)
        | DaemonRequestPayload::CorpusStats { .. }
        | DaemonRequestPayload::Status => false,
    }
}

/// Best-effort peer uid of a connected Unix-domain socket: `SO_PEERCRED` on
/// Linux, `getpeereid` on macOS/BSD (rustix's `net::sockopt::socket_peercred`
/// is Linux-only, so it can't cover both). `None` on any error or
/// unsupported platform; [`authorize_peer`] fails closed for mutating
/// requests in that case.
#[cfg(unix)]
fn peer_credential_uid(stream: &LocalStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    raw_peer_uid(stream.as_raw_fd())
}

#[cfg(target_os = "linux")]
fn raw_peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if ret == 0 { Some(cred.uid) } else { None }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn raw_peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let ret = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    if ret == 0 { Some(uid) } else { None }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
#[cfg(unix)]
fn raw_peer_uid(_fd: std::os::fd::RawFd) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn batch_warning_summary_counts_the_warnings_of_each_ok_item() {
        let response = DaemonResponse::Ok {
            result: serde_json::json!({
                "results": [
                    {"status": "ok", "result": {"warnings": ["a", "b"]}},
                    {"status": "err", "kind": "invalid_params", "message": "bad"},
                    {"status": "ok", "result": {}},
                    {"status": "ok", "result": {"warnings": ["c"]}},
                ]
            }),
        };
        let WarningSummary { count, codes } = warning_summary(&response);
        assert_eq!(count, 3);
        assert!(codes.is_empty());
    }

    #[test]
    fn daemon_lock_released_is_true_when_the_lockfile_is_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("daemon.sock.lock");

        assert!(daemon_lock_released(&lock_path).expect("probe"));
        assert!(
            !lock_path.exists(),
            "the probe must not create the lockfile"
        );
    }

    #[test]
    fn daemon_lock_released_is_true_when_the_lock_is_free() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("daemon.sock.lock");
        std::fs::write(&lock_path, b"").expect("create lockfile");

        assert!(daemon_lock_released(&lock_path).expect("probe"));
        let relock = acquire_released_lock(&lock_path);
        drop(relock);
    }

    #[test]
    fn daemon_lock_released_is_false_while_another_handle_holds_the_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("daemon.sock.lock");
        let InstanceLock::Acquired(held) = acquire_single_instance(&lock_path).expect("lock")
        else {
            panic!("first handle must acquire the lock");
        };

        assert!(!daemon_lock_released(&lock_path).expect("probe"));

        drop(held);
    }

    fn ping_request_bytes() -> Vec<u8> {
        serde_json::to_vec(&DaemonRequest::new(
            PathBuf::from("."),
            super::super::ipc::DaemonRequestPayload::Ping,
        ))
        .expect("serialize request")
    }

    fn request_bytes(total_bytes: usize) -> Vec<u8> {
        let mut bytes = ping_request_bytes();
        assert!(bytes.len() < total_bytes);
        bytes.resize(total_bytes - 1, b' ');
        bytes.push(b'\n');
        bytes
    }

    async fn exchange_request(bytes: Vec<u8>) -> Option<DaemonResponse> {
        exchange_request_with(|_, _| {}, |_| bytes).await
    }

    async fn exchange_request_with(
        configure: impl FnOnce(&mut Config, &Path),
        request: impl FnOnce(&Path) -> Vec<u8>,
    ) -> Option<DaemonResponse> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        configure(&mut cfg, tmp.path());
        let bytes = request(tmp.path());
        let state = DaemonState::open(cfg, None).await.expect("open state");
        exchange_on_socket(state, tmp.path().join("request.sock"), bytes).await
    }

    async fn exchange_on_socket(
        state: DaemonState,
        socket: PathBuf,
        bytes: Vec<u8>,
    ) -> Option<DaemonResponse> {
        let listener = LocalListener::bind(&socket).expect("bind request socket");
        let client = tokio::spawn(async move {
            let mut stream = LocalStream::connect(&socket)
                .await
                .expect("connect request");
            let _ = stream.write_all(&bytes).await;
            // A named pipe has no half-close, so `shutdown` sends no
            // end-of-file. A request must end with a line feed there.
            #[cfg(windows)]
            {
                if bytes.last() != Some(&b'\n') {
                    let _ = stream.write_all(b"\n").await;
                }
            }
            let _ = stream.shutdown().await;
            let mut lines = ipc_lines(stream);
            let line = lines.next().await.transpose().expect("read response")?;
            Some(serde_json::from_str(&line).expect("decode response"))
        });
        let (stream, _) = listener.accept().await.expect("accept request");
        handle_connection(state, stream, Duration::from_secs(5), Admission::default())
            .await
            .expect("handle request");
        client.await.expect("request client")
    }

    fn assert_ping_response(response: Option<DaemonResponse>) {
        match response.expect("response") {
            DaemonResponse::Ok { result } => assert!(result.is_object()),
            DaemonResponse::Err { kind, message } => {
                panic!("ping request failed with {kind:?}: {message}")
            }
        }
    }

    fn invalid_request_message(response: Option<DaemonResponse>) -> String {
        match response.expect("response") {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, super::super::ipc::ErrorKind::InvalidParams);
                message
            }
            DaemonResponse::Ok { result } => panic!("invalid request returned {result:?}"),
        }
    }

    #[test]
    fn oversize_response_becomes_an_invalid_params_error_naming_byte_counts() {
        let oversize = DaemonResponse::ok(&"x".repeat(MAX_IPC_LINE_BYTES));
        let Frame {
            response: sent,
            text: frame,
            fit,
        } = response_frame(oversize).expect("frame");
        let DaemonResponse::Err { .. } = sent else {
            panic!("the returned response must be the error that was framed");
        };
        let FrameFit::Oversize = fit else {
            panic!("an oversize response must report the oversize fit");
        };
        assert!(frame.len() <= MAX_IPC_LINE_BYTES, "{}", frame.len());
        let DaemonResponse::Err { kind, message } =
            serde_json::from_str(frame.trim_end()).expect("parse frame")
        else {
            panic!("a response over the IPC limit must become an error");
        };
        assert_eq!(kind, super::super::ipc::ErrorKind::InvalidParams);
        assert!(
            message.contains(&format!("the IPC limit is {MAX_IPC_LINE_BYTES} bytes")),
            "{message}"
        );
        assert!(message.contains("response is 4194"), "{message}");
    }

    #[test]
    fn response_at_the_frame_cap_passes_through() {
        let text = "x".repeat(MAX_IPC_LINE_BYTES - 64);
        let Frame {
            response: _,
            text: frame,
            fit,
        } = response_frame(DaemonResponse::ok(&text)).expect("frame");
        let FrameFit::Fits = fit else {
            panic!("a response inside the limit must report the fits fit");
        };
        assert!(frame.len() <= MAX_IPC_LINE_BYTES);
        let DaemonResponse::Ok { .. } = serde_json::from_str(frame.trim_end()).expect("parse")
        else {
            panic!("a response inside the limit must stay a success");
        };
    }

    #[tokio::test]
    async fn request_below_newline_inclusive_byte_cap_is_accepted() {
        let response = exchange_request(request_bytes(MAX_IPC_LINE_BYTES - 1)).await;
        assert_ping_response(response);
    }

    #[tokio::test]
    async fn request_at_newline_inclusive_byte_cap_is_accepted() {
        let response = exchange_request(request_bytes(MAX_IPC_LINE_BYTES)).await;
        assert_ping_response(response);
    }

    #[tokio::test]
    async fn request_above_newline_inclusive_byte_cap_gets_structured_error() {
        let response = exchange_request(request_bytes(MAX_IPC_LINE_BYTES + 1)).await;
        let message = invalid_request_message(response);
        assert_eq!(
            message,
            format!("request line exceeds {MAX_IPC_LINE_BYTES}-byte cap")
        );
    }

    #[tokio::test]
    async fn invalid_utf8_request_gets_structured_error() {
        let message = invalid_request_message(exchange_request(vec![0xff, b'\n']).await);
        assert!(message.contains("Unable to decode input as UTF8"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn empty_request_closes_without_response() {
        match exchange_request(Vec::new()).await {
            None => {}
            Some(response) => panic!("empty request returned {response:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn request_without_lf_is_decoded_at_eof() {
        let response = exchange_request(ping_request_bytes()).await;
        assert_ping_response(response);
    }

    fn daemon_events(
        capture: &crate::test_support::EventCapture,
    ) -> Vec<crate::test_support::CapturedEvent> {
        capture.events_for("hallouminate::daemon")
    }

    #[tokio::test]
    async fn internal_error_response_logs_one_error_event_with_the_message() {
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let response = exchange_request_with(
            |cfg, tmp| {
                cfg.corpora.push(hallouminate_domain::common::CorpusConfig {
                    name: "broken".to_string(),
                    paths: vec![tmp.join("docs").to_string_lossy().into_owned()],
                    globs: vec!["a[b".to_string()],
                    exclude: Vec::new(),
                    global: false,
                });
            },
            |cwd| {
                serde_json::to_vec(&DaemonRequest::new(
                    cwd.to_path_buf(),
                    super::super::ipc::DaemonRequestPayload::ListFiles(
                        super::super::ipc::ListFilesRequest {
                            corpus: Some("broken".to_string()),
                        },
                    ),
                ))
                .expect("serialize request")
            },
        )
        .await;
        let message = match response.expect("response") {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, super::super::ipc::ErrorKind::Internal, "{message}");
                message
            }
            DaemonResponse::Ok { result } => panic!("invalid glob listed files: {result:?}"),
        };
        let events = daemon_events(&capture);
        let mut errors = Vec::new();
        for event in &events {
            if event.level == tracing::Level::ERROR {
                errors.push(event);
            }
        }
        assert_eq!(errors.len(), 1, "{events:?}");
        let event = errors[0];
        assert_eq!(
            event.fields.get("kind").map(String::as_str),
            Some("Internal")
        );
        assert_eq!(
            event.fields.get("op").map(String::as_str),
            Some("list_files")
        );
        let logged = event.fields.get("message").expect("message field");
        assert!(logged.contains(&message), "{logged} lacks {message}");
    }

    // The search path raises an indexer error only for a non-UTF-8 canonical
    // root or a corrupt store. APFS rejects non-UTF-8 file names, so macOS
    // cannot create this fixture.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn logging_ground_search_failure_has_one_error_and_keeps_wire_message() {
        use hallouminate_domain::common::CorpusConfig;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let seed = tmp.path().join("seed");
        std::fs::create_dir(&seed).expect("create seed root");
        std::fs::write(seed.join("note.md"), "# Seed\n\nFixture text.\n").expect("write seed");
        let broken = tmp.path().join("broken");
        let non_utf8 = tmp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"non-utf8-root-\xff"));
        std::fs::create_dir(&non_utf8).expect("create non-UTF-8 root");
        std::os::unix::fs::symlink(non_utf8, &broken).expect("link broken root");

        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.search.cold_wait_ms = 0;
        cfg.storage.ground_dir = tmp.path().join("ground").display().to_string();
        for (name, path) in [("seed", seed), ("broken", broken)] {
            cfg.corpora.push(CorpusConfig {
                name: name.into(),
                paths: vec![path.display().to_string()],
                globs: vec!["**/*.md".into()],
                exclude: Vec::new(),
                global: false,
            });
        }
        let state = DaemonState::open(cfg, None).await.expect("open state");
        let index: DaemonRequest = serde_json::from_value(serde_json::json!({
            "cwd": tmp.path(),
            "payload": {"op": "index", "corpus": "seed"},
        }))
        .expect("build index request");
        let indexed = dispatch(&state, index).await;
        let DaemonResponse::Ok { result } = indexed else {
            panic!("index seed: {indexed:?}");
        };
        assert_eq!(result["corpora"][0]["name"], "seed", "{result}");

        let query = "private-ground-query-c94b";
        let request = serde_json::to_vec(&serde_json::json!({
            "cwd": tmp.path(),
            "payload": {"op": "ground", "corpus": "broken", "query": query, "match_mode": "phrase"},
        }))
        .expect("serialize ground request");
        let (capture, _guard) = crate::test_support::RenderedLogs::install("hallouminate=info");
        let response =
            exchange_on_socket(state, tmp.path().join("ground-test.sock"), request).await;
        let DaemonResponse::Err { kind, message } = response.expect("response") else {
            panic!("the store must reject the non-UTF-8 root");
        };
        assert_eq!(kind, super::super::ipc::ErrorKind::Internal);
        assert_eq!(message, "ground failed (indexer error)");

        let logs = capture.rendered();
        let mut failures = Vec::new();
        for line in logs.lines() {
            if line.contains(" ERROR ") || line.contains("ground failed") || line.contains(" kind=")
            {
                failures.push(line);
            }
        }
        assert_eq!(failures.len(), 1, "{logs}");
        assert!(failures[0].contains(" ERROR "), "{logs}");
        assert!(failures[0].contains(r#"op="ground""#), "{logs}");
        assert!(failures[0].contains("kind=Internal"), "{logs}");
        assert!(failures[0].contains("indexer error"), "{logs}");
        assert!(!logs.contains(query), "{logs}");
    }

    #[tokio::test]
    async fn logging_invalid_json_keeps_request_values_only_on_wire() {
        let marker = "private-request-op-8f25";
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let request = format!(r#"{{"cwd":".","payload":{{"op":"{marker}"}}}}"#);
        let message = invalid_request_message(exchange_request(request.into_bytes()).await);
        assert!(message.contains(marker), "{message}");
        let events = daemon_events(&capture);
        let mut failures = Vec::new();
        for event in &events {
            if event.fields.contains_key("kind") {
                failures.push(event);
            }
        }
        assert_eq!(failures.len(), 1, "{events:?}");
        let event = failures[0];
        assert_eq!(event.level, tracing::Level::DEBUG);
        assert_eq!(
            event.fields.get("kind").map(String::as_str),
            Some("InvalidParams")
        );
        assert_eq!(event.fields.get("op"), None);
        let logged = event.fields.get("message").expect("message field");
        assert!(!logged.contains(marker), "{logged}");
        assert_eq!(logged, "request failed");
    }

    #[tokio::test]
    async fn successful_request_logs_no_failure_event() {
        let (capture, _guard) = crate::test_support::EventCapture::install();
        assert_ping_response(exchange_request(ping_request_bytes()).await);
        for event in daemon_events(&capture) {
            assert!(!event.fields.contains_key("kind"), "{event:?}");
        }
    }

    #[test]
    fn logging_error_kinds_use_their_levels_without_non_internal_message_text() {
        let (capture, _guard) = crate::test_support::EventCapture::install();
        log_error_response(
            Some("ground"),
            &DaemonResponse::retryable("private-retryable-91e7"),
        );
        log_error_response(
            Some("ground"),
            &DaemonResponse::invalid_params("private-invalid-902f"),
        );
        log_error_response(Some("ground"), &DaemonResponse::internal("boom"));
        log_error_response(Some("ground"), &DaemonResponse::ok(&"fine"));
        let mut levels = Vec::new();
        for event in daemon_events(&capture) {
            levels.push(event.level);
            if event.level != tracing::Level::ERROR {
                assert_eq!(event.fields["message"], "request failed");
            }
        }
        assert_eq!(
            levels,
            vec![
                tracing::Level::INFO,
                tracing::Level::DEBUG,
                tracing::Level::ERROR
            ]
        );
    }

    #[test]
    fn internal_failure_diagnostics_escape_controls_without_changing_wire_text() {
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let response = DaemonResponse::internal("first\r\nsecond\tline");
        let Frame {
            response: sent,
            text: frame,
            fit: _,
        } = response_frame(response).expect("frame error response");
        log_error_response(Some("list_files"), &sent);
        let events = daemon_events(&capture);
        assert_eq!(events.len(), 1, "{events:?}");
        let logged = events[0].fields.get("message").expect("message field");
        assert_eq!(logged, r"request failed: first\r\nsecond\tline");
        let DaemonResponse::Err { kind, message } =
            serde_json::from_str(&frame).expect("decode wire response")
        else {
            panic!("response must be an error");
        };
        assert_eq!(kind, super::super::ipc::ErrorKind::Internal);
        assert_eq!(message, "first\r\nsecond\tline");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn truncated_request_at_eof_gets_structured_error() {
        let message = invalid_request_message(exchange_request(br#"{"cwd":"#.to_vec()).await);
        assert!(message.starts_with("invalid request:"));
    }

    #[tokio::test]
    async fn idle_request_times_out_and_closes_without_response() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open state");
        let socket = tmp.path().join("idle.sock");
        let listener = LocalListener::bind(&socket).expect("bind idle socket");
        let client = LocalStream::connect(&socket)
            .await
            .expect("connect idle client");
        let (stream, _) = listener.accept().await.expect("accept idle request");
        handle_connection(
            state,
            stream,
            Duration::from_millis(10),
            Admission::default(),
        )
        .await
        .expect("handle idle request");
        let mut lines = ipc_lines(client);
        assert_eq!(lines.next().await.transpose().expect("read idle EOF"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saturated_shutdown_survives_a_permit_returned_before_drain() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open state");
        let socket = tmp.path().join("stop.sock");
        let server = serve(&state, &socket);
        tokio::pin!(server);
        let fill = async {
            crate::test_support::wait_until(Duration::from_secs(5), "daemon socket", || async {
                socket.exists()
            })
            .await;
            let mut held = Vec::new();
            for _ in 0..MAX_CONCURRENT_CONNECTIONS {
                held.push(LocalStream::connect(&socket).await.expect("connect normal"));
            }
            held
        };
        let mut held = tokio::select! {
            held = fill => held,
            result = &mut server => panic!("server ended before stop: {result:?}"),
        };

        let stop = crate::lifecycle::stop_at(&socket);
        tokio::pin!(stop);
        tokio::select! {
            biased;
            _ = state.shutdown_token().cancelled() => {}
            result = &mut server => panic!("server ended before cancellation: {result:?}"),
            result = &mut stop => panic!("stop ended before cancellation: {result:?}"),
        }
        let mut finishing = held.pop().expect("one normal connection");
        finishing.shutdown().await.expect("send EOF");
        let mut lines = ipc_lines(finishing);
        let eof = tokio::time::timeout(Duration::from_secs(5), lines.next())
            .await
            .expect("normal handler must finish before drain");
        assert!(eof.is_none());

        tokio::try_join!(server, stop).expect("stop must finish with silent readers still held");
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn shutdown_drain_counts_only_live_handlers() {
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let shutdown = CancellationToken::new();
        let release = CancellationToken::new();
        let mut handlers = JoinSet::new();
        handlers.spawn(release.clone().cancelled_owned());
        let finished = handlers.spawn({
            let shutdown = shutdown.clone();
            async move { shutdown.cancel() }
        });
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {}
            joined = handlers.join_next() => panic!("shutdown must win the tie: {joined:?}"),
        }
        assert!(finished.is_finished());

        tokio::join!(
            biased;
            drain_handlers(&mut handlers, Instant::now() + SHUTDOWN_DRAIN_TIMEOUT),
            async { release.cancel() }
        );

        let mut pending = Vec::new();
        for event in capture.events_for("hallouminate::daemon") {
            if let Some(count) = event.fields.get("pending") {
                pending.push(count.clone());
            }
        }
        assert_eq!(pending, ["1"]);
    }

    // A named-pipe client cannot half-close, so the Unix EOF tests above cannot
    // read the reply. Dropping the client still delivers EOF to the server, and
    // the connection must end at that EOF rather than at the idle timeout.
    #[cfg(windows)]
    #[tokio::test]
    async fn client_disconnect_mid_request_ends_connection_before_idle_timeout() {
        let partial_requests = [ping_request_bytes(), br#"{"cwd":"#.to_vec()];
        for bytes in partial_requests {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut cfg = Config::default();
            cfg.embeddings.enabled = false;
            cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
            let state = DaemonState::open(cfg, None).await.expect("open state");
            let socket = tmp.path().join("eof.sock");
            let listener = LocalListener::bind(&socket).expect("bind eof socket");
            let mut client = LocalStream::connect(&socket)
                .await
                .expect("connect eof client");
            client
                .write_all(&bytes)
                .await
                .expect("write partial request");
            drop(client);
            let (stream, _) = listener.accept().await.expect("accept eof request");
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                handle_connection(state, stream, Duration::from_secs(60), Admission::default()),
            )
            .await;
            assert!(
                outcome.is_ok(),
                "connection must end at client EOF, not at the idle timeout"
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_waits_for_windows_daemon_to_drain() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = Config::default();
        config.embeddings.enabled = false;
        config.daemon.maintenance_interval_secs = 0;
        config.storage.ground_dir = directory
            .path()
            .join("ground")
            .to_string_lossy()
            .into_owned();
        let state = DaemonState::open(config, None).await?;
        let shutdown = state.shutdown_token().clone();
        let socket = directory.path().join("daemon.sock");
        let server_socket = socket.clone();
        let server = tokio::spawn(async move { serve(&state, &server_socket).await });

        let mut draining = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match LocalStream::connect(&socket).await {
                    Ok(stream) => break Ok(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => break Err(error),
                }
            }
        })
        .await??;
        draining.write_all(b"{").await?;

        let stop = super::super::lifecycle::stop_at(&socket);
        tokio::pin!(stop);
        tokio::select! {
            result = &mut stop => panic!("stop returned before shutdown: {result:?}"),
            requested = tokio::time::timeout(Duration::from_secs(2), shutdown.cancelled()) => {
                requested?;
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(7), &mut stop)
                .await
                .is_err(),
            "stop must wait while the daemon drains a connection"
        );
        drop(draining);
        stop.await?;
        assert!(!socket.exists(), "stop must wait for endpoint cleanup");
        let _next_daemon = acquire_single_instance(&lock_path_for(&socket))?;
        let served = tokio::time::timeout(Duration::from_secs(5), server).await?;
        served??;
        Ok(())
    }

    #[test]
    fn lock_path_appends_dot_lock_suffix() {
        let sock = PathBuf::from("/tmp/hallouminate/daemon.sock");
        assert_eq!(
            lock_path_for(&sock),
            PathBuf::from("/tmp/hallouminate/daemon.sock.lock"),
        );
    }

    async fn watchdog_state(tmp: &tempfile::TempDir) -> DaemonState {
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        cfg.daemon.watchdog_stall_secs = 1;
        DaemonState::open(cfg, None).await.expect("open")
    }

    /// The daemon must die when no task can run any more.
    #[test]
    fn watchdog_aborts_when_every_runtime_worker_is_blocked() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let trip_path = tmp.path().join("watchdog-trips");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let state = runtime.block_on(async {
            let state = watchdog_state(&tmp).await;
            let abort = Box::new(move || tx.send(()).expect("abort receiver dropped"));
            spawn_watchdog(&state, trip_path.clone(), abort);
            state
        });
        rx.recv_timeout(Duration::from_secs(4))
            .expect_err("a healthy runtime must not trip the watchdog");

        let release = Arc::new(std::sync::Barrier::new(3));
        for _ in 0..2 {
            let release = Arc::clone(&release);
            runtime.spawn(async move { release.wait() });
        }
        let tripped = rx.recv_timeout(Duration::from_secs(10));
        // Before the assertion: a runtime drop waits for its blocked workers.
        release.wait();
        tripped.expect("a frozen runtime must trip the watchdog");
        assert!(
            trip_path.exists(),
            "the trip must be on disk for the next boot"
        );
        state.shutdown_token().cancel();
    }

    /// One stuck write blocks the other writes, but not the daemon.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchdog_ignores_a_stuck_task_that_blocks_all_writes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = watchdog_state(&tmp).await;
        let _stuck = state
            .write_lane()
            .acquire_owned()
            .await
            .expect("write lane");
        let trip_path = tmp.path().join("watchdog-trips");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_watchdog(
            &state,
            trip_path.clone(),
            Box::new(move || tx.send(()).expect("abort receiver dropped")),
        );

        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect_err("a stuck task must not abort the daemon");
        assert!(!trip_path.exists());
        state.shutdown_token().cancel();
    }

    // A missing socket is the normal first-boot case: pre-bind cleanup must
    // treat `NotFound` as success, never an error, so the boot path proceeds
    // straight to `bind`.
    #[tokio::test]
    async fn remove_stale_socket_tolerates_missing_file() {
        let dir = std::env::temp_dir().join(format!("hallouminate-test-{}", std::process::id()));
        let missing = dir.join("never-existed.sock");
        assert!(!missing.exists());
        // Returns without panicking; the `NotFound` branch is the silent path.
        remove_stale_socket(&missing).await;
        assert!(!missing.exists());
    }

    // When a prior daemon left a socket behind, pre-bind cleanup must actually
    // unlink it — otherwise the later `bind` fails with EADDRINUSE.
    #[tokio::test]
    async fn remove_stale_socket_unlinks_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "hallouminate-test-{}-{}",
            std::process::id(),
            "stale"
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let stale = dir.join("daemon.sock");
        std::fs::write(&stale, b"").expect("create stale socket stand-in");
        assert!(stale.exists());
        remove_stale_socket(&stale).await;
        assert!(!stale.exists(), "stale socket must be removed before bind");
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── B6: peer-credential authorization ──────────────────────────────

    #[test]
    fn authorize_peer_allows_same_uid_mutating_request() {
        use super::super::ipc::{AddMarkdownRequest, DaemonRequestPayload};
        let payload = DaemonRequestPayload::AddMarkdown(AddMarkdownRequest::default());
        assert!(
            authorize_peer(Some(501), Some(501), &payload).is_none(),
            "same-uid peer must be authorized for a mutating request"
        );
    }

    #[test]
    fn authorize_peer_rejects_different_uid_mutating_request() {
        use super::super::ipc::{AddMarkdownRequest, DaemonRequestPayload};
        let payload = DaemonRequestPayload::AddMarkdown(AddMarkdownRequest::default());
        let response = authorize_peer(Some(999), Some(501), &payload)
            .expect("different-uid peer must be rejected for a mutating request");
        match response {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(
                    kind,
                    super::super::ipc::ErrorKind::InvalidParams,
                    "{message}"
                );
                assert!(
                    message.contains("999") && message.contains("501"),
                    "{message}"
                );
            }
            DaemonResponse::Ok { result } => {
                panic!("unauthorized mutating request must error; got Ok({result:?})")
            }
        }
    }

    #[test]
    fn only_inference_bearing_requests_restart_the_idle_window() {
        use super::super::ipc::{
            AddMarkdownRequest, DaemonRequestPayload, GroundRequest, IndexRequest,
        };
        let restarting = [
            DaemonRequestPayload::Ground(GroundRequest {
                query: "cheese".into(),
                corpus: None,
                top_files: None,
                chunks_per_file: None,
                limit: None,
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: Default::default(),
                group_by: Default::default(),
                output: Default::default(),
            }),
            DaemonRequestPayload::Index(IndexRequest {
                corpus: None,
                paths_from: None,
                strict: false,
                background: false,
            }),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest::default()),
        ];
        for payload in &restarting {
            assert_eq!(idle_clock_for(payload), IdleClock::Restart, "{payload:?}");
        }
        let keeping = [
            DaemonRequestPayload::Ping,
            DaemonRequestPayload::ListCorpora,
            DaemonRequestPayload::Status,
            DaemonRequestPayload::CorpusStats { corpus: None },
        ];
        for payload in &keeping {
            assert_eq!(idle_clock_for(payload), IdleClock::Keep, "{payload:?}");
        }
    }

    #[test]
    fn failed_inference_request_keeps_the_idle_window() {
        use super::super::ipc::{DaemonRequestPayload, GroundRequest};
        let payload = DaemonRequestPayload::Ground(GroundRequest {
            query: "cheese".into(),
            corpus: None,
            top_files: None,
            chunks_per_file: None,
            limit: None,
            snippet_chars: None,
            footnote_mode: Default::default(),
            match_mode: Default::default(),
            group_by: Default::default(),
            output: Default::default(),
        });
        let response = DaemonResponse::invalid_params("invalid corpus");
        assert_eq!(
            idle_clock_for_response(idle_clock_for(&payload), &response),
            IdleClock::Keep,
            "a failed inference-capable request must not reset idle-exit"
        );
    }
    #[test]
    fn authorize_peer_allows_different_uid_read_only_request() {
        use super::super::ipc::DaemonRequestPayload;
        assert!(
            authorize_peer(Some(999), Some(501), &DaemonRequestPayload::Ping).is_none(),
            "read-only requests must stay unrestricted regardless of peer uid"
        );
    }

    #[test]
    fn authorize_peer_fails_closed_when_peer_uid_unknown() {
        use super::super::ipc::{AddMarkdownRequest, DaemonRequestPayload};
        let payload = DaemonRequestPayload::AddMarkdown(AddMarkdownRequest::default());
        assert!(
            authorize_peer(None, Some(501), &payload).is_some(),
            "unresolvable peer credentials must fail closed for a mutating request"
        );
    }

    #[test]
    fn authorize_peer_without_daemon_identity_refuses_only_mutating_requests() {
        use super::super::ipc::{AddMarkdownRequest, DaemonRequestPayload};
        assert!(
            authorize_peer(Some(501), None, &DaemonRequestPayload::Ping).is_none(),
            "a failed daemon account lookup must not block read-only requests"
        );
        let payload = DaemonRequestPayload::AddMarkdown(AddMarkdownRequest::default());
        let response = authorize_peer(Some(501), None, &payload)
            .expect("a failed daemon account lookup must fail closed for a mutating request");
        let DaemonResponse::Err { kind, message } = response else {
            panic!("mutating request without a daemon identity succeeded");
        };
        assert_eq!(kind, super::super::ipc::ErrorKind::InvalidParams);
        assert!(message.contains("daemon identity unavailable"), "{message}");
    }

    /// Acquire a lock we expect to have just been released, tolerating the
    /// brief `flock`-release-after-close window (deferred `fput`). Panics if
    /// the lock never becomes acquirable — that is a real leak, not the window.
    fn acquire_released_lock(lock_path: &Path) -> std::fs::File {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match acquire_single_instance(lock_path) {
                Ok(InstanceLock::Acquired(file)) => return file,
                Ok(InstanceLock::HeldByAnother) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Ok(InstanceLock::HeldByAnother) => {
                    panic!("replacement daemon never acquired released lock")
                }
                Err(e) => panic!("lock attempt failed: {e:#}"),
            }
        }
    }

    #[tokio::test]
    async fn finish_shutdown_drains_maintenance_before_releasing_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket_path = tmp.path().join("daemon.sock");
        let lock_path = lock_path_for(&socket_path);
        let InstanceLock::Acquired(lock) =
            acquire_single_instance(&lock_path).expect("first daemon lock")
        else {
            panic!("first daemon must acquire the lock");
        };
        let (release, wait_for_release) = tokio::sync::oneshot::channel::<()>();
        let maintenance = tokio::spawn(async move {
            wait_for_release.await.expect("release maintenance");
        });
        let cleanup_socket_path = socket_path.clone();
        let shutdown = tokio::spawn(async move {
            finish_shutdown(
                Some(maintenance),
                lock,
                &cleanup_socket_path,
                Instant::now() + Duration::from_secs(1),
            )
            .await;
        });

        tokio::task::yield_now().await;
        match acquire_single_instance(&lock_path).expect("lock attempt") {
            InstanceLock::HeldByAnother => {}
            InstanceLock::Acquired(_) => {
                panic!("replacement daemon must not acquire the lock while maintenance is running")
            }
        }

        release.send(()).expect("finish maintenance");
        shutdown.await.expect("finish shutdown");
        // `finish_shutdown` has returned, so cleanup dropped the lock file —
        // but Linux releases the `flock` during deferred `fput`, so an
        // immediate re-acquire on a fresh fd can still momentarily see
        // `EWOULDBLOCK` under load. This is the same benign window `cleanup`
        // documents for a racing respawn; a real replacement daemon is
        // restarted and retries, so the test retries too. A genuinely leaked
        // lock never becomes acquirable and exhausts the budget below.
        let replacement = acquire_released_lock(&lock_path);
        drop(replacement);
    }

    #[test]
    fn markdown_batch_requires_peer_authorization_and_restarts_idle_clock() {
        let payload = super::super::ipc::DaemonRequestPayload::AddMarkdownBatch {
            corpus: "wiki".into(),
            items: Vec::new(),
        };
        assert_eq!(idle_clock_for(&payload), IdleClock::Restart);
        assert!(authorize_peer(Some(501), Some(501), &payload).is_none());
        for uid in [None, Some(999)] {
            let response = authorize_peer(uid, Some(501), &payload).expect("unauthorized");
            let DaemonResponse::Err { kind, message } = response else {
                panic!("unauthorized batch succeeded");
            };
            assert_eq!(kind, super::super::ipc::ErrorKind::InvalidParams);
            assert!(message.contains("mutating"), "{message}");
        }
    }
}
