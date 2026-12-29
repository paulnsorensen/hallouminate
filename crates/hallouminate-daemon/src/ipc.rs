//! IPC types shared between the daemon server and its CLI/MCP clients.
//!
//! Wire format is JSON-lines over a Unix domain socket: one request,
//! one response, then the connection closes. Keeps server-side dispatch
//! trivially correct around per-corpus locks and the global write-lane
//! semaphore without needing an in-band correlation id.
//!
//! # Wire compatibility (v1)
//!
//! The daemon and every client (CLI, MCP) ship from the *same* `hallouminate`
//! binary. The response payloads in this module embed domain types
//! ([`IndexReport`], [`GroundResponse`], [`FileEntry`]) wholesale and carry
//! **no protocol version envelope** and no `#[serde(deny_unknown_fields)]`
//! — a single binary owns both sides of the socket, so a field added to a
//! domain type lands on both sides in the same release. **Cross-version IPC
//! (a client from one release talking to a daemon from another) is not a
//! supported configuration in v1.** If a future contributor wants to ship a
//! standalone client (e.g. a third-party Python client, an out-of-process
//! agent) they must first add an explicit `version: u32` to the request /
//! response envelopes and a negotiation handshake; do not assume the
//! current shape is forward-compatible by accident.

mod matched_insertion;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::oplog::RequestId;
use crate::report::IndexReport;
use hallouminate_domain::corpus::{FileEntry, TreeNode};
use hallouminate_domain::ground::{GroundGroupBy, GroundMatch, GroundOutput, GroundResponse};

pub use hallouminate_domain::corpus::{LineRange, Position};

/// Top-level request envelope. Carries a `cwd: PathBuf` plus a
/// [`DaemonRequestPayload`] discriminating one of the request variants.
///
/// `cwd` is the client's working directory at request time — the daemon
/// walks it on every request to discover the active repo-layer config
/// (`.hallouminate/config.toml`) and merge it with the boot baseline. See
/// `.cheese/specs/repo-config-discovery.md`.
///
/// `request_id` correlates the client's operation record with the daemon's.
/// The daemon generates one when the client sends none.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonRequest {
    pub cwd: PathBuf,
    pub payload: DaemonRequestPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<RequestId>,
}

impl DaemonRequest {
    /// Builds a request with no [`RequestId`].
    pub fn new(cwd: impl Into<PathBuf>, payload: DaemonRequestPayload) -> Self {
        Self {
            cwd: cwd.into(),
            payload,
            request_id: None,
        }
    }

    /// Returns the request with `request_id` set to `id`.
    #[must_use]
    pub fn with_request_id(self, id: RequestId) -> Self {
        Self {
            request_id: Some(id),
            ..self
        }
    }
}

impl DaemonRequestPayload {
    /// Returns the snake_case operation name, equal to the wire `op` tag.
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Ground(_) => "ground",
            Self::Index(_) => "index",
            Self::ListCorpora => "list_corpora",
            Self::ListFiles(_) => "list_files",
            Self::ListTree(_) => "list_tree",
            Self::AddMarkdown(_) => "add_markdown",
            Self::AddMarkdownBatch { .. } => "add_markdown_batch",
            Self::ReadMarkdown(_) => "read_markdown",
            Self::DeleteMarkdown(_) => "delete_markdown",
            Self::Backlinks(_) => "backlinks",
            Self::CorpusStats { .. } => "corpus_stats",
            Self::Status => "status",
            Self::Shutdown => "shutdown",
        }
    }

    /// Returns the corpus the request names, or `None` when it names none.
    pub fn corpus(&self) -> Option<&str> {
        match self {
            Self::Ping | Self::ListCorpora | Self::Status | Self::Shutdown => None,
            Self::Ground(GroundRequest { corpus, .. })
            | Self::Index(IndexRequest { corpus, .. })
            | Self::ListFiles(ListFilesRequest { corpus, .. })
            | Self::ListTree(ListTreeRequest { corpus, .. })
            | Self::ReadMarkdown(ReadMarkdownRequest { corpus, .. })
            | Self::Backlinks(BacklinksRequest { corpus, .. })
            | Self::CorpusStats { corpus } => corpus.as_deref(),
            Self::AddMarkdown(AddMarkdownRequest { corpus, .. })
            | Self::AddMarkdownBatch { corpus, .. }
            | Self::DeleteMarkdown(DeleteMarkdownRequest { corpus, .. }) => Some(corpus.as_str()),
        }
    }
}

/// The discriminated request body. One variant per CLI/MCP operation the
/// daemon owns. Stateless operations (`Ping`, `ListCorpora`, `ListFiles`,
/// `ReadMarkdown`, `Ground`) skip the write lane; mutating operations
/// (`Index`, `AddMarkdown`, `DeleteMarkdown`) take the corpus lock and the
/// write-lane permit in that order.
/// `AddMarkdownBatch` delegates each item to `AddMarkdown` without an outer lock.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequestPayload {
    /// Liveness check; the server responds with `Pong`.
    Ping,
    /// `ground` semantic search.
    Ground(GroundRequest),
    /// `index` corpus rebuild.
    Index(IndexRequest),
    /// List configured corpora (explicit + repository-derived).
    ListCorpora,
    /// List files visible in a corpus.
    ListFiles(ListFilesRequest),
    /// List files visible in a corpus, grouped into a directory tree.
    ListTree(ListTreeRequest),
    /// Write a markdown file to a corpus root and refresh its index rows.
    AddMarkdown(#[serde(with = "matched_insertion")] AddMarkdownRequest),
    /// Writes items in order without rollback or isolation between items.
    AddMarkdownBatch {
        corpus: String,
        items: Vec<AddMarkdownItem>,
    },
    /// Read verbatim markdown content from a corpus root.
    ReadMarkdown(ReadMarkdownRequest),
    /// Unlink a markdown file from a corpus root and prune its index rows.
    DeleteMarkdown(DeleteMarkdownRequest),
    /// Find every page in a corpus that links to a given page via a
    /// `[[wikilink]]`.
    Backlinks(BacklinksRequest),
    /// Read-only index health summary for a corpus: file counts, chunk count,
    /// newest index timestamp, and unindexed-file count.
    CorpusStats { corpus: Option<String> },
    /// Daemon self-status, see [`StatusReport`].
    Status,
    /// Ask the daemon to shut down gracefully: cancel the accept loop, drop
    /// the flock guard, and remove the socket file. The server acks with
    /// `"stopping"` before tearing down.
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundRequest {
    pub query: String,
    pub corpus: Option<String>,
    pub top_files: Option<usize>,
    pub chunks_per_file: Option<usize>,
    pub limit: Option<usize>,
    pub snippet_chars: Option<usize>,
    #[serde(default)]
    pub footnote_mode: hallouminate_domain::footnotes::FootnoteMode,
    /// Retrieval mode. Older clients omit it and get [`GroundMatch::Ranked`].
    #[serde(default)]
    pub match_mode: GroundMatch,
    /// Unit returned within each file. Older clients omit it and get
    /// [`GroundGroupBy::Chunk`].
    #[serde(default)]
    pub group_by: GroundGroupBy,
    /// Response shape. Older clients omit it and get [`GroundOutput::Hits`].
    #[serde(default)]
    pub output: GroundOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexRequest {
    pub corpus: Option<String>,
    pub paths_from: Option<PathBuf>,
    /// Fail the whole run if any selected corpus root is missing, instead of
    /// the default skip-with-warning. Defaults to `false` so older clients
    /// that omit the field keep the lenient behavior.
    #[serde(default)]
    pub strict: bool,
    /// Register the cwd's corpora and queue their catch-up, then return
    /// before the catch-up finishes. Defaults to `false` so older clients
    /// keep the synchronous run.
    #[serde(default)]
    pub background: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFilesRequest {
    pub corpus: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListTreeRequest {
    pub corpus: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddMarkdownRequest {
    pub corpus: String,
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub overwrite: bool,

    // ── edit-mode selectors (at most one may be Some/set; see decision D1) ──
    /// Section-splice mode: splice `content` under this heading's section.
    #[serde(default)]
    pub under_heading: Option<String>,
    /// Splice position within the section. Only meaningful with `under_heading`.
    #[serde(default)]
    pub position: Position,
    /// Line-range-replace mode: replace lines `[start, end]` (1-based, inclusive).
    #[serde(default)]
    pub replace_lines: Option<LineRange>,
    /// Text-match-replace mode: replace the unique literal occurrence of this
    /// substring.
    #[serde(default)]
    pub replace_match: Option<String>,
}

/// Carries one markdown mutation within a shared-corpus batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddMarkdownItem {
    /// Identifies the file relative to the shared corpus root.
    pub path: String,
    /// Supplies the whole file or the selected edit fragment.
    pub content: String,
    /// Permits replacement of an existing file in whole-file mode.
    #[serde(default)]
    pub overwrite: bool,
    /// Selects the heading whose section receives the content.
    #[serde(default)]
    pub under_heading: Option<String>,
    /// Selects where to insert content within the selected section.
    #[serde(default)]
    pub position: Position,
    /// Selects an inclusive, one-based line range to replace.
    #[serde(default)]
    pub replace_lines: Option<LineRange>,
    /// Selects a unique literal substring to replace.
    #[serde(default)]
    pub replace_match: Option<String>,
}

/// Carries each completed item handler's response in input order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddMarkdownBatchResult {
    /// Contains one success or error per input item, in input order.
    pub results: Vec<DaemonResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadMarkdownRequest {
    pub corpus: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteMarkdownRequest {
    pub corpus: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacklinksRequest {
    pub corpus: Option<String>,
    pub path: String,
}

/// Daemon response envelope. `Ok` carries an opaque JSON payload — each
/// request variant documents its own response shape. `Err` distinguishes
/// invalid-input failures (the MCP transport maps these to JSON-RPC -32602)
/// from internal faults (-32603).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok { result: serde_json::Value },
    Err { kind: ErrorKind, message: String },
}

impl DaemonResponse {
    /// Wrap a serializable payload in an `Ok` response.
    ///
    /// On serialization failure the result is an [`Internal`](ErrorKind::Internal)
    /// error rather than a silent `Ok { result: Null }`: a `null` payload
    /// reads as an empty success across the CLI/MCP transport, so swallowing
    /// the error would mask the fault. The `Err` variant is a valid `Self`,
    /// so the signature is unchanged.
    pub fn ok<T: Serialize>(value: &T) -> Self {
        match serde_json::to_value(value) {
            Ok(result) => DaemonResponse::Ok { result },
            Err(e) => DaemonResponse::internal(format!("serialize response: {e}")),
        }
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        DaemonResponse::Err {
            kind: ErrorKind::Internal,
            message: msg.into(),
        }
    }

    pub fn retryable(msg: impl Into<String>) -> Self {
        DaemonResponse::Err {
            kind: ErrorKind::Retryable,
            message: msg.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidParams,
    Internal,
    /// The daemon refused or timed out without completing the operation from
    /// the caller's perspective (e.g. `DebtLevel::Hard`'s bounded wait
    /// expired, or a client-side RPC deadline fired) -- retry with backoff.
    /// A client-side timeout may leave the original attempt still running
    /// server-side, so retries must tolerate the first attempt having landed.
    Retryable,
}

// ── Response payload structs ───────────────────────────────────────────
//
// One per request variant. CLI / MCP clients deserialize the daemon's
// `Ok` payload into these typed shapes via `DaemonClient::call::<T>()`;
// dispatch.rs constructs them and serializes through `DaemonResponse::ok`.

/// `ListCorpora` payload entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorpusEntry {
    pub name: String,
    pub paths: Vec<String>,
}

/// `Ground` payload. Carries both the rendered outline (matches the MCP
/// `ground` text content) and the full structured response so different
/// transports can pick the shape they need without paying for a second
/// search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundResult {
    pub outline: String,
    pub response: GroundResponse,
}

/// `AddMarkdown` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddMarkdownResult {
    pub corpus: String,
    pub path: String,
    pub absolute_path: String,
    pub indexed: IndexReport,
    /// Non-blocking lint advisories for the written content (broken links,
    /// empty mermaid blocks, heading-level jumps). Omitted when empty so the
    /// common clean-write case carries no extra payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `ReadMarkdown` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadMarkdownResult {
    pub corpus: String,
    pub path: String,
    pub absolute_path: String,
    pub content: String,
    pub bytes: u64,
}

/// `DeleteMarkdown` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteMarkdownResult {
    pub corpus: String,
    pub path: String,
    pub absolute_path: String,
    pub file_ref: String,
}

/// `Backlinks` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacklinksResult {
    pub corpus: String,
    pub path: String,
    /// Corpus-relative paths of every page whose content links to `path` via
    /// a `[[wikilink]]`.
    pub backlinks: Vec<String>,
    /// Files that could not be read during the scan (permission change,
    /// deletion, transient I/O error). Non-empty means the scan is
    /// incomplete — the caller cannot treat an empty `backlinks` as "no
    /// backlinks" when warnings are present. Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `CorpusStats` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusStatsResult {
    pub corpus: String,
    pub indexed_files: u64,
    pub total_chunks: u64,
    pub last_indexed_ms: Option<i64>,
    pub unindexed_files: u64,
    /// Configured include/exclude glob patterns that matched zero files on
    /// disk, rendered via `SelectionWarning::Display`. Always present (an
    /// empty array means no dead rules) — unlike `BacklinksResult::warnings`,
    /// this field is not omitted when empty, so callers can rely on its
    /// presence to distinguish "checked, found none" from an older daemon.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// `Ping` reply payload (Curd C — cross-version daemon skew). Carries the
/// daemon binary's [`BUILD_IDENTITY`] so the MCP `serve` bootstrap can detect
/// version skew — a new client adopting a daemon spawned from an older build
/// — and self-heal by restarting the stale daemon. `flock` enforces one
/// daemon, not one version, so without this a fresh MCP server would silently
/// drive a mismatched daemon.
///
/// # Wire compatibility
///
/// A daemon from a release *before* this field existed answers `Ping` with the
/// bare string `"pong"`, which carries no `version`. Clients must treat a
/// missing or unparseable version as a mismatch (→ restart), never as a hard
/// error — see `bootstrap::ensure_daemon_running`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PongResult {
    pub version: String,
}

/// Identity of this binary's build, reported in [`PongResult::version`].
///
/// Equals the compile-time `HALLOUMINATE_BUILD_ID` when the build sets it, and
/// `CARGO_PKG_VERSION` otherwise. Every nightly build keeps the same
/// `CARGO_PKG_VERSION`, so the nightly workflow sets `HALLOUMINATE_BUILD_ID` to
/// its npm version. Without it, a new nightly `serve` adopts a daemon from an
/// older nightly as current.
pub const BUILD_IDENTITY: &str = build_identity(
    option_env!("HALLOUMINATE_BUILD_ID"),
    env!("CARGO_PKG_VERSION"),
);

const fn build_identity(build_id: Option<&'static str>, pkg_version: &'static str) -> &'static str {
    match build_id {
        Some(id) if !id.is_empty() => id,
        Some(_) | None => pkg_version,
    }
}

/// `ListFiles` payload alias — daemon emits an array of [`FileEntry`].
pub type ListFilesResult = Vec<FileEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListTreeResult {
    pub corpus: String,
    pub root: TreeNode,
    /// Non-fatal notes such as `index-registration-conflict`. Omitted when
    /// empty, so replies from older daemons still decode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `ListCorpora` payload alias — daemon emits an array of [`CorpusEntry`].
pub type ListCorporaResult = Vec<CorpusEntry>;

/// `Status` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub per_task: Vec<TaskStatus>,
    pub debt: DebtLevel,
    pub defer_count: u32,
    pub watcher: WatcherCounters,
    /// Count of watch registrations observed as degraded (native watching
    /// never established or was lost), so their corpora fall back to
    /// periodic reconciliation only. `#[serde(default)]` so payloads from
    /// an older daemon build (with no such field) still deserialize.
    #[serde(default)]
    pub degraded_watch_roots: usize,
    /// Changed files that the watcher has not finished yet. A path counts
    /// once, however often it changed. Changes that did not fit in the queue
    /// are not counted; the next reconcile tick scans their directories.
    #[serde(default)]
    pub waiting_files: usize,
    /// Seconds since the watcher last had no waiting file.
    #[serde(default)]
    pub waiting_secs: Option<u64>,
    /// Seconds that maintenance has blocked other writes in one go.
    #[serde(default)]
    pub maintenance_blocking_secs: Option<u64>,
    /// Times that the watchdog stopped a frozen daemon in the hour before
    /// this daemon started.
    #[serde(default)]
    pub recent_watchdog_aborts: u32,
}

/// Adds watcher observations without changing the fields of [`StatusReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtendedStatusReport {
    /// The original status fields, at the top level of the wire payload.
    #[serde(flatten)]
    pub report: StatusReport,
    /// Configured corpus folders that do not exist on this machine, one entry
    /// for each distinct path. They are optional, so they do not count as
    /// degraded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_folders: Vec<MissingFolder>,
}

/// A configured corpus folder that does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingFolder {
    pub path: String,
    /// Names of the corpora that declare the folder, sorted.
    pub corpora: Vec<String>,
}

/// One of the five long-lived daemon loops that the supervisor restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskName {
    Maintenance,
    CatchUp,
    WatcherPump,
    IdleExit,
    Signal,
}

/// Per-task status entry within [`StatusReport::per_task`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStatus {
    pub task: TaskName,
    /// Lifetime restart count from `Supervisor::restart_count`.
    pub restarts: u64,
}

/// Graduated maintenance debt level (ADR daemon-rework-001): `Soft` taxes
/// each mutation with a small delay; `Hard` blocks mutations (bounded) and
/// forces a maintenance run past the Active/IoPressure defer gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebtLevel {
    Ok,
    Soft,
    Hard,
}

/// Watcher event/reindex counters. Mirrors `state::WatcherCounters`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherCounters {
    pub events: u64,
    pub reindexes: u64,
    pub noop_reindexes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_name_matches_the_wire_tag_for_every_variant() {
        let payloads = [
            serde_json::json!({"op": "ping"}),
            serde_json::json!({"op": "ground", "query": "q"}),
            serde_json::json!({"op": "index"}),
            serde_json::json!({"op": "list_corpora"}),
            serde_json::json!({"op": "list_files"}),
            serde_json::json!({"op": "list_tree"}),
            serde_json::json!({"op": "add_markdown", "corpus": "c", "path": "p.md", "content": "x"}),
            serde_json::json!({"op": "add_markdown_batch", "corpus": "c", "items": []}),
            serde_json::json!({"op": "read_markdown", "path": "p.md"}),
            serde_json::json!({"op": "delete_markdown", "corpus": "c", "path": "p.md"}),
            serde_json::json!({"op": "backlinks", "path": "p.md"}),
            serde_json::json!({"op": "corpus_stats"}),
            serde_json::json!({"op": "status"}),
            serde_json::json!({"op": "shutdown"}),
        ];
        for value in payloads {
            let tag = value["op"].as_str().expect("op tag").to_owned();
            let payload: DaemonRequestPayload =
                serde_json::from_value(value).expect("payload parses");
            assert_eq!(payload.op_name(), tag);
            let round_trip = serde_json::to_value(&payload).expect("payload serializes");
            assert_eq!(round_trip["op"], tag.as_str());
        }
    }

    /// A payload whose `Serialize` impl always fails, standing in for any
    /// domain type that errors mid-serialization (e.g. a map with non-string
    /// keys nested deep in a response).
    struct FailsToSerialize;

    impl Serialize for FailsToSerialize {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("boom"))
        }
    }

    #[test]
    fn ok_maps_serialize_failure_to_internal_error_not_null_success() {
        // WHY: a serialization failure that degrades to `Ok { result: Null }`
        // reads as an empty success on the CLI/MCP transport, hiding the
        // fault from the caller. It must surface as an Internal error.
        let resp = DaemonResponse::ok(&FailsToSerialize);
        match resp {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, ErrorKind::Internal);
                assert!(
                    message.starts_with("serialize response:"),
                    "message should name the serialize failure, got: {message:?}"
                );
            }
            DaemonResponse::Ok { result } => {
                panic!("serialize failure must not produce Ok, got result: {result:?}");
            }
        }
    }

    #[test]
    fn ok_wraps_serializable_payload_verbatim() {
        // WHY: the failure path must not regress the happy path — a value
        // that serializes cleanly still lands in `Ok { result }`.
        let resp = DaemonResponse::ok(&"pong");
        match resp {
            DaemonResponse::Ok { result } => {
                assert_eq!(result, serde_json::Value::String("pong".to_string()));
            }
            DaemonResponse::Err { kind, message } => {
                panic!("clean payload must serialize, got {kind:?}: {message}");
            }
        }
    }

    #[test]
    fn serialize_failure_response_is_err_envelope_on_the_wire() {
        // WHY: the defect is transport-level — a client deserializing the
        // response must see an error, not the old `{"status":"ok",
        // "result":null}` it would misread as empty success. Pin the wire
        // shape a remote client actually decodes, so a regression to the
        // null-success envelope is caught here.
        let wire = serde_json::to_value(DaemonResponse::ok(&FailsToSerialize))
            .expect("the Err envelope itself serializes cleanly");
        assert_eq!(wire["status"], "err");
        assert_eq!(wire["kind"], "internal");
        assert!(
            wire.get("result").is_none(),
            "an error envelope must not carry a `result` field, got: {wire}"
        );
        assert!(
            wire["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("serialize response:")),
            "error message must name the serialize failure, got: {wire}"
        );
    }

    #[test]
    fn ground_request_without_match_mode_defaults_to_ranked() {
        let req: GroundRequest = serde_json::from_value(serde_json::json!({ "query": "q" }))
            .expect("a request from an older client still deserializes");
        assert_eq!(req.match_mode, GroundMatch::Ranked);

        let req: GroundRequest =
            serde_json::from_value(serde_json::json!({ "query": "q", "match_mode": "phrase" }))
                .expect("phrase mode deserializes");
        assert_eq!(req.match_mode, GroundMatch::Phrase);
    }

    #[test]
    fn ground_request_without_group_by_or_output_defaults_to_chunk_hits() {
        let req: GroundRequest = serde_json::from_value(serde_json::json!({ "query": "q" }))
            .expect("a request from an older client still deserializes");
        assert_eq!(req.group_by, GroundGroupBy::Chunk);
        assert_eq!(req.output, GroundOutput::Hits);

        let req: GroundRequest = serde_json::from_value(serde_json::json!({
            "query": "q",
            "group_by": "page",
            "output": "counts"
        }))
        .expect("page grouping and counts output deserialize");
        assert_eq!(req.group_by, GroundGroupBy::Page);
        assert_eq!(req.output, GroundOutput::Counts);
    }

    #[test]
    fn status_report_decodes_across_daemon_versions() {
        let older = serde_json::json!({
            "per_task": [],
            "debt": "ok",
            "defer_count": 0,
            "watcher": {"events": 0, "reindexes": 0, "noop_reindexes": 0},
        });
        let mut report: ExtendedStatusReport =
            serde_json::from_value(older).expect("an older daemon's payload");
        assert!(report.missing_folders.is_empty());
        let empty = serde_json::to_value(&report).expect("encode an empty list");
        assert!(empty.get("missing_folders").is_none());

        report.missing_folders.push(MissingFolder {
            path: "/gone".to_owned(),
            corpora: vec!["wiki".to_owned()],
        });
        let newer = serde_json::to_value(&report).expect("encode the extended report");
        assert_eq!(newer["missing_folders"][0]["path"], "/gone");
        let legacy: StatusReport =
            serde_json::from_value(newer.clone()).expect("old clients ignore new fields");
        assert_eq!(legacy.debt, DebtLevel::Ok);
        let current: ExtendedStatusReport = serde_json::from_value(newer).expect("new client");
        assert_eq!(current.missing_folders, report.missing_folders);
    }

    #[test]
    fn build_id_overrides_the_package_version() {
        assert_eq!(
            build_identity(Some("0.0.0-experimental.345.1"), "0.11.1"),
            "0.0.0-experimental.345.1"
        );
    }

    #[test]
    fn missing_or_empty_build_id_falls_back_to_the_package_version() {
        assert_eq!(build_identity(None, "0.11.1"), "0.11.1");
        assert_eq!(build_identity(Some(""), "0.11.1"), "0.11.1");
    }
}
