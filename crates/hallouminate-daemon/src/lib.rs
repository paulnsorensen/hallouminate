//! Local daemon: the single owner of the configured LanceDB ground
//! directory, repository registry, per-corpus mutation locks, and the
//! global write-lane.
//!
//! See `.cheese/specs/repository-daemon-wikis.md` for the design.
//! Operational summary:
//!
//! - One daemon per user-local socket (`HALLOUMINATE_SOCKET`, or
//!   `<account-home>/.cache/hallouminate/daemon.sock`).
//! - Single-instance enforced via `flock` on `<socket>.lock`.
//! - Interactive CLI subcommands (`ground`, `index`, …) become clients of
//!   the daemon and fail loudly when it is unreachable rather than silently
//!   auto-starting — the user sees a clear hint to run `hallouminate daemon`.
//! - The non-interactive MCP `serve` transport calls `ensure_daemon_running`
//!   to spawn a detached daemon when one is not already up. The flock keeps
//!   concurrent spawns safe: only one daemon wins the lock, the rest exit.
//!
//! Lock order across the dispatcher is documented in `state.rs`.

mod backoff;
mod backpressure;
mod bootstrap;
mod client;
mod debt;
mod directory_identity;
mod dispatch;
mod failure_log;
mod framing;
mod ipc;
mod lifecycle;
mod maintenance;
#[cfg(target_os = "macos")]
mod memory_release;
pub mod oplog;
mod pressure;
mod report;
mod scan_cache;
mod server;
mod socket;
mod state;
mod status;
mod supervisor;
#[cfg(test)]
pub(crate) mod test_support;
#[doc(hidden)]
pub mod transport;
mod watch;
mod watchdog;
#[cfg(windows)]
mod windows_security;
pub use bootstrap::ensure_daemon_running;
pub use client::{
    DaemonClient, DaemonRpcError, client_for, client_for_with, connect_at, daemon_client,
    daemon_client_unavailable,
};
pub use ipc::{
    AddMarkdownBatchResult, AddMarkdownItem, AddMarkdownRequest, AddMarkdownResult, BUILD_IDENTITY,
    BacklinksRequest, BacklinksResult, CorpusEntry, CorpusStatsResult, DaemonRequest,
    DaemonRequestPayload, DaemonResponse, DeleteMarkdownRequest, DeleteMarkdownResult, ErrorKind,
    GroundRequest, GroundResult, IndexRequest, LineRange, ListCorporaResult, ListFilesRequest,
    ListFilesResult, ListTreeRequest, ListTreeResult, Position, ReadMarkdownRequest,
    ReadMarkdownResult,
};
pub use ipc::{
    DebtLevel, ExtendedStatusReport, MissingFolder, StatusReport, TaskName, TaskStatus,
    WatcherCounters,
};
pub use lifecycle::{
    DaemonStatus, restart, restart_logged, restart_with, status, status_extended_logged,
    status_logged, stop, stop_logged,
};
pub use report::{
    CorpusReport, IndexReport, QueuedIndexReport, SkippedFileReason, SkippedFileReport,
};
pub use server::{
    DaemonArgs, IDLE_READ_TIMEOUT, run_daemon, serve, serve_with_idle_timeout,
    spawn_signal_handlers,
};
pub use socket::daemon_socket_path;
pub use state::{DaemonState, WorkClass};
