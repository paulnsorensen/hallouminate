//! Daemon lifecycle client operations backing `daemon stop|restart|status`.
//!
//! These reuse the existing owner-only control socket as the channel — no
//! pidfile, no PID discovery. `stop` sends the IPC `Shutdown` request and
//! polls until the socket disappears; `status` probes liveness with `Ping`;
//! `restart` stops a running daemon (if any) then re-spawns via
//! `ensure_daemon_running`.

use std::path::Path;
use std::time::Duration;

use super::bootstrap::ensure_daemon_running;
use super::client::{connect_at, daemon_busy};
use super::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, StatusReport};
use super::oplog::{ClientCall, Outcome};
use super::server::lock_path_for;
#[cfg(unix)]
use super::server::{InstanceLock, acquire_single_instance};
use super::socket::daemon_socket_path;
use super::transport::LocalStream;

const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(50);
/// Bound on the `Status` round trip `status` uses — an accepted-but-silent
/// socket must report `NotRunning`, not hang the CLI.
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of `daemon status`: a reachable daemon answers with its full
/// [`StatusReport`]; anything unreachable is `NotRunning`.
#[derive(Debug, Clone)]
pub enum DaemonStatus {
    Running(StatusReport),
    NotRunning,
}

/// Query the daemon's self-status over the control socket. Transport
/// failures (no socket, stale socket with no listener, silent or timed-out
/// peer) map to `NotRunning`; a daemon that answers but returns an error or
/// an unparseable payload is a real fault and surfaces as `Err` — it IS
/// running, so reporting `NotRunning` would be a lie. A busy Windows pipe
/// also surfaces as `Err` for the same reason.
pub async fn status() -> anyhow::Result<DaemonStatus> {
    let socket = daemon_socket_path()?;
    status_at(&socket).await
}

/// [`status`] that records its daemon call on `call`.
///
/// # Errors
///
/// Returns the same errors as [`status`].
pub async fn status_logged(call: &mut ClientCall) -> anyhow::Result<DaemonStatus> {
    let socket = daemon_socket_path()?;
    status_with(&socket, Some(call)).await
}

async fn status_at(socket: &Path) -> anyhow::Result<DaemonStatus> {
    status_with(socket, None).await
}

pub(super) async fn status_with(
    socket: &Path,
    call: Option<&mut ClientCall>,
) -> anyhow::Result<DaemonStatus> {
    let client = match connect_at(socket).await {
        Ok(client) => client,
        Err(error) if daemon_busy(&error) => {
            if let Some(call) = call {
                call.unanswered(Outcome::Retryable);
            }
            return Err(error);
        }
        Err(_error) => {
            if let Some(call) = call {
                call.unanswered(Outcome::Unavailable);
            }
            return Ok(DaemonStatus::NotRunning);
        }
    };
    let req = DaemonRequest::new(
        std::env::current_dir().unwrap_or_default(),
        DaemonRequestPayload::Status,
    );
    let response = match call {
        Some(call) => {
            call.ready();
            client
                .call_raw_with_timeout_quiet_logged(req, STATUS_TIMEOUT, call)
                .await
        }
        None => {
            client
                .call_raw_with_timeout_quiet(req, STATUS_TIMEOUT)
                .await
        }
    };
    match response {
        Ok(DaemonResponse::Ok { result }) => {
            let report: StatusReport = serde_json::from_value(result)
                .map_err(|e| anyhow::anyhow!("daemon returned unexpected status payload: {e}"))?;
            Ok(DaemonStatus::Running(report))
        }
        Ok(DaemonResponse::Err { kind, message }) => {
            anyhow::bail!("daemon status request failed ({kind:?}): {message}")
        }
        Err(error) if daemon_busy(&error) => Err(error),
        Err(_) => Ok(DaemonStatus::NotRunning),
    }
}

/// Requests shutdown and waits for the daemon to release its endpoint.
///
/// Stopping an already-stopped daemon succeeds. Shutdown does not require a
/// repository configuration.
///
/// # Errors
///
/// Returns an error if the daemon does not stop before the deadline, or if
/// the Windows endpoint or single-instance lock cannot be checked.
pub async fn stop() -> anyhow::Result<()> {
    let socket = daemon_socket_path()?;
    stop_at(&socket).await
}

/// [`stop`] that records its daemon call on `call`.
///
/// # Errors
///
/// Returns the same errors as [`stop`].
pub async fn stop_logged(call: &mut ClientCall) -> anyhow::Result<()> {
    let socket = daemon_socket_path()?;
    stop_with(&socket, Some(call)).await
}

pub(super) async fn stop_at(socket: &Path) -> anyhow::Result<()> {
    stop_with(socket, None).await
}

async fn stop_with(socket: &Path, call: Option<&mut ClientCall>) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + STOP_TIMEOUT;
    #[cfg(unix)]
    let Ok(client) = connect_at(socket).await else {
        if let Some(call) = call {
            call.unanswered(Outcome::Unavailable);
        }
        return wait_for_lock_release(socket, deadline).await;
    };
    #[cfg(windows)]
    let Some(client) = connect_for_stop(socket, deadline).await? else {
        if let Some(call) = call {
            call.unanswered(Outcome::Unavailable);
        }
        return wait_for_lock_release(socket, deadline).await;
    };
    #[cfg(unix)]
    let timeout = STOP_TIMEOUT;
    #[cfg(windows)]
    let timeout = deadline.saturating_duration_since(std::time::Instant::now());
    let req = DaemonRequest::new(
        std::env::current_dir().unwrap_or_default(),
        DaemonRequestPayload::Shutdown,
    );
    let _ = match call {
        Some(call) => {
            call.ready();
            client
                .call_raw_with_timeout_quiet_logged(req, timeout, call)
                .await
        }
        None => client.call_raw_with_timeout_quiet(req, timeout).await,
    };

    loop {
        #[cfg(unix)]
        let stopped = !socket.exists() || LocalStream::connect(socket).await.is_err();
        #[cfg(windows)]
        let stopped = {
            use anyhow::Context as _;
            daemon_lock_released(socket)
                .with_context(|| format!("check daemon lock {}", lock_path_for(socket).display()))?
        };
        if stopped {
            return wait_for_lock_release(socket, deadline).await;
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "daemon did not stop within {}s (endpoint {})",
                STOP_TIMEOUT.as_secs(),
                socket.display(),
            );
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Connects for `stop`, waiting out a busy pipe until `deadline`.
///
/// `Ok(None)` means the endpoint is gone. Access and account errors fail at once.
#[cfg(windows)]
async fn connect_for_stop(
    socket: &Path,
    deadline: std::time::Instant,
) -> anyhow::Result<Option<super::client::DaemonClient>> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let error = match super::client::connect_at_until(
        socket,
        tokio::time::Instant::now() + remaining,
    )
    .await
    {
        Ok(client) => return Ok(Some(client)),
        Err(error) => error,
    };
    let Some(cause) = error.downcast_ref::<std::io::Error>() else {
        return Err(error);
    };
    if cause.kind() == std::io::ErrorKind::NotFound {
        return Ok(None);
    }
    if super::transport::is_pipe_busy(cause) {
        anyhow::bail!(
            "daemon did not stop within {}s (endpoint {})",
            STOP_TIMEOUT.as_secs(),
            socket.display(),
        );
    }
    Err(error)
}

#[cfg(windows)]
fn daemon_lock_released(socket: &Path) -> std::io::Result<bool> {
    use std::fs::{OpenOptions, TryLockError};

    // The pipe can stop accepting clients before the daemon releases its lock.
    let path = lock_path_for(socket);
    let file = match OpenOptions::new().read(true).write(true).open(path) {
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

/// Wait until the startup lock next to `socket` is free, or until a
/// replacement daemon serves on `socket`. The old daemon drops the socket
/// before it drops the lock, and a daemon that starts while the lock is held
/// exits quietly.
async fn wait_for_lock_release(socket: &Path, deadline: std::time::Instant) -> anyhow::Result<()> {
    let lock_path = lock_path_for(socket);
    loop {
        #[cfg(unix)]
        let released = !lock_path.exists()
            || match acquire_single_instance(&lock_path)? {
                InstanceLock::Acquired(lock) => {
                    drop(lock);
                    true
                }
                InstanceLock::HeldByAnother => false,
            };
        #[cfg(windows)]
        let released = {
            use anyhow::Context as _;
            daemon_lock_released(socket)
                .with_context(|| format!("check daemon lock {}", lock_path.display()))?
        };
        if released || LocalStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "daemon did not stop within {}s (lock {} still held)",
                STOP_TIMEOUT.as_secs(),
                lock_path.display(),
            );
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Stop the running daemon (if any), then spawn a fresh one and wait for it
/// to become reachable.
pub async fn restart() -> anyhow::Result<()> {
    restart_with(ensure_daemon_running).await
}

/// [`restart`] that records its daemon calls on `call`. The row outcome is
/// the restart result: when no daemon ran, it is the outcome of the start.
///
/// # Errors
///
/// Returns the same errors as [`restart`].
pub async fn restart_logged(call: &mut ClientCall) -> anyhow::Result<()> {
    let socket = daemon_socket_path()?;
    restart_at(&socket, Some(call), ensure_daemon_running).await
}

/// `restart` with an injectable respawn step — the test seam behind
/// [`restart`]. Production calls `restart` (respawn = `ensure_daemon_running`).
///
/// The integration suite sets `HALLOUMINATE_SOCKET`, which makes the
/// production `ensure_daemon_running` a deliberate no-op (the explicit-socket
/// convention hands lifecycle to the caller). A test calling `restart()`
/// directly would therefore stop the daemon and never bring it back, asserting
/// nothing about the stop→respawn→reachable sequence. Injecting an in-process
/// `serve` as the respawn lets the suite drive that full sequence against a
/// controllable socket and assert the daemon is genuinely reachable afterward.
#[doc(hidden)]
pub async fn restart_with<F, Fut>(respawn: F) -> anyhow::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let socket = daemon_socket_path()?;
    restart_at(&socket, None, respawn).await
}

async fn restart_at<F, Fut>(
    socket: &Path,
    mut call: Option<&mut ClientCall>,
    respawn: F,
) -> anyhow::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    stop_with(socket, call.as_deref_mut()).await?;
    let result = respawn().await;
    if let Some(call) = call {
        match &result {
            Ok(()) => call.settle(Outcome::Ok),
            Err(_) => call.settle(Outcome::Unavailable),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::ipc::{DebtLevel, TripState, WatcherCounters};
    use super::super::oplog::{Client, OpLog, OperationRecord, RecordKind};
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    async fn restart_row_outcome(respawn: anyhow::Result<()>) -> OperationRecord {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let log_dir = dir.path().join("log");
        let oplog = OpLog::in_dir(&log_dir, &hallouminate_config::LoggingConfig::default());
        let mut call = ClientCall::start(&oplog, Client::Cli, "restart", "shutdown", None);
        let _ = restart_at(&socket, Some(&mut call), || async move { respawn }).await;
        call.finish(Outcome::Ok);
        let mut rows = Vec::new();
        for entry in std::fs::read_dir(&log_dir).expect("log dir") {
            let path = entry.expect("log dir entry").path();
            for line in std::fs::read_to_string(&path).expect("segment").lines() {
                rows.push(serde_json::from_str::<OperationRecord>(line).expect("row json"));
            }
        }
        let [row] = <[OperationRecord; 1]>::try_from(rows).expect("one restart row");
        let RecordKind::ClientCall(fields) = &row.kind else {
            panic!("restart row must be a client_call row: {row:?}");
        };
        assert_eq!(fields.daemon_round_trip_ms, None, "{row:?}");
        row
    }

    #[tokio::test]
    async fn restart_without_running_daemon_records_start_outcome() {
        let started = restart_row_outcome(Ok(())).await;
        assert_eq!(started.outcome, Outcome::Ok, "{started:?}");
        let failed = restart_row_outcome(Err(anyhow::anyhow!("no start"))).await;
        assert_eq!(failed.outcome, Outcome::Unavailable, "{failed:?}");
    }

    #[tokio::test]
    async fn status_reports_running_for_live_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read request");
                if line.is_empty() {
                    continue;
                }
                let response = DaemonResponse::ok(&StatusReport {
                    per_task: Vec::new(),
                    debt: DebtLevel::Ok,
                    defer_count: 0,
                    watcher: WatcherCounters::default(),
                    trips: TripState::None,
                    degraded_watch_roots: 0,
                });
                let mut response = serde_json::to_string(&response).expect("serialize response");
                response.push('\n');
                write_half
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                break;
            }
        });

        let status = status_at(&socket).await.expect("status");

        match status {
            DaemonStatus::Running(report) => assert_eq!(report.defer_count, 0),
            DaemonStatus::NotRunning => panic!("live socket must report Running"),
        }
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn status_of_a_daemon_that_hangs_up_is_not_running_without_warnings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            drop(stream);
        });
        let (capture, _guard) = crate::test_support::EventCapture::install();

        let status = status_at(&socket).await.expect("status");
        server.await.expect("server task");

        match status {
            DaemonStatus::NotRunning => {}
            DaemonStatus::Running(_) => panic!("a hung-up peer must report NotRunning"),
        }
        for target in ["hallouminate::client", "hallouminate::daemon"] {
            for event in capture.events_for(target) {
                assert!(event.level > tracing::Level::INFO, "{event:?}");
            }
        }
    }

    #[tokio::test]
    async fn status_without_a_socket_is_not_running_without_warnings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (capture, _guard) = crate::test_support::EventCapture::install();

        let status = status_at(&dir.path().join("none.sock"))
            .await
            .expect("status");

        match status {
            DaemonStatus::NotRunning => {}
            DaemonStatus::Running(_) => panic!("a missing socket must report NotRunning"),
        }
        for target in ["hallouminate::client", "hallouminate::daemon"] {
            assert!(capture.events_for(target).is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_shuts_down_live_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let socket_for_server = socket.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read request");
                if line.is_empty() {
                    continue;
                }
                let request: DaemonRequest =
                    serde_json::from_str(line.trim_end()).expect("deserialize shutdown request");
                match request.payload {
                    DaemonRequestPayload::Shutdown => {}
                    other => panic!("expected Shutdown, got {other:?}"),
                }
                let response = DaemonResponse::ok(&"stopping");
                let mut response = serde_json::to_string(&response).expect("serialize response");
                response.push('\n');
                write_half
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                drop(write_half);
                drop(listener);
                std::fs::remove_file(&socket_for_server).expect("remove socket");
                break;
            }
        });

        stop_at(&socket).await.expect("stop");

        assert!(!socket.exists(), "socket must be removed");
        server.await.expect("server task");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_waits_for_the_startup_lock_to_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let InstanceLock::Acquired(lock) =
            acquire_single_instance(&lock_path_for(&socket)).expect("daemon lock")
        else {
            panic!("first daemon must acquire the lock");
        };
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released_by_server = released.clone();
        let socket_for_server = socket.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read request");
                if line.is_empty() {
                    continue;
                }
                let mut response =
                    serde_json::to_string(&DaemonResponse::ok(&"stopping")).expect("serialize");
                response.push('\n');
                write_half
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                drop(write_half);
                drop(listener);
                std::fs::remove_file(&socket_for_server).expect("remove socket");
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            released_by_server.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(lock);
        });

        stop_at(&socket).await.expect("stop");

        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "stop must not return while the old daemon holds the startup lock"
        );
        server.await.expect("server task");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stop_retries_busy_pipe_until_deadline() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        std::fs::write(&socket, "ab".repeat(32)).expect("write endpoint marker");
        let name = crate::transport::pipe_name(&socket).expect("pipe name");
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&name)
            .expect("create single-instance pipe");
        let held = ClientOptions::new().open(&name).expect("occupy pipe");
        server.connect().await.expect("accept occupying client");

        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(30), stop_at(&socket))
            .await
            .expect("stop_at must finish");
        let elapsed = started.elapsed();

        let error = outcome.expect_err("a permanently busy pipe must time out");
        assert!(
            error.to_string().contains("daemon did not stop within"),
            "unexpected error: {error:#}"
        );
        assert!(
            elapsed >= STOP_TIMEOUT,
            "stop_at gave up after {elapsed:?}, before the deadline"
        );
        drop(held);
        drop(server);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn status_reports_busy_pipe_as_error_not_stopped() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        std::fs::write(&socket, "ef".repeat(32)).expect("write endpoint marker");
        let name = crate::transport::pipe_name(&socket).expect("pipe name");
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&name)
            .expect("create single-instance pipe");
        let held = ClientOptions::new().open(&name).expect("occupy pipe");
        server.connect().await.expect("accept occupying client");

        let error = status_at(&socket)
            .await
            .expect_err("a busy daemon is running, so status must not report NotRunning");
        assert!(daemon_busy(&error), "unexpected error: {error:#}");
        drop(held);
        drop(server);
    }
}
