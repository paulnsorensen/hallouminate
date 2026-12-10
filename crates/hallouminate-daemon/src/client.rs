//! Daemon RPC client.
//!
//! `DaemonClient::connect` resolves the socket path from
//! `daemon_socket_path()` (test-overridable via `HALLOUMINATE_SOCKET`) and
//! returns a clear `daemon unavailable` error when the socket is missing or
//! unreachable. Callers that fall back to a non-daemon path do so
//! explicitly; the client never auto-starts a daemon.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::transport::LocalStream;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use tokio::io::AsyncWriteExt;

use super::bootstrap::ensure_daemon_running;
use super::failure_log::escape_controls;
use super::framing::{MAX_IPC_LINE_BYTES, ipc_lines};
use super::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, ErrorKind};
use super::oplog::{Answer, ClientCall, Outcome, Reason};
use super::socket::{SocketSource, checked_socket_path, daemon_socket_path};

/// Client handle: just remembers which socket path to dial. Stateless
/// otherwise — every `call` opens a fresh connection.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket: PathBuf,
}

/// Connect to the daemon. Returns `Err` with a clear "daemon unavailable"
/// message when the socket is missing, unreadable, or the connect fails.
/// A live Windows daemon with every pipe instance in use returns a retryable
/// busy error instead.
pub async fn daemon_client() -> anyhow::Result<DaemonClient> {
    let socket = daemon_socket_path()?;
    connect_at(&socket).await.map_err(|error| {
        if daemon_busy(&error) {
            return error;
        }
        daemon_client_unavailable(socket.display())
    })
}

/// Connect to the daemon at an explicit socket path when set, otherwise
/// resolve via `daemon_socket_path()` (which honors `HALLOUMINATE_SOCKET`).
/// One canonical entry point for CLI / MCP callers so the `--socket` flag
/// path and the env-var / default path go through the same client builder.
pub async fn client_for(socket: Option<&Path>) -> anyhow::Result<DaemonClient> {
    client_for_with(socket, ensure_daemon_running).await
}

/// `client_for` with an injectable respawn step — the test seam behind it,
/// mirroring [`super::lifecycle::restart_with`]. Production passes
/// `ensure_daemon_running` (which no-ops under `HALLOUMINATE_SOCKET`). Only the
/// default path (`None`) self-heals: on connection failure it runs `respawn`
/// once and retries the same socket. Explicit-socket callers (`Some(path)`)
/// never spawn.
pub async fn client_for_with<F, Fut>(
    socket: Option<&Path>,
    respawn: F,
) -> anyhow::Result<DaemonClient>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    match socket {
        Some(path) => {
            checked_socket_path(path.to_path_buf(), SocketSource::ExplicitFlag)?;
            let connected = connect_at(path).await;
            if let Err(error) = &connected {
                warn_socket_failure(None, path, error, "daemon unreachable");
            }
            connected
        }
        None => {
            let socket = daemon_socket_path()?;
            connect_or_spawn(&socket, respawn).await
        }
    }
}

/// Connect to `socket`; on failure run `respawn` once and retry the same
/// socket. A busy daemon is alive, so it returns the retryable busy error
/// without a respawn.
async fn connect_or_spawn<F, Fut>(socket: &Path, respawn: F) -> anyhow::Result<DaemonClient>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let error = match connect_at(socket).await {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    if daemon_busy(&error) {
        return Err(error);
    }
    tracing::info!(
        target: "hallouminate::client",
        socket = %escape_controls(&socket.to_string_lossy()),
        error = %escape_controls(&format!("{error:#}")),
        "daemon unreachable; spawning one",
    );
    if let Err(error) = respawn().await {
        warn_socket_failure(None, socket, &error, "daemon spawn failed");
        let message = format!(
            "daemon unavailable at {}: auto-spawn failed: {error:#} \
             (retry after a daemon starts, or start it with `hallouminate daemon`)",
            socket.display()
        );
        return Err(anyhow::Error::new(DaemonRpcError::retryable(message)));
    }
    let connected = connect_at(socket).await;
    if let Err(error) = &connected {
        warn_socket_failure(None, socket, error, "daemon unreachable after spawn");
    }
    connected
}

/// Wrap an arbitrary error as a "daemon unavailable" `anyhow::Error` whose
/// message mirrors `connect_at`'s shape — for callers that need to surface
/// the daemon-down hint from a path that already produced its own error.
/// Kept as a small helper rather than open-coded so the documented hint
/// ("start it with `hallouminate daemon`") never drifts between call sites.
pub fn daemon_client_unavailable(reason: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("daemon unavailable: {reason} (start it with `hallouminate daemon`)")
}

/// Dials one explicit socket path and confirms that a daemon accepts the
/// connection. Every discovery entry point resolves its path first, then
/// connects through this function.
pub async fn connect_at(socket: &Path) -> anyhow::Result<DaemonClient> {
    // Probe the socket with a quick connect to confirm a daemon is alive,
    // surfacing the failure here instead of inside the first `call`.
    probed(socket, LocalStream::connect(socket).await)
}

/// [`connect_at`] that retries a busy Windows pipe until `deadline`.
#[cfg(windows)]
pub(super) async fn connect_at_until(
    socket: &Path,
    deadline: tokio::time::Instant,
) -> anyhow::Result<DaemonClient> {
    probed(socket, LocalStream::connect_until(socket, deadline).await)
}

fn probed(socket: &Path, probe: std::io::Result<LocalStream>) -> anyhow::Result<DaemonClient> {
    if let Err(error) = probe {
        if is_busy_pipe(&error) {
            return Err(busy_failure(socket, error));
        }
        return Err(anyhow::Error::new(error).context(format!(
            "daemon unavailable: cannot connect to {} \
             (start it with `hallouminate daemon`)",
            socket.display()
        )));
    }
    Ok(DaemonClient {
        socket: socket.to_path_buf(),
    })
}

/// Types a failed connect: a busy Windows pipe means a live daemon with no
/// free instance, so the caller can retry; any other failure means no daemon.
fn connect_failure(socket: &Path, error: std::io::Error) -> anyhow::Error {
    if is_busy_pipe(&error) {
        return busy_failure(socket, error);
    }
    daemon_client_unavailable(format!("connect to {} failed: {error}", socket.display()))
}

/// Wraps a busy-pipe error in a retryable [`DaemonRpcError`].
///
/// The I/O error stays the source, so callers can still match its OS code.
fn busy_failure(socket: &Path, error: std::io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(DaemonRpcError::retryable(format!(
        "daemon at {} is busy; every pipe instance is in use — retry",
        socket.display(),
    )))
}

/// Reports whether a connect error came from a live daemon whose pipe
/// instances are all in use.
pub(super) fn daemon_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(is_busy_pipe)
}

#[cfg(windows)]
fn is_busy_pipe(error: &std::io::Error) -> bool {
    super::transport::is_pipe_busy(error)
}

#[cfg(not(windows))]
fn is_busy_pipe(_error: &std::io::Error) -> bool {
    false
}

impl DaemonClient {
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Send one request, parse one response. The daemon protocol is
    /// one-shot per connection, so each call opens a new socket. A
    /// transport failure logs one WARN event; callers that tolerate an
    /// absent daemon use [`Self::call_raw_quiet`] instead.
    pub async fn call_raw(&self, req: DaemonRequest) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        let (response, _answer) = self.call_raw_inner(req, FailureLog::Warn(op)).await?;
        Ok(response)
    }

    /// [`Self::call_raw`] without the failure log, for probes whose callers
    /// treat an unreachable daemon as a normal answer.
    pub(crate) async fn call_raw_quiet(
        &self,
        req: DaemonRequest,
    ) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        let (response, _answer) = self.call_raw_inner(req, FailureLog::Quiet(op)).await?;
        Ok(response)
    }

    async fn call_raw_inner(
        &self,
        req: DaemonRequest,
        failure_log: FailureLog,
    ) -> anyhow::Result<(DaemonResponse, Answer)> {
        let Reply { line, round_trip } = self
            .read_reply(req)
            .await
            .inspect_err(|error| self.log_call_failure(failure_log, error))?;
        let response = serde_json::from_str(&line).map_err(|error| {
            log_decode_failure(failure_log, &error, "invalid daemon response");
            daemon_client_unavailable("invalid daemon response")
        })?;
        let response_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
        Ok((
            response,
            Answer {
                round_trip,
                response_bytes,
            },
        ))
    }

    /// Sends `req` and reads the reply line. The round trip covers the
    /// socket exchange only, not the request encode or the reply decode.
    async fn read_reply(&self, req: DaemonRequest) -> anyhow::Result<Reply> {
        let mut text = serde_json::to_string(&req)
            .map_err(|e| DaemonRpcError::internal(format!("encode daemon request: {e}")))?;
        text.push('\n');
        if let DaemonRequestPayload::AddMarkdownBatch { .. } = &req.payload
            && text.len() > MAX_IPC_LINE_BYTES
        {
            return Err(DaemonRpcError::invalid_params(
                "serialized markdown batch exceeds the 4 MiB IPC frame limit",
            )
            .into());
        }
        // Wrap mid-call I/O errors with the same `daemon unavailable` hint
        // the initial connect uses. Without this, a daemon that dies after
        // the connect succeeds (write fails, read returns EOF, response
        // truncates) surfaces as a bare I/O / JSON error and MCP/CLI
        // callers lose the actionable "start it with `hallouminate daemon`"
        // recovery suffix.
        let start = Instant::now();
        let mut stream = LocalStream::connect(&self.socket)
            .await
            .map_err(|e| connect_failure(&self.socket, e))?;
        stream.write_all(text.as_bytes()).await.map_err(|e| {
            daemon_client_unavailable(format!("write to {} failed: {e}", self.socket.display()))
        })?;
        stream.flush().await.map_err(|e| {
            daemon_client_unavailable(format!("flush {} failed: {e}", self.socket.display()))
        })?;
        let (read_half, _) = stream.into_split();
        let mut lines = ipc_lines(read_half);
        let Some(line) = lines.next().await else {
            return Err(daemon_client_unavailable(format!(
                "daemon at {} closed the connection before responding",
                self.socket.display(),
            )));
        };
        let line = line.map_err(|e| {
            daemon_client_unavailable(format!("read from {} failed: {e}", self.socket.display()))
        })?;
        Ok(Reply {
            line,
            round_trip: start.elapsed(),
        })
    }

    /// Logs one WARN event for a failed call. A local `InvalidParams`
    /// rejection is the caller's mistake, not a daemon failure.
    fn log_call_failure(&self, failure_log: FailureLog, error: &anyhow::Error) {
        let FailureLog::Warn(op) = failure_log else {
            return;
        };
        if let Some(rpc) = error.downcast_ref::<DaemonRpcError>()
            && rpc.kind == ErrorKind::InvalidParams
        {
            return;
        }
        warn_socket_failure(Some(op), &self.socket, error, "daemon call failed");
    }

    /// [`call_raw`] with a bounded round-trip deadline. `call_raw` itself
    /// has no timeout — a daemon that accepts the connection but never
    /// writes/reads would otherwise hang the caller forever. Lifecycle
    /// commands (`stop`, `status`) that must never wait indefinitely for an
    /// accepted-but-silent socket use [`Self::call_raw_with_timeout_quiet`].
    ///
    /// Deadline expiry is typed [`DaemonRpcError`] with
    /// [`ErrorKind::Retryable`] (#216): the daemon accepted the connection,
    /// so it is likely busy rather than down, and the caller can retry.
    /// Batch deadlines leave completion uncertain; callers must inspect files before retrying.
    /// Transport failures inside `call_raw` (connect/write/read/EOF) keep
    /// the untyped "daemon unavailable" shape with its restart hint —
    /// retrying against a dead daemon cannot succeed. Any failure logs one
    /// WARN event.
    pub async fn call_raw_with_timeout(
        &self,
        req: DaemonRequest,
        timeout: Duration,
    ) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        let TimedCall { result, .. } = self
            .call_raw_with_timeout_inner(req, timeout, FailureLog::Warn(op))
            .await;
        result
    }

    /// [`Self::call_raw_with_timeout`] without the failure log, for
    /// lifecycle commands that treat an unreachable daemon as a normal answer.
    pub(crate) async fn call_raw_with_timeout_quiet(
        &self,
        req: DaemonRequest,
        timeout: Duration,
    ) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        let TimedCall { result, .. } = self
            .call_raw_with_timeout_inner(req, timeout, FailureLog::Quiet(op))
            .await;
        result
    }

    /// [`DaemonClient::call_raw_with_timeout`] that sends the request id of
    /// `call` and records the outcome and the answer on `call`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`DaemonClient::call_raw_with_timeout`].
    pub async fn call_raw_with_timeout_logged(
        &self,
        req: DaemonRequest,
        timeout: Duration,
        call: &mut ClientCall,
    ) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        self.timeout_recorded(req, timeout, call, FailureLog::Warn(op))
            .await
    }

    /// [`Self::call_raw_with_timeout_logged`] without the failure log, for
    /// lifecycle commands that treat an unreachable daemon as a normal answer.
    pub(crate) async fn call_raw_with_timeout_quiet_logged(
        &self,
        req: DaemonRequest,
        timeout: Duration,
        call: &mut ClientCall,
    ) -> anyhow::Result<DaemonResponse> {
        let op = req.payload.op_name();
        self.timeout_recorded(req, timeout, call, FailureLog::Quiet(op))
            .await
    }

    async fn timeout_recorded(
        &self,
        req: DaemonRequest,
        timeout: Duration,
        call: &mut ClientCall,
        failure_log: FailureLog,
    ) -> anyhow::Result<DaemonResponse> {
        let req = req.with_request_id(call.request_id().clone());
        let TimedCall {
            result,
            outcome,
            answer,
        } = self
            .call_raw_with_timeout_inner(req, timeout, failure_log)
            .await;
        call.record(outcome, answer);
        result
    }

    async fn call_raw_with_timeout_inner(
        &self,
        req: DaemonRequest,
        timeout: Duration,
        failure_log: FailureLog,
    ) -> TimedCall {
        let mut timeout_hint = "the daemon may be busy — retry";
        if let DaemonRequestPayload::AddMarkdownBatch { .. } = &req.payload {
            timeout_hint = "batch completion is uncertain; inspect files before retrying. No automatic retry or rollback occurred";
        }
        match tokio::time::timeout(timeout, self.call_raw_inner(req, failure_log)).await {
            Ok(Ok((response, answer))) => {
                let outcome = match &response {
                    DaemonResponse::Ok { .. } => Outcome::Ok,
                    DaemonResponse::Err { kind, .. } => kind_outcome(*kind),
                };
                TimedCall {
                    result: Ok(response),
                    outcome,
                    answer: Some(answer),
                }
            }
            Ok(Err(error)) => {
                let outcome = match error.downcast_ref::<DaemonRpcError>() {
                    Some(rpc) => kind_outcome(rpc.kind),
                    None => Outcome::Unavailable,
                };
                TimedCall {
                    result: Err(error),
                    outcome,
                    answer: None,
                }
            }
            Err(_elapsed) => {
                let error = DaemonRpcError::retryable(format!(
                    "no response from {} within {}s; {timeout_hint}",
                    self.socket.display(),
                    timeout.as_secs(),
                ))
                .into();
                self.log_call_failure(failure_log, &error);
                TimedCall {
                    result: Err(error),
                    outcome: Outcome::Cancelled(Reason::Timeout),
                    answer: None,
                }
            }
        }
    }

    /// Convenience wrapper: send a request and decode the `Ok` payload as
    /// `T`. Daemon-side `Err` variants surface as `anyhow::Error` with the
    /// daemon's message preserved. Bounded by [`timeout_for`]'s per-class
    /// deadline — `call_raw` itself never times out, so an unbounded `call`
    /// would hang the caller forever on a wedged daemon (issue #216).
    pub async fn call<T: DeserializeOwned>(&self, req: DaemonRequest) -> anyhow::Result<T> {
        let op = req.payload.op_name();
        let timeout = timeout_for(&req.payload);
        decode_response(op, self.call_raw_with_timeout(req, timeout).await?)
    }

    /// [`DaemonClient::call`] that sends the request id of `call` and records
    /// the outcome and the answer on `call`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`DaemonClient::call`].
    pub async fn call_logged<T: DeserializeOwned>(
        &self,
        req: DaemonRequest,
        call: &mut ClientCall,
    ) -> anyhow::Result<T> {
        let op = req.payload.op_name();
        let timeout = timeout_for(&req.payload);
        decode_response(
            op,
            self.call_raw_with_timeout_logged(req, timeout, call)
                .await?,
        )
    }
}

struct TimedCall {
    result: anyhow::Result<DaemonResponse>,
    outcome: Outcome,
    answer: Option<Answer>,
}

struct Reply {
    line: String,
    round_trip: Duration,
}

fn kind_outcome(kind: ErrorKind) -> Outcome {
    match kind {
        ErrorKind::InvalidParams => Outcome::InvalidParams,
        ErrorKind::Internal => Outcome::Internal,
        ErrorKind::Retryable => Outcome::Retryable,
    }
}

fn decode_response<T: DeserializeOwned>(
    op: &'static str,
    response: DaemonResponse,
) -> anyhow::Result<T> {
    match response {
        DaemonResponse::Ok { result } => serde_json::from_value(result).map_err(|error| {
            log_decode_failure(
                FailureLog::Warn(op),
                &error,
                "daemon returned an unexpected payload",
            );
            anyhow::anyhow!("daemon returned unexpected payload")
        }),
        DaemonResponse::Err { kind, message } => {
            tracing::debug!(
                target: "hallouminate::client",
                op,
                kind = ?kind,
                "daemon returned an error",
            );
            match kind {
                ErrorKind::InvalidParams => Err(DaemonRpcError::invalid_params(message).into()),
                ErrorKind::Internal => Err(DaemonRpcError::internal(message).into()),
                ErrorKind::Retryable => Err(DaemonRpcError::retryable(message).into()),
            }
        }
    }
}

/// Whether a failed client call logs at WARN or stays quiet for the caller.
#[derive(Clone, Copy)]
enum FailureLog {
    Warn(&'static str),
    Quiet(&'static str),
}

fn warn_socket_failure(
    op: Option<&'static str>,
    socket: &Path,
    error: &anyhow::Error,
    message: &'static str,
) {
    tracing::warn!(
        target: "hallouminate::client",
        op,
        socket = %escape_controls(&socket.to_string_lossy()),
        error = %escape_controls(&format!("{error:#}")),
        "{message}",
    );
}

fn log_decode_failure(failure_log: FailureLog, error: &serde_json::Error, message: &'static str) {
    match failure_log {
        FailureLog::Warn(op) => tracing::warn!(
            target: "hallouminate::client",
            op,
            category = ?error.classify(),
            line = error.line(),
            column = error.column(),
            "{message}",
        ),
        FailureLog::Quiet(op) => tracing::debug!(
            target: "hallouminate::client",
            op,
            category = ?error.classify(),
            line = error.line(),
            column = error.column(),
            "{message}",
        ),
    }
}

/// Per-request-class RPC deadline for [`DaemonClient::call`]. Reads
/// (listings, single-file markdown ops, corpus stats) are cheap lookups;
/// `ground` embeds the query and searches, so it gets more room; `index`
/// rebuilds a corpus and mutating writes (`add_markdown`, `delete_markdown`)
/// are long-running (many batches of disk I/O plus embedding work), so both
/// get the longest class. `Ping` and `Shutdown` aren't routed through
/// `call` in practice (lifecycle.rs calls `call_raw_with_timeout` directly
/// with its own short deadlines) but are classified for match exhaustiveness.
fn timeout_for(payload: &DaemonRequestPayload) -> Duration {
    match payload {
        DaemonRequestPayload::Ground(_) => Duration::from_secs(120),
        DaemonRequestPayload::Index(_)
        | DaemonRequestPayload::AddMarkdown(_)
        | DaemonRequestPayload::AddMarkdownBatch { .. }
        | DaemonRequestPayload::DeleteMarkdown(_) => Duration::from_secs(15 * 60),
        DaemonRequestPayload::Ping
        | DaemonRequestPayload::ListCorpora
        | DaemonRequestPayload::ListFiles(_)
        | DaemonRequestPayload::ListTree(_)
        | DaemonRequestPayload::ReadMarkdown(_)
        | DaemonRequestPayload::Backlinks(_)
        | DaemonRequestPayload::CorpusStats { .. }
        | DaemonRequestPayload::Status
        | DaemonRequestPayload::Shutdown => Duration::from_secs(60),
    }
}

/// Typed daemon error so MCP/CLI consumers can downcast and decide how to
/// surface the message (JSON-RPC error code, exit status, etc.).
#[derive(Debug)]
pub struct DaemonRpcError {
    pub kind: ErrorKind,
    pub message: String,
}

impl DaemonRpcError {
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::InvalidParams,
            message: msg.into(),
        }
    }
    pub fn retryable(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Retryable,
            message: msg.into(),
        }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Internal,
            message: msg.into(),
        }
    }
}

impl std::fmt::Display for DaemonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DaemonRpcError {}

#[cfg(test)]
mod tests {
    use super::super::ipc::{
        AddMarkdownRequest, BacklinksRequest, DaemonRequestPayload, DeleteMarkdownRequest,
        GroundRequest, IndexRequest, ListFilesRequest, ListTreeRequest, ReadMarkdownRequest,
    };
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn client_for_with_explicit_socket_never_respawns() {
        // AC #4: an explicit-socket caller (Some(path)) must never spawn a
        // daemon, even on connect failure — `stop`/`status` and test harnesses
        // rely on this so `stop` cannot resurrect what it stopped (ADR-002).
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("never.sock");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let result = client_for_with(Some(&missing), || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await;
        let error = result.expect_err("connect to a missing socket must fail");
        let message = error.to_string();
        assert!(
            message.contains("daemon unavailable: cannot connect to"),
            "got: {message}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "explicit-socket path must never invoke the respawn step",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_socket_overlong_path_reports_flag_before_dial() {
        let capacity = super::super::socket::SUN_PATH_CAPACITY;
        let path = PathBuf::from(format!("/{}", "s".repeat(capacity)));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let error = client_for_with(Some(&path), || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await
        .expect_err("overlong explicit socket path must fail before dialing");
        let source = error.downcast_ref::<std::io::Error>().expect("I/O error");
        assert_eq!(source.kind(), std::io::ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(message.contains("--socket path"), "got: {message}");
        assert!(
            message.contains(&path.display().to_string()),
            "got: {message}"
        );
        assert!(
            message.contains(&format!("at most {} bytes", capacity - 1)),
            "got: {message}"
        );
        assert!(
            message.contains(&format!("{capacity} with the trailing NUL")),
            "got: {message}"
        );
        assert!(
            message.contains("pass a shorter path with --socket"),
            "got: {message}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn explicit_socket_short_live_path_connects_without_respawn() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("daemon.sock");
        let _listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let client = client_for_with(Some(&socket), || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await
        .expect("short explicit socket path must connect");
        assert_eq!(client.socket_path(), socket.as_path());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn client_events(
        capture: &crate::test_support::EventCapture,
        level: tracing::Level,
    ) -> Vec<crate::test_support::CapturedEvent> {
        let mut events = Vec::new();
        for event in capture.events_for("hallouminate::client") {
            if event.level == level {
                events.push(event);
            }
        }
        events
    }

    #[tokio::test]
    async fn unreachable_explicit_socket_logs_one_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("never.sock");
        let (capture, _guard) = crate::test_support::EventCapture::install();
        client_for(Some(&missing))
            .await
            .expect_err("connect to a missing socket must fail");
        let warnings = client_events(&capture, tracing::Level::WARN);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let socket = warnings[0].fields.get("socket").expect("socket field");
        assert_eq!(socket, &missing.display().to_string());
    }

    #[tokio::test]
    async fn failed_spawn_logs_one_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("daemon.sock");
        let (capture, _guard) = crate::test_support::EventCapture::install();
        connect_or_spawn(&socket, || async { anyhow::bail!("spawn refused") })
            .await
            .expect_err("a failed spawn must fail the connect");
        let warnings = client_events(&capture, tracing::Level::WARN);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let error = warnings[0].fields.get("error").expect("error field");
        assert!(error.contains("spawn refused"), "{error}");
    }

    #[tokio::test]
    async fn spawn_from_a_replaced_executable_names_the_socket_and_the_executable() {
        // An upgrade replaces the binary of a long-lived `serve` process, so
        // `current_exe` returns a `... (deleted)` path. When no replacement
        // is usable, the respawn fails with ENOENT. The error that reaches
        // the MCP boundary must name the socket and the executable, and must
        // be retryable.
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("daemon.sock");
        let exe = tmp.path().join("bin").join("hallouminate (deleted)");
        let log_path = tmp.path().join("state").join("daemon-bootstrap.log");
        let result = connect_or_spawn(&socket, || async {
            super::super::bootstrap::spawn_detached_daemon(&exe, &log_path)
        })
        .await;
        let Err(error) = result else {
            panic!("a spawn from a missing executable must fail the connect");
        };
        let Some(rpc) = error.downcast_ref::<DaemonRpcError>() else {
            panic!("spawn failure must carry a typed DaemonRpcError: {error:#}");
        };
        match rpc.kind {
            ErrorKind::Retryable => {}
            ErrorKind::InvalidParams | ErrorKind::Internal => {
                panic!("spawn failure must be retryable: {:?}", rpc.kind)
            }
        }
        let socket = socket.display().to_string();
        let exe = exe.display().to_string();
        assert!(rpc.message.contains(&socket), "{}", rpc.message);
        assert!(rpc.message.contains(&exe), "{}", rpc.message);
        // The OS error number differs by platform: 2 on Unix, 3 on Windows
        // when the parent directory is also missing. The hint proves that the
        // error kind is `NotFound` on each platform.
        assert!(
            rpc.message
                .contains("an upgrade may have replaced this binary"),
            "{}",
            rpc.message
        );
        assert!(rpc.message.contains("os error"), "{}", rpc.message);
        let report = format!("{error:?}");
        assert_eq!(
            report.matches("cannot spawn daemon").count(),
            1,
            "the spawn cause must appear once in the CLI report: {report}"
        );
    }

    async fn hangup_client() -> (tempfile::TempDir, DaemonClient) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("hangup.sock");
        let listener = crate::transport::LocalListener::bind(&sock_path).expect("bind");
        let client = connect_at(&sock_path).await.expect("connect");
        tokio::spawn(async move {
            loop {
                let (stream, _addr) = listener.accept().await.expect("accept");
                drop(stream);
            }
        });
        (tmp, client)
    }

    #[tokio::test]
    async fn transport_failure_logs_one_warning_at_the_public_boundary() {
        let (_tmp, client) = hangup_client().await;
        let (capture, _guard) = crate::test_support::EventCapture::install();
        client
            .call_raw(ping_request())
            .await
            .expect_err("a hung-up peer must fail");
        let warnings = client_events(&capture, tracing::Level::WARN);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[tokio::test]
    async fn quiet_calls_log_no_warning_on_transport_failure() {
        let (_tmp, client) = hangup_client().await;
        let (capture, _guard) = crate::test_support::EventCapture::install();
        client
            .call_raw_quiet(ping_request())
            .await
            .expect_err("a hung-up peer must fail");
        client
            .call_raw_with_timeout_quiet(ping_request(), Duration::from_secs(5))
            .await
            .expect_err("a hung-up peer must fail");
        let warnings = client_events(&capture, tracing::Level::WARN);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn rpc_timeout_logs_one_warning_with_the_op() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("silent.sock");
        let listener = crate::transport::LocalListener::bind(&sock_path).expect("bind");
        tokio::spawn(async move {
            let (_stream, _addr) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });
        let client = connect_at(&sock_path).await.expect("connect");
        let (capture, _guard) = crate::test_support::EventCapture::install();
        client
            .call_raw_with_timeout(
                DaemonRequest::new(PathBuf::from("."), DaemonRequestPayload::Ping),
                Duration::from_millis(100),
            )
            .await
            .expect_err("a silent server must time out");
        let warnings = client_events(&capture, tracing::Level::WARN);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            warnings[0].fields.get("op").map(String::as_str),
            Some("ping")
        );
    }

    async fn read_markdown_reply(reply: String) -> (anyhow::Error, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("read.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _addr) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut request = String::new();
            BufReader::new(read_half)
                .read_line(&mut request)
                .await
                .expect("read request");
            let request: DaemonRequest = serde_json::from_str(&request).expect("decode request");
            assert_eq!(request.payload.op_name(), "read_markdown");
            write_half
                .write_all(reply.as_bytes())
                .await
                .expect("write response");
        });
        let (capture, _guard) = crate::test_support::RenderedLogs::install("hallouminate=debug");
        let client = DaemonClient { socket };
        let error = client
            .call::<super::super::ipc::ReadMarkdownResult>(DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                    corpus: None,
                    path: "example.md".into(),
                }),
            ))
            .await
            .expect_err("reply must fail");
        server.await.expect("reply server");
        (error, capture.rendered())
    }

    #[tokio::test]
    async fn logging_truncated_read_markdown_reply_omits_document_text() {
        let marker = "private-truncated-markdown-5d18";
        let reply = format!(r#"{{"status":"ok","result":{{"content":"{marker}""#);
        let column = reply.len();
        let (error, logs) = read_markdown_reply(reply).await;
        assert!(!logs.contains(marker), "{logs}");
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(" WARN "), "{logs}");
        assert!(logs.contains(r#"op="read_markdown""#), "{logs}");
        assert!(logs.contains("category=Eof"), "{logs}");
        assert!(logs.contains("line=1"), "{logs}");
        assert!(logs.contains(&format!("column={column}")), "{logs}");
        assert!(!logs.contains("socket="), "{logs}");
        assert_eq!(
            format!("{error:#}"),
            "daemon unavailable: invalid daemon response (start it with `hallouminate daemon`)"
        );
        assert!(error.downcast_ref::<DaemonRpcError>().is_none());
    }

    #[tokio::test]
    async fn logging_unexpected_read_markdown_payload_omits_serde_values() {
        let marker = "private-invalid-markdown-2c3f";
        let reply = serde_json::json!({
            "status": "ok",
            "result": {
                "corpus": "docs",
                "path": "example.md",
                "absolute_path": "/docs/example.md",
                "content": "",
                "bytes": marker,
            },
        });
        let (error, logs) = read_markdown_reply(reply.to_string()).await;
        assert!(!logs.contains(marker), "{logs}");
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(" WARN "), "{logs}");
        assert!(logs.contains(r#"op="read_markdown""#), "{logs}");
        assert!(logs.contains("category=Data"), "{logs}");
        assert_eq!(format!("{error:#}"), "daemon returned unexpected payload");
    }

    #[tokio::test]
    async fn logging_transport_warning_escapes_socket_controls() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("first\nsecond.sock");
        let (capture, _guard) = crate::test_support::RenderedLogs::install("hallouminate=info");
        let error = client_for(Some(&socket))
            .await
            .expect_err("connect to a missing socket must fail");
        assert!(error.to_string().contains("first\nsecond.sock"));
        let logs = capture.rendered();
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(" WARN "), "{logs}");
        assert!(logs.contains("daemon unreachable"), "{logs}");
        assert!(logs.contains(r"first\nsecond.sock"), "{logs}");
    }

    #[tokio::test]
    async fn logging_mapped_daemon_error_keeps_message_only_on_typed_error() {
        let message = "private-mapped-daemon-message-3e8c";
        let reply =
            serde_json::to_string(&DaemonResponse::internal(message)).expect("serialize response");
        let (error, logs) = read_markdown_reply(reply).await;
        let rpc = error.downcast_ref::<DaemonRpcError>().expect("typed error");
        assert_eq!(rpc.kind, ErrorKind::Internal);
        assert_eq!(rpc.message, message);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(" DEBUG "), "{logs}");
        assert!(logs.contains(r#"op="read_markdown""#), "{logs}");
        assert!(logs.contains("kind=Internal"), "{logs}");
        assert!(!logs.contains(message), "{logs}");
    }

    #[tokio::test]
    async fn logging_quiet_malformed_reply_names_op_at_debug_without_reply_text() {
        let marker = "private-quiet-reply-7a41";
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("quiet.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _addr) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut request = String::new();
            BufReader::new(read_half)
                .read_line(&mut request)
                .await
                .expect("read request");
            write_half
                .write_all(format!("{{\"status\":{marker}}}\n").as_bytes())
                .await
                .expect("write response");
        });
        let (capture, _guard) = crate::test_support::RenderedLogs::install("hallouminate=debug");
        let client = DaemonClient { socket };
        client
            .call_raw_quiet(DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Ping,
            ))
            .await
            .expect_err("a malformed reply must fail");
        server.await.expect("reply server");
        let logs = capture.rendered();
        assert!(!logs.contains(marker), "{logs}");
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(" DEBUG "), "{logs}");
        assert!(logs.contains(r#"op="ping""#), "{logs}");
        assert!(logs.contains("category=Syntax"), "{logs}");
    }

    #[tokio::test]
    async fn connect_or_spawn_prefers_live_socket_over_spawning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                drop(stream);
            }
        });

        let respawn_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&respawn_calls);
        let client = connect_or_spawn(&socket, || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await
        .expect("must connect to the live socket instead of spawning");

        assert_eq!(client.socket_path(), socket.as_path());
        assert_eq!(
            respawn_calls.load(Ordering::SeqCst),
            0,
            "must not spawn a daemon when the socket already answers",
        );
    }

    #[tokio::test]
    async fn connect_or_spawn_spawns_once_when_socket_is_dead() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("daemon.sock");
        let respawn_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&respawn_calls);
        let result = connect_or_spawn(&socket, || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await;
        result.expect_err("a still-missing socket after respawn must fail");
        assert_eq!(respawn_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn call_raw_with_timeout_returns_err_when_server_never_replies() {
        // The blocker this guards: `call_raw` has no built-in timeout, so a
        // daemon that accepts the connection but never writes a response
        // would hang the caller forever. `call_raw_with_timeout` must bound
        // the whole round trip and return promptly instead of hanging.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("silent.sock");
        let listener = crate::transport::LocalListener::bind(&sock_path).expect("bind");
        tokio::spawn(async move {
            // Accept and hold the connection open without ever reading or
            // writing — simulates a wedged daemon.
            let (_stream, _addr) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });

        let client = connect_at(&sock_path).await.expect("connect");
        let started = std::time::Instant::now();
        let result = client
            .call_raw_with_timeout(
                DaemonRequest::new(PathBuf::from("."), DaemonRequestPayload::Ping),
                Duration::from_millis(100),
            )
            .await;
        result.expect_err("a silent server must time out, not hang");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "call_raw_with_timeout must not block past its deadline",
        );
    }

    #[test]
    fn timeout_for_classifies_by_request_class() {
        // #216: `call<T>` must bound every RPC class, not just lifecycle
        // status/stop. Reads stay short; `ground` gets more room for
        // embedding + search; `index` and single-file mutations get the
        // longest class because both are long-running bulk operations.
        let read_class = Duration::from_secs(60);
        let ground_class = Duration::from_secs(120);
        let mutation_class = Duration::from_secs(15 * 60);

        assert_eq!(timeout_for(&DaemonRequestPayload::Ping), read_class);
        assert_eq!(timeout_for(&DaemonRequestPayload::ListCorpora), read_class);
        assert_eq!(
            timeout_for(&DaemonRequestPayload::ListFiles(ListFilesRequest {
                corpus: None
            })),
            read_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::ListTree(ListTreeRequest {
                corpus: None
            })),
            read_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: None,
                path: "x.md".to_string(),
            })),
            read_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::Backlinks(BacklinksRequest {
                corpus: None,
                path: "x.md".to_string(),
            })),
            read_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::CorpusStats { corpus: None }),
            read_class,
        );
        assert_eq!(timeout_for(&DaemonRequestPayload::Shutdown), read_class);

        assert_eq!(
            timeout_for(&DaemonRequestPayload::Ground(GroundRequest {
                query: "q".to_string(),
                corpus: None,
                top_files: None,
                chunks_per_file: None,
                limit: None,
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: Default::default(),
                group_by: Default::default(),
                output: Default::default(),
            })),
            ground_class,
        );

        assert_eq!(
            timeout_for(&DaemonRequestPayload::Index(IndexRequest {
                corpus: None,
                paths_from: None,
                strict: false,
                background: false,
            })),
            mutation_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::AddMarkdown(
                AddMarkdownRequest::default()
            )),
            mutation_class,
        );
        assert_eq!(
            timeout_for(&DaemonRequestPayload::DeleteMarkdown(
                DeleteMarkdownRequest {
                    corpus: "c".to_string(),
                    path: "x.md".to_string(),
                }
            )),
            mutation_class,
        );
    }

    #[tokio::test]
    async fn rpc_timeout_is_typed_retryable() {
        // #216: when an RPC exceeds its deadline the caller must get a typed
        // `DaemonRpcError { kind: Retryable }` — not an opaque "daemon
        // unavailable" — so MCP/CLI callers regain control with an error
        // they can pattern on and retry. The daemon accepted the connection,
        // so "start it with `hallouminate daemon`" would be the wrong hint.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("silent.sock");
        let listener = crate::transport::LocalListener::bind(&sock_path).expect("bind");
        tokio::spawn(async move {
            let (_stream, _addr) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });

        let client = connect_at(&sock_path).await.expect("connect");
        let err = client
            .call_raw_with_timeout(
                DaemonRequest::new(PathBuf::from("."), DaemonRequestPayload::Ping),
                Duration::from_millis(100),
            )
            .await
            .expect_err("a silent server must time out");
        let rpc = err
            .downcast_ref::<DaemonRpcError>()
            .expect("timeout must surface as a typed DaemonRpcError");
        assert_eq!(rpc.kind, ErrorKind::Retryable);
        assert!(
            rpc.message.contains("retry"),
            "CLI callers see only the message, so it must say the error is \
             retryable: {}",
            rpc.message,
        );
    }

    #[tokio::test]
    async fn transport_eof_is_not_typed_retryable() {
        // Conservative classification (#216): only a deadline expiry is
        // typed Retryable. A daemon that closes the connection before
        // responding is a transport failure — it keeps the untyped
        // "daemon unavailable" shape (restart hint), because retrying
        // against a dead daemon cannot succeed.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("eof.sock");
        let listener = crate::transport::LocalListener::bind(&sock_path).expect("bind");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                drop(stream);
            }
        });

        let client = connect_at(&sock_path).await.expect("connect");
        let err = client
            .call_raw_with_timeout(
                DaemonRequest::new(PathBuf::from("."), DaemonRequestPayload::Ping),
                Duration::from_secs(5),
            )
            .await
            .expect_err("an immediate EOF must fail");
        assert!(
            err.downcast_ref::<DaemonRpcError>().is_none(),
            "transport EOF must not be classified retryable: {err:#}",
        );
    }

    use super::super::framing::MAX_IPC_LINE_BYTES;

    fn ping_request() -> DaemonRequest {
        DaemonRequest::new(PathBuf::from("."), DaemonRequestPayload::Ping)
    }

    enum LineEnding {
        Lf,
        Eof,
    }

    fn response_bytes(total_bytes: usize, ending: LineEnding) -> Vec<u8> {
        let empty = serde_json::to_vec(&DaemonResponse::Ok {
            result: serde_json::Value::String(String::new()),
        })
        .expect("serialize empty response");
        let newline_bytes = match ending {
            LineEnding::Lf => 1,
            LineEnding::Eof => 0,
        };
        let payload_bytes = total_bytes
            .checked_sub(empty.len() + newline_bytes)
            .expect("response size must fit JSON envelope");
        let mut bytes = serde_json::to_vec(&DaemonResponse::Ok {
            result: serde_json::Value::String("a".repeat(payload_bytes)),
        })
        .expect("serialize response");
        match ending {
            LineEnding::Lf => bytes.push(b'\n'),
            LineEnding::Eof => {}
        }
        assert_eq!(bytes.len(), total_bytes);
        bytes
    }

    async fn call_with_response(bytes: Vec<u8>) -> anyhow::Result<DaemonResponse> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket = tmp.path().join("response.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            let (probe, _) = listener.accept().await.expect("accept probe");
            drop(probe);
            let (stream, _) = listener.accept().await.expect("accept request");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut request = String::new();
            reader.read_line(&mut request).await.expect("read request");
            let _ = write_half.write_all(&bytes).await;
        });
        let client = connect_at(&socket).await.expect("connect client");
        let result = client.call_raw(ping_request()).await;
        server.await.expect("response server");
        result
    }

    #[tokio::test]
    async fn response_below_byte_cap_is_accepted() {
        let bytes = response_bytes(MAX_IPC_LINE_BYTES - 1, LineEnding::Lf);
        call_with_response(bytes)
            .await
            .expect("response below cap must decode");
    }

    #[tokio::test]
    async fn response_at_newline_inclusive_byte_cap_is_accepted() {
        let bytes = response_bytes(MAX_IPC_LINE_BYTES, LineEnding::Lf);
        call_with_response(bytes)
            .await
            .expect("response at cap must decode");
    }

    #[tokio::test]
    async fn response_above_newline_inclusive_byte_cap_is_rejected() {
        let bytes = response_bytes(MAX_IPC_LINE_BYTES + 1, LineEnding::Lf);
        let error = call_with_response(bytes)
            .await
            .expect_err("response above cap must fail");
        assert!(error.to_string().contains("max line length exceeded"));
    }

    #[tokio::test]
    async fn response_without_lf_is_decoded_at_eof() {
        let bytes = response_bytes(128, LineEnding::Eof);
        call_with_response(bytes)
            .await
            .expect("complete response at EOF must decode");
    }

    #[tokio::test]
    async fn invalid_utf8_response_is_rejected() {
        let error = call_with_response(vec![0xff, b'\n'])
            .await
            .expect_err("invalid UTF-8 must fail");
        assert!(error.to_string().contains("Unable to decode input as UTF8"));
    }

    #[tokio::test]
    async fn empty_response_is_rejected_as_transport_eof() {
        let error = call_with_response(Vec::new())
            .await
            .expect_err("empty response must fail");
        assert!(
            error
                .to_string()
                .contains("closed the connection before responding")
        );
    }

    #[tokio::test]
    async fn truncated_response_is_rejected_as_invalid_json() {
        let error = call_with_response(br#"{"Ok":"#.to_vec())
            .await
            .expect_err("truncated response must fail");
        assert!(error.to_string().contains("invalid daemon response"));
    }

    fn markdown_batch_request(content: String) -> DaemonRequest {
        DaemonRequest::new(
            PathBuf::from("/"),
            DaemonRequestPayload::AddMarkdownBatch {
                corpus: "wiki".into(),
                items: vec![crate::ipc::AddMarkdownItem {
                    path: "once.md".into(),
                    content,
                    overwrite: false,
                    under_heading: None,
                    position: crate::ipc::Position::default(),
                    replace_lines: None,
                    replace_match: None,
                }],
            },
        )
    }

    #[tokio::test]
    async fn markdown_batch_frame_limit_includes_the_newline_before_connect() {
        let base = serde_json::to_vec(&markdown_batch_request(String::new()))
            .expect("serialize")
            .len();
        let request = markdown_batch_request(" ".repeat(MAX_IPC_LINE_BYTES - base - 1));
        assert_eq!(
            serde_json::to_vec(&request).expect("serialize").len() + 1,
            MAX_IPC_LINE_BYTES
        );
        let tmp = tempfile::tempdir().expect("temp");
        let socket = tmp.path().join("frame.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read, mut write) = stream.into_split();
            let mut lines = ipc_lines(read);
            let line = lines.next().await.expect("line").expect("valid frame");
            assert_eq!(line.len() + 1, MAX_IPC_LINE_BYTES);
            write
                .write_all(b"{\"status\":\"ok\",\"result\":\"accepted\"}\n")
                .await
                .expect("response");
        });
        let client = DaemonClient { socket };
        let response = client.call_raw(request).await.expect("exact cap accepted");
        let DaemonResponse::Ok { result } = response else {
            panic!("cap rejected");
        };
        assert_eq!(result, "accepted");
        server.await.expect("server");

        let request = markdown_batch_request(" ".repeat(MAX_IPC_LINE_BYTES - base));
        let client = DaemonClient {
            socket: tmp.path().join("missing.sock"),
        };
        let error = client
            .call_raw(request)
            .await
            .expect_err("one byte over cap");
        let error = error
            .downcast_ref::<DaemonRpcError>()
            .expect("input error before connection");
        assert_eq!(error.kind, ErrorKind::InvalidParams);
        assert!(error.message.contains("4 MiB"), "{}", error.message);
    }

    #[tokio::test]
    async fn request_encode_failure_is_internal_not_unavailable() {
        let tmp = tempfile::tempdir().expect("temp");
        let client = DaemonClient {
            socket: tmp.path().join("missing.sock"),
        };
        #[cfg(unix)]
        let cwd = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/not-utf8-\xff"))
        };
        #[cfg(windows)]
        let cwd = {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = r"C:\not-utf8-".encode_utf16().collect();
            wide.push(0xD800);
            PathBuf::from(std::ffi::OsString::from_wide(&wide))
        };
        let request = DaemonRequest::new(cwd, DaemonRequestPayload::Ping);
        let TimedCall {
            result,
            outcome,
            answer,
        } = client
            .call_raw_with_timeout_inner(request, Duration::from_secs(5), FailureLog::Quiet("ping"))
            .await;
        let error = result.expect_err("a non-UTF-8 cwd cannot encode");
        let error = error
            .downcast_ref::<DaemonRpcError>()
            .expect("typed encode error");
        assert_eq!(error.kind, ErrorKind::Internal);
        assert_eq!(outcome, Outcome::Internal);
        assert!(answer.is_none());
    }

    #[tokio::test]
    async fn markdown_batch_timeout_reports_uncertainty_without_replay() {
        let tmp = tempfile::tempdir().expect("temp");
        let socket = tmp.path().join("timeout.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut lines = ipc_lines(stream);
            let line = lines.next().await.expect("request").expect("frame");
            let request: DaemonRequest = serde_json::from_str(&line).expect("request");
            assert_eq!(timeout_for(&request.payload), Duration::from_secs(15 * 60));
            assert!(
                tokio::time::timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .is_err(),
                "no replay"
            );
        });
        let client = DaemonClient { socket };
        let error = client
            .call_raw_with_timeout(
                markdown_batch_request(String::new()),
                Duration::from_millis(50),
            )
            .await
            .expect_err("timeout");
        let error = error
            .downcast_ref::<DaemonRpcError>()
            .expect("typed timeout");
        assert_eq!(error.kind, ErrorKind::Retryable);
        assert!(
            error.message.contains("completion is uncertain"),
            "{}",
            error.message
        );
        server.await.expect("server");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn busy_pipe_is_retryable_and_never_respawns() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        std::fs::write(&socket, "cd".repeat(32)).expect("write endpoint marker");
        let name = crate::transport::pipe_name(&socket).expect("pipe name");
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&name)
            .expect("create single-instance pipe");
        let held = ClientOptions::new().open(&name).expect("occupy pipe");
        server.connect().await.expect("accept occupying client");

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let error = connect_or_spawn(&socket, || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async { anyhow::Ok(()) }
        })
        .await
        .expect_err("a permanently busy pipe must fail");

        assert!(daemon_busy(&error), "busy cause must survive: {error:#}");
        let rpc = error
            .downcast_ref::<DaemonRpcError>()
            .expect("busy pipe must surface as a typed DaemonRpcError");
        assert_eq!(rpc.kind, ErrorKind::Retryable, "{}", rpc.message);
        assert!(rpc.message.contains("busy"), "{}", rpc.message);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a busy daemon is alive, so it must not be respawned",
        );
        drop(held);
        drop(server);
    }
}
