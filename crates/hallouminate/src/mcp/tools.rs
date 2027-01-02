//! Proxies stateful MCP tools through the local daemon.
//! Read batches use one RPC per item; write batches use one ordered daemon RPC.
//! The daemon owns the LanceDB ground directory and per-corpus mutation locks.
//!
//! When the daemon is unreachable (e.g. no `hallouminate daemon` running),
//! tool calls return JSON-RPC `-32603 internal_error` with the documented
//! "daemon unavailable" hint instead of silently opening a local LanceDB
//! handle — that fallback is exactly the multi-process race the daemon is
//! built to remove.

use rmcp::handler::server::common::FromContextPart;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorCode, ErrorData, ServerCapabilities, ServerConfig,
};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use hallouminate_daemon::oplog::{Client, ClientCall, OpLog, Outcome};
use hallouminate_daemon::{
    AddMarkdownBatchResult, AddMarkdownItem, AddMarkdownRequest, AddMarkdownResult,
    BacklinksRequest, BacklinksResult, CorpusStatsResult, DaemonClient, DaemonRequest,
    DaemonRequestPayload, DaemonResponse, DaemonRpcError, DeleteMarkdownRequest,
    DeleteMarkdownResult, ErrorKind, GroundRequest, GroundResult, IndexRequest, LineRange,
    ListCorporaResult, ListFilesRequest, ListFilesResult, ListTreeRequest, ListTreeResult,
    Position, ReadMarkdownRequest, ReadMarkdownResult, client_for,
};

use hallouminate_domain::footnotes::{FootnoteMode, apply_footnote_mode};
use hallouminate_domain::ground::{GroundGroupBy, GroundMatch, GroundOutput};

const SERVER_INSTRUCTIONS: &str = "\
Hallouminate serves per-repository markdown wikis for semantic search. Each \
`[[repository]]` entry derives a `repo:{name}:wiki` corpus at \
`<repo>/.hallouminate/wiki/`. The wiki holds cross-session knowledge: \
architecture, conventions, gotchas, and the reasons for a design.

Every tool call requires `cwd`: the absolute path of your ACTIVE CHECKOUT \
(the worktree or workspace you work in), not the directory where the harness \
started. A missing, relative, or nonexistent `cwd` fails the call.

# Consumer loop

1. In a repository with a wiki, call `ground` for the area you will change \
before the first edit. Also ground before a design decision or to learn why \
an existing design was chosen.
2. Make one `ground` call per question by default. Retry once with backoff \
if `error.data.retryable` is `true`, or once missing index coverage has been restored. \
Use topic terms in the wiki's vocabulary, not a document title or a long research question.
3. Send independent queries as parallel calls in one turn.
4. Rank hits by file-level `score`. `structuredContent.docs` is a map keyed \
by absolute path, not in rank order. A key that ends with ` [<corpus>]` \
names a file that another corpus also returned; remove the label to get the path.
5. Before you rely on a hit, read the top hit in full with a file reader on \
its absolute path. For a text hit with a `path`, `read_markdown` with that \
`path` and `corpus` also works; in a multi-root corpus, confirm that its \
`absolute_path` names the same file as the hit.
6. Do not repeat a query with different wording; read the best hit instead. \
Leave `snippet_chars` unset unless a workflow specifies a snippet budget. \
If a snippet cuts off a claim, read the full hit.
7. An error that contains `hallouminate: not configured for this repo` is \
terminal. Do not retry it; skip grounding.
8. After you land on a page and before editing it, call `backlinks` to find \
the pages that build on it.

# Corpora

`ground` without `corpus` searches every corpus and fuses one ranking. The \
wiki of the repository that contains `cwd` wins score ties, and each hit \
names its corpus. The other read tools default to that wiki. Write tools \
(`add_markdown`, `delete_markdown`) require `corpus`. `list_corpora` names \
every corpus; `list_tree` shows the layout of a wiki. The filesystem is the \
source of truth; run `index` after edits made outside hallouminate.

# Authoring (REQUIRED for `add_markdown`)

The `add_markdown` description holds the full rules. In short: ONE TOPIC PER \
FILE. FIRST NON-BLANK LINE IS H1 (after the frontmatter, if any). OPEN EACH NEW \
TOPIC PAGE WITH FRONTMATTER so that search finds it: `title` (same text as \
the H1), `description` (one sentence with the conclusion), `tags` (search \
words that the text does not use), and `type` (such as Concept or Decision). \
Do not add these keys to old pages, `index.md` or `log.md`. FILE STEM \
MATCHES THE SLUG (kebab case). LEAD WITH THE CONCLUSION. Cite non-obvious \
claims with `[^N]` footnotes. Call `read_markdown` before `overwrite: true`. \
The daemon keeps the link list of each ancestor `index.md` between \
`<!-- HALLOUMINATE:INDEX-START -->` and `<!-- HALLOUMINATE:INDEX-END -->`.
";

/// Build a `CallToolResult` with both a human-readable text content block
/// and a `structured_content` JSON payload. `CallToolResult` is
/// `#[non_exhaustive]` in `rmcp`, so we must construct via the provided
/// `success(...)` constructor then mutate public fields.
fn tool_ok(text: String, structured: serde_json::Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(structured);
    result
}

/// Render an `IndexReport` as one summary line per corpus. Each skipped
/// unreadable file follows its corpus line, so the caller does not have to
/// find skipped files by elimination.
fn index_summary(report: &hallouminate_daemon::IndexReport) -> String {
    use std::fmt::Write as _;

    let mut summary = String::new();
    for hallouminate_daemon::CorpusReport {
        name,
        files_upserted,
        files_touched,
        files_deleted,
        files_skipped_empty: _,
        files_skipped_unreadable,
        skipped_unreadable,
        chunks_inserted,
        embeddings_inserted: _,
    } in &report.corpora
    {
        if !summary.is_empty() {
            summary.push('\n');
        }
        let _ = write!(
            summary,
            "{name}: upserted={files_upserted} touched={files_touched} deleted={files_deleted} unreadable={files_skipped_unreadable} chunks+={chunks_inserted}"
        );
        for hallouminate_daemon::SkippedFileReport { path, reason } in skipped_unreadable {
            let _ = write!(summary, "\n  skipped {path}: ");
            match reason {
                hallouminate_daemon::SkippedFileReason::UnsupportedFormat => {
                    summary.push_str("unsupported format");
                }
                hallouminate_daemon::SkippedFileReason::ExtractionFailed { error } => {
                    let error = hallouminate_domain::search::collapse_whitespace(error);
                    let _ = write!(summary, "extraction failed: {error}");
                }
            }
        }
        let unnamed = files_skipped_unreadable.saturating_sub(skipped_unreadable.len());
        if unnamed > 0 {
            let _ = write!(summary, "\n  and {unnamed} more unreadable files");
        }
    }
    summary
}

/// Render a `TreeNode` as an indented ASCII outline — subdirs first, then
/// files, with one entry per line and two-space indents per depth level.
/// Mirrors the structured tree for clients that only want the text block.
fn render_tree_outline(
    node: &hallouminate_domain::corpus::TreeNode,
    depth: usize,
    out: &mut String,
) {
    let indent = "  ".repeat(depth);
    let label = if node.path.is_empty() {
        ".".to_string()
    } else {
        Path::new(&node.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&node.path)
            .to_string()
    };
    out.push_str(&format!("{indent}{label}/\n"));
    for sub in &node.subdirs {
        render_tree_outline(sub, depth + 1, out);
    }
    let file_indent = "  ".repeat(depth + 1);
    for f in &node.files {
        let name = Path::new(&f.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&f.path);
        out.push_str(&format!("{file_indent}{name}\n"));
    }
}

/// Render file content with 1-based line-number gutters, `cat -n` style:
/// a right-aligned line number, a tab, then the line. Used only for the
/// human-readable text block; the structured payload stays verbatim.
fn number_lines(content: &str) -> String {
    let mut out = String::new();
    for (number, line) in content.lines().enumerate() {
        out.push_str(&format!("{:>6}\t{}\n", number + 1, line));
    }
    out
}

fn render_corpus_stats_text(result: &CorpusStatsResult) -> String {
    let mut text = format!(
        "corpus: {}\nindexed_files: {}\ntotal_chunks: {}\nlast_indexed_ms: {}\nunindexed_files: {}",
        result.corpus,
        result.indexed_files,
        result.total_chunks,
        result
            .last_indexed_ms
            .map_or("null".to_string(), |ms| ms.to_string()),
        result.unindexed_files,
    );
    if !result.warnings.is_empty() {
        text.push_str("\nwarnings:");
        for warning in &result.warnings {
            text.push_str("\n- ");
            text.push_str(warning);
        }
    }
    text
}

fn render_add_markdown(response: &AddMarkdownResult) -> String {
    let mut text = format!(
        "wrote {} and refreshed corpus {}",
        response.path, response.corpus
    );
    if !response.warnings.is_empty() {
        text.push_str("\n\nlint warnings (advisory, file was written as-is):");
        for warning in &response.warnings {
            text.push_str(&format!("\n- {warning}"));
        }
    }
    text
}

fn batch_item(
    index: usize,
    path: &str,
    outcome: Result<(String, serde_json::Value), ErrorData>,
) -> (String, serde_json::Value) {
    match outcome {
        Ok((text, result)) => (
            format!("[{index}] {path}\n{text}"),
            serde_json::json!({ "index": index, "path": path, "result": result }),
        ),
        Err(error) => (
            format!(
                "[{index}] {path}\nerror {}: {}",
                error.code.0, error.message
            ),
            serde_json::json!({ "index": index, "path": path, "error": error }),
        ),
    }
}

fn validate_batch_count(count: usize) -> Result<(), ErrorData> {
    if !(1..=20).contains(&count) {
        return Err(invalid_params("items must contain 1–20 entries"));
    }
    Ok(())
}

fn map_batch_write_error(error: anyhow::Error) -> ErrorData {
    if error.downcast_ref::<DaemonRpcError>().is_some() {
        return map_daemon_err(error);
    }
    let mut error = map_daemon_err(error);
    error.message = format!(
        "Batch completion is uncertain; inspect files before retrying. No automatic retry or rollback occurred. {}",
        error.message,
    ).into();
    error
}

fn internal_error(msg: impl Into<String>) -> ErrorData {
    ErrorData::internal_error(msg.into(), None)
}

/// Serialize a daemon response into the `structuredContent` JSON payload,
/// mapping a serializer failure to a `-32603 internal_error`. A failure here
/// means a daemon result type produced non-JSON-representable data, which is a
/// server fault, not caller input.
fn to_structured<T: Serialize>(v: &T) -> Result<serde_json::Value, ErrorData> {
    serde_json::to_value(v).map_err(|e| internal_error(e.to_string()))
}

/// JSON-RPC -32602: surface caller-supplied input failures (bad corpus name,
/// unsafe path, missing required argument) distinctly from server faults so
/// MCP clients can route them as user errors instead of retries.
fn invalid_params(msg: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(msg.into(), None)
}

/// JSON-RPC `-32603` carrying `data: {"retryable": true}`: the daemon
/// classified the failure as safe to retry (an RPC deadline expired, or a
/// bounded backpressure wait timed out). The code stays `-32603` because a
/// transient server-side stall is a server fault, not caller input; the
/// `data` member is JSON-RPC's designated slot for machine-readable extras,
/// so clients pattern on `data.retryable` instead of a bespoke error-code
/// constant or message text.
fn retryable_error(msg: impl Into<String>) -> ErrorData {
    ErrorData::new(
        ErrorCode::INTERNAL_ERROR,
        msg.into(),
        Some(serde_json::json!({ "retryable": true })),
    )
}

/// Open a `DaemonClient` for one tool call, surfacing a clear
/// "daemon unavailable" error if the socket is missing. The MCP server is
/// long-lived but the daemon may not be, so we dial per-call instead of
/// caching a client across requests. Production callers go through
/// `daemon_socket_path()` (which respects `HALLOUMINATE_SOCKET`); the env
/// is the only override hook the MCP transport needs.
async fn daemon_for_tool() -> Result<DaemonClient, ErrorData> {
    // ADR-002 reverses the old "do NOT auto-start the daemon from MCP" non-goal:
    // with idle-exit (ADR-001) a mid-session exit would strand every later tool
    // call, so client_for(None) self-heals by respawning the daemon once on
    // connect failure. A busy daemon keeps its retryable type for the caller.
    client_for(None).await.map_err(map_daemon_err)
}

/// Translate a daemon RPC error into the MCP transport's `ErrorData` shape.
/// Daemon `InvalidParams` becomes `-32602`, `Internal` becomes `-32603`,
/// `Retryable` becomes `-32603` + `data.retryable` (see [`retryable_error`]),
/// and transport / decode failures (already `anyhow::Error` by the time we
/// get here) collapse to `-32603` so MCP clients don't misinterpret a network
/// flake as a user error.
fn map_daemon_err(err: anyhow::Error) -> ErrorData {
    if let Some(rpc) = err.downcast_ref::<DaemonRpcError>() {
        return match rpc.kind {
            ErrorKind::InvalidParams => invalid_params(rpc.message.clone()),
            ErrorKind::Internal => internal_error(rpc.message.clone()),
            ErrorKind::Retryable => retryable_error(rpc.message.clone()),
        };
    }
    internal_error(format!("{err:#}"))
}

const MISSING_CWD_MESSAGE: &str = "cwd is required: pass the absolute path of your active checkout (the worktree or workspace directory you are working in), for example {\"cwd\": \"/abs/path/to/repo\", ...}";

/// Tool-call extractor that rejects a missing `cwd` before parameter
/// deserialization, so the caller sees [`MISSING_CWD_MESSAGE`] instead of
/// serde's first missing-field error. It only peeks at the arguments; each
/// tool still deserializes its own `Parameters`, whose schema keeps `cwd`
/// required.
struct RequireCwd;

impl<S> FromContextPart<ToolCallContext<'_, S>> for RequireCwd {
    fn from_context_part(context: &mut ToolCallContext<S>) -> Result<Self, ErrorData> {
        let has_cwd = context
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("cwd"))
            .is_some_and(|cwd| !cwd.is_null());
        if has_cwd {
            Ok(Self)
        } else {
            Err(invalid_params(MISSING_CWD_MESSAGE))
        }
    }
}

/// Validate and canonicalize a tool call's required `cwd` argument.
///
/// Rejects missing (see [`RequireCwd`]), empty, relative,
/// nonexistent, non-directory, and inaccessible values with an
/// invalid-parameter error. Runs before any config lookup or daemon
/// dispatch — there is no fallback (no MCP roots, no server-startup cwd, no
/// mutable session-wide directory) when `cwd` is invalid.
fn validate_cwd(cwd: &str) -> Result<PathBuf, ErrorData> {
    if cwd.is_empty() {
        return Err(invalid_params("cwd must not be empty"));
    }
    let path = Path::new(cwd);
    if !path.is_absolute() {
        return Err(invalid_params(format!(
            "cwd must be an absolute path, got {cwd:?}"
        )));
    }
    let metadata = std::fs::metadata(path)
        .map_err(|err| invalid_params(format!("cwd {cwd:?} is not accessible: {err}")))?;
    if !metadata.is_dir() {
        return Err(invalid_params(format!("cwd {cwd:?} is not a directory")));
    }
    std::fs::read_dir(path)
        .map_err(|err| invalid_params(format!("cwd {cwd:?} is not accessible: {err}")))?;
    std::fs::metadata(path.join("."))
        .map_err(|err| invalid_params(format!("cwd {cwd:?} is not accessible: {err}")))?;
    std::fs::canonicalize(path)
        .map_err(|err| invalid_params(format!("cwd {cwd:?} could not be canonicalized: {err}")))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroundParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Free-text query to embed and search against the index.
    pub query: String,
    /// Corpus to search. Omit it to search every effective corpus and fuse
    /// the results into one ranking. Set it to pin the search to one corpus,
    /// for example another repository's wiki or a `repo:{name}:corpus` source
    /// corpus.
    #[serde(default)]
    pub corpus: Option<String>,
    /// Max number of files in the rolled-up result.
    #[serde(default)]
    pub top_files: Option<usize>,
    /// Max chunks returned per file.
    #[serde(default)]
    pub chunks_per_file: Option<usize>,
    /// Internal raw-hit cap before per-file rollup.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Trim each chunk's snippet to N chars in both the outline and the
    /// structured response. Orthogonal to format selection.
    #[serde(default)]
    pub snippet_chars: Option<usize>,
    /// Controls footnote visibility in snippets. `include` (default) passes
    /// footnotes through verbatim; `exclude` strips definition blocks and
    /// inline `[^label]` markers; `only` returns just the definition lines.
    #[serde(default)]
    pub footnotes: FootnoteMode,
    /// Retrieval mode. `ranked` (default) is hybrid BM25, vector, and
    /// literal retrieval. `phrase` returns every chunk whose body text
    /// contains the whole query as a case-insensitive literal substring,
    /// ranked by occurrence count; use it for an exact URL or title.
    /// Punctuation and stopwords count literally, and each whitespace run
    /// counts as one space. The query must hold 1 to 512 characters and
    /// must not be only whitespace. A `phrase-truncated` warning means more
    /// chunks matched than the response holds.
    #[serde(default)]
    pub r#match: GroundMatch,
    /// Unit returned within each file. `chunk` (default) returns one entry
    /// per matched chunk. `page` returns one entry per PDF page (`page:N`
    /// breadcrumb): the best chunk of the page plus `chunk_count`, the
    /// number of matched chunks on that page. `chunks_per_file` then caps
    /// pages. Chunks without a page breadcrumb stay single entries.
    #[serde(default)]
    pub group_by: GroundGroupBy,
    /// Response shape. `hits` (default) returns ranked chunks with snippets.
    /// `counts` requires `match: "phrase"` and returns each matched file
    /// with `coverage: {chunks, pages}` and no chunks, snippets, summary, or
    /// keywords; it ignores `top_files`, `chunks_per_file`, and `limit`. It
    /// lists at most 2,000 files and adds a `counts-truncated` warning when
    /// more match.
    /// `paths` is a compact file locator for both match modes. It returns
    /// an empty `docs` and a `files` array in rank order; the response has
    /// no `files` field when no file matches. Each entry holds
    /// `rank` (1-based), corpus-relative `path` (absolute when two entries
    /// share a corpus and relative path), `corpus`, file `score`,
    /// `stale`, and the best chunk's `heading_path` and `line_range`. It
    /// has no summary, keywords, snippets, chunk ids, or provenance. It
    /// honors `top_files` and `limit`, and ignores `chunks_per_file`,
    /// `snippet_chars`, `footnotes`, and `group_by`. Use it to find files,
    /// then read relative paths with `read_markdown`; it rejects absolute
    /// paths.
    #[serde(default)]
    pub output: GroundOutput,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Optional corpus name; omit to index every configured corpus.
    #[serde(default)]
    pub corpus: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CorpusStatsParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus name; defaults to the wiki for the repo containing `cwd`.
    /// Required only when no default applies and multiple corpora are
    /// configured.
    #[serde(default)]
    pub corpus: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListCorporaParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListFilesParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus name; defaults to the wiki for the repo containing `cwd`.
    /// Required only when no default applies and multiple corpora are
    /// configured.
    #[serde(default)]
    pub corpus: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListTreeParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus name; defaults to the wiki for the repo containing `cwd`.
    /// Required only when no default applies and multiple corpora are
    /// configured.
    #[serde(default)]
    pub corpus: Option<String>,
}

/// Selects a single markdown write or an ordered batch.
#[derive(Debug, JsonSchema)]
#[schemars(untagged, extend("type" = "object", "required" = ["cwd", "corpus"]))]
pub enum AddMarkdownParams {
    /// Carries one markdown write.
    #[schemars(extend("not" = {"required": ["items"]}))]
    Single(AddMarkdownSingleParams),
    /// Carries ordered writes in one corpus.
    Batch(AddMarkdownBatchParams),
}

impl<'de> Deserialize<'de> for AddMarkdownParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.get("items").is_some() {
            reject_unknown_batch_fields(&value, &["cwd", "corpus", "items"])?;
            serde_json::from_value(value)
                .map(Self::Batch)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Single)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Rejects single-file fields in a batch envelope before the items are parsed.
///
/// The check does not depend on key order, so a mixed envelope always reports
/// `unknown field`, even when serde_json keeps the client's key order.
fn reject_unknown_batch_fields<E: serde::de::Error>(
    value: &serde_json::Value,
    allowed: &'static [&'static str],
) -> Result<(), E> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(E::unknown_field(key, allowed));
        }
    }
    Ok(())
}

/// Carries one to twenty ordered markdown writes in one corpus.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddMarkdownBatchParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    cwd: String,
    corpus: String,
    /// One to twenty writes, in order. Earlier successful writes remain after item errors.
    #[schemars(length(min = 1, max = 20))]
    items: Vec<AddMarkdownItemParams>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddMarkdownItemParams {
    path: String,
    content: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    under_heading: Option<String>,
    #[serde(default)]
    position: Position,
    #[serde(default)]
    replace_lines: Option<LineRange>,
    #[serde(default)]
    replace_match: Option<String>,
}

/// Selects a single markdown read or an ordered batch.
#[derive(Debug, JsonSchema)]
#[schemars(untagged, extend("type" = "object", "required" = ["cwd"]))]
pub enum ReadMarkdownParams {
    /// Carries one markdown read.
    #[schemars(extend("not" = {"required": ["items"]}))]
    Single(ReadMarkdownSingleParams),
    /// Carries reads with independent display settings.
    Batch(ReadMarkdownBatchParams),
}

impl<'de> Deserialize<'de> for ReadMarkdownParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.get("items").is_some() {
            reject_unknown_batch_fields(&value, &["cwd", "corpus", "items"])?;
            serde_json::from_value(value)
                .map(Self::Batch)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Single)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Carries one to twenty markdown reads with shared corpus selection.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadMarkdownBatchParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    cwd: String,
    #[serde(default)]
    corpus: Option<String>,
    /// One to twenty reads with independent display settings.
    #[schemars(length(min = 1, max = 20))]
    items: Vec<ReadMarkdownItemParams>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadMarkdownItemParams {
    path: String,
    #[serde(default)]
    line_numbers: bool,
    #[serde(default)]
    footnotes: FootnoteMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddMarkdownSingleParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus that owns the markdown file.
    pub corpus: String,
    /// Relative path under the corpus' single configured root. Writes require
    /// a single-root corpus — multi-root corpora are read- and search-only and
    /// reject `add_markdown`. The caller owns the directory structure and
    /// markdown shape — convention: `<slug>.md` or `<category>/<slug>.md`,
    /// first line `# Title`.
    pub path: String,
    /// Markdown bytes. Interpretation depends on the edit mode:
    /// - default (no edit-mode field): the WHOLE file.
    /// - `under_heading`: the FRAGMENT spliced into the section.
    /// - `replace_lines`: the replacement body for the line range.
    /// - `replace_match`: the replacement text for the matched substring.
    pub content: String,
    /// Replace an existing file. Applies to the WHOLE-FILE mode only; the
    /// three edit modes are inherently modify-in-place and ignore it.
    #[serde(default)]
    pub overwrite: bool,

    /// Section-splice: splice `content` under this heading's section instead of
    /// writing the whole file. Matched by rendered heading text (trimmed), at
    /// any level. Requires the file to already exist. Mutually exclusive with
    /// `replace_lines` and `replace_match`.
    #[serde(default)]
    pub under_heading: Option<String>,
    /// Where to splice within the section when `under_heading` is set. Default
    /// `append`. Ignored by the other modes.
    #[serde(default)]
    pub position: Position,
    /// Line-range replace: replace lines `{start, end}` (1-based, inclusive)
    /// with `content`. Requires the file to already exist. Mutually exclusive
    /// with `under_heading` and `replace_match`.
    #[serde(default)]
    pub replace_lines: Option<LineRange>,
    /// Text-match replace: replace the UNIQUE literal occurrence of this
    /// substring with `content`. 0 matches → not found; >1 → ambiguous; both
    /// rejected with InvalidParams. Requires the file to already exist.
    /// Mutually exclusive with `under_heading` and `replace_lines`.
    #[serde(default)]
    pub replace_match: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadMarkdownSingleParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus that owns the markdown file. Defaults to the wiki for the repo
    /// containing `cwd` when omitted.
    #[serde(default)]
    pub corpus: Option<String>,
    /// Relative path within the corpus, same shape as `add_markdown`. For a
    /// multi-root corpus it resolves against every configured root (first
    /// match wins), so a file searchable under `paths[1..]` is also readable.
    /// Symlinks are rejected.
    pub path: String,
    /// When true, render the human-readable text block with 1-based
    /// line-number gutters (`cat -n` style) so callers can cite and verify
    /// `path:line` ranges. The structured `content` stays verbatim. Defaults
    /// to false.
    #[serde(default)]
    pub line_numbers: bool,
    /// Controls footnote visibility in the text block. `include` (default)
    /// passes footnotes through verbatim; `exclude` strips definition blocks
    /// and inline `[^label]` markers; `only` returns just the definition lines.
    /// The structured `content` stays verbatim regardless of this setting.
    #[serde(default)]
    pub footnotes: FootnoteMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteMarkdownParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus that owns the markdown file.
    pub corpus: String,
    /// Relative path under the corpus' single configured root, same shape as
    /// `add_markdown`. Requires a single-root corpus — multi-root corpora are
    /// read- and search-only. Symlinks are rejected. Irreversible.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BacklinksParams {
    /// Absolute path of your active checkout (the worktree or workspace you
    /// work in), not the directory where the harness started.
    pub cwd: String,
    /// Corpus that owns the page. Defaults to the wiki for the repo
    /// containing `cwd`, same as `ground`.
    #[serde(default)]
    pub corpus: Option<String>,
    /// Relative path of the wiki page within the corpus whose backlinks are
    /// being resolved.
    pub path: String,
}

/// Long-lived MCP server handle. Every tool method dials the daemon over a
/// fresh `UnixStream` and writes one `client_call` row to `oplog`.
#[derive(Debug, Clone)]
pub struct HallouminateTools {
    // The `tool_router` field is read by `#[tool_handler]`-generated code
    // when dispatching `tools/call`; rustc's dead-code pass doesn't see the
    // macro expansion, so silence the warning here.
    #[allow(dead_code)]
    tool_router: ToolRouter<HallouminateTools>,
    oplog: OpLog,
}

#[tool_router]
impl HallouminateTools {
    pub fn new(oplog: OpLog) -> Self {
        Self {
            tool_router: Self::tool_router(),
            oplog,
        }
    }

    /// Runs one tool call. The `client_call` row takes `tool` as its `op`,
    /// starts before `body`, and finishes with the result of `body`.
    async fn call_tool(
        &self,
        tool: &str,
        corpus: Option<&str>,
        body: impl AsyncFnOnce(&mut ClientCall) -> Result<CallToolResult, ErrorData>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_tool_as(tool, tool, corpus, body).await
    }

    /// Like [`Self::call_tool`], for a tool whose row `op` differs from the
    /// tool name.
    async fn call_tool_as(
        &self,
        tool: &str,
        op: &str,
        corpus: Option<&str>,
        body: impl AsyncFnOnce(&mut ClientCall) -> Result<CallToolResult, ErrorData>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut call = ClientCall::start(&self.oplog, Client::Mcp, tool, op, corpus);
        let result = body(&mut call).await;
        finish_call(call, result)
    }

    /// Shared per-call preamble: validate the request's `cwd`, then dial the
    /// daemon. Every tool method opens with this before building its
    /// `DaemonRequest`. Validation happens before any daemon dispatch, and
    /// there is no fallback for an invalid `cwd` — no MCP roots, no startup
    /// cwd, no mutable session-wide directory.
    async fn tool_setup(
        &self,
        cwd: &str,
        call: &mut ClientCall,
    ) -> Result<(DaemonClient, PathBuf), ErrorData> {
        let cwd = validate_cwd(cwd)?;
        let client = match daemon_for_tool().await {
            Ok(client) => client,
            Err(error) => {
                call.unanswered(Outcome::Unavailable);
                return Err(error);
            }
        };
        call.ready();
        Ok((client, cwd))
    }

    #[tool(
        description = "Semantic search over markdown corpora. `content` is a ripgrep-style outline. `structuredContent.docs` maps absolute path to file hits with ranked chunks; each hit's `path` and `corpus` feed `read_markdown`, and `docs` is ordered by path, so rank by `score`. The default `score` is a reciprocal-rank-fusion (RRF) rank score, not a similarity; do not threshold on it. With no `corpus`, ground searches every effective corpus and fuses the results, and the wiki of the repository that holds `cwd` wins ties; pass `corpus` to pin one corpus. Inspect `warnings` before you treat zero hits as absence: `index-coverage`, `index-reconciliation`, and `lexical-fallback*` mean retrieval was incomplete. Defaults: top_files=5, chunks_per_file=2, limit=50; snippets cap at 240 chars, and `snippet_chars` trims them further. For exact lookups, PDF pages, or match counts, see the `match`, `group_by`, and `output` parameters.",
        annotations(
            // A queued catch-up refreshes only the server's own index, so the
            // tool stays read-only for hosts (Codex skips its approval prompt
            // only for read-only tools).
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn ground(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<GroundParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("ground", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Ground(GroundRequest {
                    query: params.query,
                    corpus: params.corpus,
                    top_files: params.top_files,
                    chunks_per_file: params.chunks_per_file,
                    limit: params.limit,
                    snippet_chars: params.snippet_chars,
                    footnote_mode: params.footnotes,
                    match_mode: params.r#match,
                    group_by: params.group_by,
                    output: params.output,
                }),
            );
            // `footnote_mode` rides the IPC request and the daemon filters each
            // chunk snippet in `roll_up`, so the response is already filtered,
            // trimmed, and rendered for every transport.
            let result: GroundResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let structured = to_structured(&result.response)?;
            Ok(tool_ok(result.outline, structured))
        })
        .await
    }

    #[tool(
        description = "Build or refresh the LanceDB index for one or all configured corpora. Returns a one-line summary per corpus in `content`, followed by one line per skipped unreadable file, and the per-corpus IndexReport in `structuredContent`. `skipped_unreadable` names at most 100 skipped files, each with a `reason` of `unsupported_format` or `extraction_failed`; `files_skipped_unreadable` is the exact count.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn index(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<IndexParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("index", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: params.corpus,
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            );
            let report: hallouminate_daemon::IndexReport = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let summary = index_summary(&report);
            let structured = to_structured(&report)?;
            Ok(tool_ok(summary, structured))
        })
        .await
    }

    #[tool(
        description = "List the corpus' files as a directory tree. `content` is an indented ASCII outline (subdirs first). `structuredContent` is { corpus, root: {path, absolute_path, files: [...], subdirs: [...]} } — recursive so an LLM can navigate progressively-disclosed wikis without reading every index.md. Defaults to the wiki for the repo containing `cwd` when `corpus` is omitted. `structuredContent.warnings` (omitted when empty) lists non-fatal notes such as `index-registration-conflict`; `content` repeats each one as a trailing `warning:` line. The call never changes user data. It can queue background indexing for an unregistered checkout, which refreshes only the server's own index, so `read_only_hint` is true and `idempotent_hint` is true.",
        annotations(
            // A queued catch-up refreshes only the server's own index, so the
            // tool stays read-only for hosts (Codex skips its approval prompt
            // only for read-only tools).
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn list_tree(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<ListTreeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("list_tree", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::ListTree(ListTreeRequest {
                    corpus: params.corpus,
                }),
            );
            let result: ListTreeResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let mut outline = String::new();
            render_tree_outline(&result.root, 0, &mut outline);
            for warning in &result.warnings {
                outline.push_str(&format!("warning: {warning}\n"));
            }
            let structured = to_structured(&result)?;
            Ok(tool_ok(outline, structured))
        })
        .await
    }

    #[tool(
        description = "List files currently visible in a corpus, honoring paths/globs/exclude rules. `content` is newline-separated relative paths. `structuredContent` is { files: [{path, absolute_path}, …] }. Paths are relative when the file lives under a configured corpus root, absolute otherwise. Defaults to the wiki for the repo containing `cwd` when `corpus` is omitted.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn list_files(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<ListFilesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("list_files", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::ListFiles(ListFilesRequest {
                    corpus: params.corpus,
                }),
            );
            let entries: ListFilesResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let mut text = String::new();
            for e in entries.iter() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(e.path.as_str());
            }
            let structured = serde_json::json!({ "files": &entries });
            Ok(tool_ok(text, structured))
        })
        .await
    }

    #[tool(
        description = "Write a markdown file under the corpus' single configured root, creating parent directories as needed, then refresh just that file's LanceDB rows. Alternatively pass items (1–20), sharing cwd and corpus, with each item's path, content, overwrite and edit fields. Never mix items with single-file fields. Batch results are ordered {results:[{index,path,result}|{index,path,error:{code,message,data?}}]}. Writes run sequentially; item errors do not undo successes or stop later items. Duplicate paths observe earlier writes. Other clients can interleave. Transport failures leave completion uncertain: inspect files before retrying; no automatic retry or rollback. Serialized batches must fit the 4 MiB IPC frame. Requires a single-root corpus — multi-root corpora are read- and search-only and reject writes. Atomic write, no-symlink-follow. Stores content verbatim — no markdown schema imposed. Returns advisory lint `warnings` (empty-destination links, empty mermaid blocks, heading-level jumps) without blocking or altering the write. For updates, call `read_markdown` first, then re-call with `overwrite=true`. For a targeted edit instead of a whole-file write, set exactly ONE of: `under_heading` (splice `content` into an existing heading's section; `position` = `append` (default, before the next same-or-higher heading) or `prepend` (right after the heading line)); `replace_lines` ({start, end}, 1-based inclusive, replace that line range with `content`); or `replace_match` (replace the unique literal occurrence of the given substring with `content`). All three require the file to already exist and ignore `overwrite`. Setting more than one is rejected. A missing/duplicate heading, an out-of-range line range, or a substring with zero or multiple matches is rejected with InvalidParams. Authoring rules (REQUIRED). ONE TOPIC PER FILE: the chunker splits on headings, so unrelated topics in one file rank together. FIRST NON-BLANK LINE IS H1: `# Topic Name`, after the closing `---` of the frontmatter, if any; the H1 is the breadcrumb root and the index gloss. FILE STEM MATCHES THE SLUG: \"Corpus walker\" → `corpus-walker.md`, lowercase kebab case, `.md` only. LEAD WITH THE CONCLUSION: cite code as `path:line` (`src/domain/corpus/walker.rs:42`), prefer concrete examples, and aim for 50-150 lines. OPEN EACH NEW TOPIC PAGE WITH FRONTMATTER: a `---` fence on line 1, key/value lines, then a closing `---`. Write `title` (same text as the H1), `description` (one sentence with the conclusion), `tags` (search words that the text does not use) and `type` (such as Concept or Decision), with `title`, `description` and each tag in double quotes. Do not add these keys to old pages, `index.md` or `log.md`. Optional keys: `status` (draft|stable|deprecated, case-insensitive), `owner`, `verified` (`{by: \"human:<id>\", at: \"<date>\"}`, only for a check that took place), `confidence`, `sources`. Unknown keys are ignored. Indexing strips the block, and citations keep the on-disk lines. A malformed block stays in the body with one advisory warning. INDEX LINKS: after each write or delete, the daemon refreshes the link list between `<!-- HALLOUMINATE:INDEX-START -->` and `<!-- HALLOUMINATE:INDEX-END -->` in each ancestor `index.md`, scaffolds a missing `index.md`, and keeps prose outside the markers; remove the markers to opt out. Link files as `[stem](./stem.md)` and directories as `[subdir/](./subdir/index.md)`. FOOTNOTES: put `[^N]` after each non-obvious claim (path, line, URL, version, or derived fact) and a matching `[^N]: src/app/daemon/server.rs:42` definition at the end of the file; `read_markdown` with `footnotes: \"only\"` returns only the citations in its text block; `structuredContent.content` keeps the full body.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub async fn add_markdown(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<AddMarkdownParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let params = match params {
            AddMarkdownParams::Single(params) => params,
            AddMarkdownParams::Batch(params) => {
                let corpus = Some(params.corpus.clone());
                return self
                    .call_tool_as(
                        "add_markdown",
                        "add_markdown_batch",
                        corpus.as_deref(),
                        async move |call| self.add_markdown_batch(params, call).await,
                    )
                    .await;
            }
        };
        let corpus = Some(params.corpus.clone());
        self.call_tool("add_markdown", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                    corpus: params.corpus,
                    path: params.path,
                    content: params.content,
                    overwrite: params.overwrite,
                    under_heading: params.under_heading,
                    position: params.position,
                    replace_lines: params.replace_lines,
                    replace_match: params.replace_match,
                }),
            );
            let response: AddMarkdownResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let text = render_add_markdown(&response);
            let structured = to_structured(&response)?;
            Ok(tool_ok(text, structured))
        })
        .await
    }

    #[tool(
        description = "Read verbatim UTF-8 contents of a markdown file in a corpus. Alternatively pass items (1–20), sharing cwd and optional corpus, with each item's path, line_numbers and footnotes. Never mix items with single-file fields. Batch results are ordered {results:[{index,path,result}|{index,path,error:{code,message,data?}}]}, with labeled text per item. Item errors do not stop later reads. `content` is the full file text; `structuredContent` is { corpus, path, absolute_path, content, bytes }. Symlinks are rejected. Returns the on-disk text, not the indexed/chunked view — call `ground` for semantic search. `path` is a corpus-relative filename without citation suffixes such as `:12` or `:12-30`. `line_numbers` only affects display; it does not select a line range. Set `line_numbers: true` to render the text block with `cat -n`-style line-number gutters for citing `path:line`; the structured `content` stays verbatim.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn read_markdown(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<ReadMarkdownParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let params = match params {
            ReadMarkdownParams::Single(params) => params,
            ReadMarkdownParams::Batch(params) => {
                let corpus = params.corpus.clone();
                return self
                    .call_tool("read_markdown", corpus.as_deref(), async move |call| {
                        self.read_markdown_batch(params, call).await
                    })
                    .await;
            }
        };
        let corpus = params.corpus.clone();
        self.call_tool("read_markdown", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                    corpus: params.corpus,
                    path: params.path,
                }),
            );
            let response: ReadMarkdownResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let structured = to_structured(&response)?;
            let body = apply_footnote_mode(&response.content, params.footnotes);
            let text = if params.line_numbers {
                number_lines(&body)
            } else {
                body
            };
            Ok(tool_ok(text, structured))
        })
        .await
    }

    #[tool(
        description = "Unlink a markdown file from the corpus' single configured root and prune its rows from the LanceDB index. Requires a single-root corpus — multi-root corpora are read- and search-only. Irreversible. Symlinks are rejected. `content` is a one-line summary; `structuredContent` is { corpus, path, absolute_path, file_ref }.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn delete_markdown(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<DeleteMarkdownParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = Some(params.corpus.clone());
        self.call_tool("delete_markdown", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::DeleteMarkdown(DeleteMarkdownRequest {
                    corpus: params.corpus,
                    path: params.path,
                }),
            );
            let response: DeleteMarkdownResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let text = format!("deleted {} from corpus {}", response.path, response.corpus);
            let structured = to_structured(&response)?;
            Ok(tool_ok(text, structured))
        })
        .await
    }

    #[tool(
        description = "Return index health statistics for one corpus: how many files are indexed, \
                      total chunk row count, the newest index timestamp (ms since epoch, null when \
                      the corpus has never been indexed), and how many on-disk files matching the \
                      corpus globs have not yet been indexed. It also reports advisory warnings for \
                      zero-match include and exclude patterns and for registration conflicts \
                      such as `index-registration-conflict`. Corpus selection follows the same \
                      default resolution as `list_files`. It never waits for the cold-start \
                      reconciliation. The call never changes user data. It can queue background \
                      indexing for an unregistered checkout, which refreshes only the server's own index, so `read_only_hint` is true and \
                      `idempotent_hint` is true. `structuredContent` is \
                      { corpus, indexed_files, total_chunks, last_indexed_ms, unindexed_files, warnings }.",
        annotations(
            // A queued catch-up refreshes only the server's own index, so the
            // tool stays read-only for hosts (Codex skips its approval prompt
            // only for read-only tools).
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn corpus_stats(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<CorpusStatsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("corpus_stats", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::CorpusStats {
                    corpus: params.corpus,
                },
            );
            let result: CorpusStatsResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let text = render_corpus_stats_text(&result);
            let structured = to_structured(&result)?;
            Ok(tool_ok(text, structured))
        })
        .await
    }

    #[tool(
        description = "List corpora configured in the hallouminate config file, including derived `repo:{name}:wiki` / `repo:{name}:corpus` entries from `[[repository]]` declarations. `content` is newline-separated corpus names; `structuredContent` is { corpora: [{name, paths}, …] }. Run `hallouminate config validate` for a richer summary.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn list_corpora(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<ListCorporaParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus: Option<String> = None;
        self.call_tool("list_corpora", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let entries: ListCorporaResult = client
                .call_logged(
                    DaemonRequest::new(cwd, DaemonRequestPayload::ListCorpora),
                    call,
                )
                .await
                .map_err(map_daemon_err)?;
            let names = entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let structured = serde_json::json!({ "corpora": &entries });
            Ok(tool_ok(names, structured))
        })
        .await
    }

    #[tool(
        description = "Return corpus-relative paths of every page that links to the given page via a `[[wikilink]]`. `structuredContent` is { corpus, path, backlinks }; `content` is a newline-joined list of backlink paths, or a message noting there are none.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn backlinks(
        &self,
        _cwd: RequireCwd,
        Parameters(params): Parameters<BacklinksParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let corpus = params.corpus.clone();
        self.call_tool("backlinks", corpus.as_deref(), async move |call| {
            let (client, cwd) = self.tool_setup(&params.cwd, call).await?;
            let req = DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Backlinks(BacklinksRequest {
                    corpus: params.corpus,
                    path: params.path,
                }),
            );
            let response: BacklinksResult = client
                .call_logged(req, call)
                .await
                .map_err(map_daemon_err)?;
            let structured = to_structured(&response)?;
            let text = if response.backlinks.is_empty() {
                format!("no backlinks found for {}", response.path)
            } else {
                response.backlinks.join("\n")
            };
            Ok(tool_ok(text, structured))
        })
        .await
    }
}

impl HallouminateTools {
    async fn read_markdown_batch(
        &self,
        params: ReadMarkdownBatchParams,
        call: &mut ClientCall,
    ) -> Result<CallToolResult, ErrorData> {
        let ReadMarkdownBatchParams { cwd, corpus, items } = params;
        validate_batch_count(items.len())?;
        let (client, cwd) = self.tool_setup(&cwd, call).await?;
        let mut results = Vec::with_capacity(items.len());
        let mut texts = Vec::with_capacity(items.len());
        for (
            index,
            ReadMarkdownItemParams {
                path,
                line_numbers,
                footnotes,
            },
        ) in items.into_iter().enumerate()
        {
            let response = client
                .call_logged::<ReadMarkdownResult>(
                    DaemonRequest::new(
                        cwd.clone(),
                        DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                            corpus: corpus.clone(),
                            path: path.clone(),
                        }),
                    ),
                    call,
                )
                .await
                .map_err(map_daemon_err);
            let outcome = response.and_then(|response| {
                let structured = to_structured(&response)?;
                let body = apply_footnote_mode(&response.content, footnotes);
                let text = if line_numbers {
                    number_lines(&body)
                } else {
                    body
                };
                Ok((text, structured))
            });
            let (text, result) = batch_item(index, &path, outcome);
            texts.push(text);
            results.push(result);
        }
        call.settle(Outcome::Ok);
        Ok(tool_ok(
            texts.join("\n\n"),
            serde_json::json!({ "results": results }),
        ))
    }

    async fn add_markdown_batch(
        &self,
        params: AddMarkdownBatchParams,
        call: &mut ClientCall,
    ) -> Result<CallToolResult, ErrorData> {
        let AddMarkdownBatchParams { cwd, corpus, items } = params;
        validate_batch_count(items.len())?;
        let mut paths = Vec::with_capacity(items.len());
        let mut requests = Vec::with_capacity(items.len());
        for AddMarkdownItemParams {
            path,
            content,
            overwrite,
            under_heading,
            position,
            replace_lines,
            replace_match,
        } in items
        {
            let selectors = usize::from(under_heading.is_some())
                + usize::from(replace_lines.is_some())
                + usize::from(replace_match.is_some());
            if selectors > 1 {
                return Err(invalid_params(
                    "set at most one of under_heading / replace_lines / replace_match",
                ));
            }
            paths.push(path.clone());
            requests.push(AddMarkdownItem {
                path,
                content,
                overwrite,
                under_heading,
                position,
                replace_lines,
                replace_match,
            });
        }
        let (client, cwd) = self.tool_setup(&cwd, call).await?;
        let response: AddMarkdownBatchResult = client
            .call_logged(
                DaemonRequest::new(
                    cwd,
                    DaemonRequestPayload::AddMarkdownBatch {
                        corpus,
                        items: requests,
                    },
                ),
                call,
            )
            .await
            .map_err(map_batch_write_error)?;
        if response.results.len() != paths.len() {
            return Err(internal_error(
                "Batch completion is uncertain: daemon returned an incorrect result count; inspect files before retrying.",
            ));
        }
        let mut results = Vec::with_capacity(paths.len());
        let mut texts = Vec::with_capacity(paths.len());
        for (index, (path, response)) in paths.into_iter().zip(response.results).enumerate() {
            let outcome = match response {
                DaemonResponse::Ok { result } => {
                    match serde_json::from_value::<AddMarkdownResult>(result.clone()) {
                        Ok(response) => Ok((render_add_markdown(&response), result)),
                        Err(error) => Err(internal_error(format!(
                            "Item completion is uncertain: invalid item response: {error}; inspect the file before retrying."
                        ))),
                    }
                }
                DaemonResponse::Err { kind, message } => {
                    tracing::debug!(
                        target: "hallouminate::client",
                        op = "add_markdown_batch",
                        item = index,
                        kind = ?kind,
                        "daemon returned an item error",
                    );
                    Err(map_daemon_err(DaemonRpcError { kind, message }.into()))
                }
            };
            let (text, result) = batch_item(index, &path, outcome);
            texts.push(text);
            results.push(result);
        }
        Ok(tool_ok(
            texts.join("\n\n"),
            serde_json::json!({ "results": results }),
        ))
    }
}

const REQUEST_ID_KEY: &str = "request_id";

/// Writes the `client_call` row of `call`, then adds its request id to the
/// structured payload of `result` or to the data of its error.
///
/// The row outcome follows the error code of `result`. An error replaces a
/// recorded `ok`. A recorded outcome that is not `ok` stays.
fn finish_call(
    call: ClientCall,
    result: Result<CallToolResult, ErrorData>,
) -> Result<CallToolResult, ErrorData> {
    let request_id = serde_json::Value::String(call.request_id().to_string());
    let fallback = match &result {
        Ok(_) => Outcome::Ok,
        Err(error) if error.code == ErrorCode::INVALID_PARAMS => Outcome::InvalidParams,
        Err(_) => Outcome::Internal,
    };
    call.finish(fallback);
    match result {
        Ok(mut result) => {
            if let Some(serde_json::Value::Object(structured)) = &mut result.structured_content {
                structured.insert(REQUEST_ID_KEY.to_owned(), request_id);
            }
            Ok(result)
        }
        Err(mut error) => {
            if let serde_json::Value::Object(data) = error
                .data
                .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            {
                data.insert(REQUEST_ID_KEY.to_owned(), request_id);
            }
            Err(error)
        }
    }
}

#[tool_handler]
impl ServerHandler for HallouminateTools {
    fn get_info(&self) -> ServerConfig {
        // `ServerConfig` and `Implementation` are both `#[non_exhaustive]` in
        // `rmcp`; construct via `Default::default()` and mutate the fields
        // we care about so we don't fight the crate's evolution constraints.
        let mut info = ServerConfig::default();
        info.server_info.name = env!("CARGO_PKG_NAME").into();
        info.server_info.version = env!("CARGO_PKG_VERSION").into();
        info.instructions = Some(SERVER_INSTRUCTIONS.to_string());
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }
}

#[cfg(test)]
mod tests {
    //! MCP-specific tests. The corpus-boundary helpers
    //! (`safe_relative_path`, `pick_corpus`, `ensure_corpus_allows_file`,
    //! `first_corpus_root`, `atomic_write_no_follow`, `list_corpus_files`)
    //! live in `hallouminate_domain::corpus` and are tested there once.
    //! Daemon RPC error mapping has its own contract — pin the JSON-RPC
    //! code each error variant maps to so a future refactor of the
    //! daemon's `ErrorKind` would have to deliberately update the test.

    use std::collections::BTreeSet;

    use hallouminate_domain::ground::warning_codes;

    use super::*;

    #[test]
    fn map_daemon_err_routes_invalid_params_to_minus_32602() {
        let err: anyhow::Error = DaemonRpcError::invalid_params("bad corpus name").into();
        let mapped = map_daemon_err(err);
        assert_eq!(mapped.code.0, -32602);
        assert!(mapped.message.contains("bad corpus name"));
    }

    #[test]
    fn map_daemon_err_routes_internal_to_minus_32603() {
        let err: anyhow::Error = DaemonRpcError::internal("disk on fire").into();
        let mapped = map_daemon_err(err);
        assert_eq!(mapped.code.0, -32603);
        assert!(mapped.message.contains("disk on fire"));
    }

    #[test]
    fn map_daemon_err_routes_retryable_to_minus_32603_with_retryable_data() {
        // A Retryable daemon error (RPC timeout, or a bounded backpressure
        // wait that expired) must be distinguishable by MCP clients without
        // parsing message text: same -32603 server-fault code, plus the
        // machine-readable `data.retryable` flag. Losing the flag silently
        // downgrades retryable stalls to terminal failures.
        let err: anyhow::Error = DaemonRpcError::retryable("hard-debt wait expired").into();
        let mapped = map_daemon_err(err);
        assert_eq!(mapped.code.0, -32603);
        assert!(mapped.message.contains("hard-debt wait expired"));
        assert_eq!(
            mapped.data,
            Some(serde_json::json!({ "retryable": true })),
            "retryable daemon errors must carry data.retryable = true",
        );
    }

    #[test]
    fn to_structured_maps_serialize_failure_to_internal_error() {
        // A type whose `Serialize` impl always errors must surface as a
        // -32603 internal_error, not panic or silently drop the structured
        // payload: a non-JSON-representable daemon result is a server fault.
        struct Unserializable;
        impl Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("nope"))
            }
        }
        let err = to_structured(&Unserializable).expect_err("serialize must fail");
        assert_eq!(err.code.0, -32603);
        assert!(err.message.contains("nope"));
    }

    #[test]
    fn map_daemon_err_routes_transport_failure_to_minus_32603() {
        // Anything that is not a DaemonRpcError (transport / decode failure
        // before we got a typed error envelope from the daemon) must NOT be
        // misinterpreted as a caller-input failure. JSON-RPC -32603 is
        // explicitly "internal error" for cases like this.
        let err: anyhow::Error = anyhow::anyhow!("daemon unavailable: socket missing");
        let mapped = map_daemon_err(err);
        assert_eq!(mapped.code.0, -32603);
        assert!(mapped.message.contains("daemon unavailable"));
    }

    #[test]
    fn number_lines_renders_cat_n_gutters() {
        // The gutter must be 6 chars wide, right-aligned, followed by a tab
        // and the original line. A regression in alignment would break an
        // agent's ability to parse `path:line` references from the output.
        let result = number_lines("foo\nbar");
        assert_eq!(result, "     1\tfoo\n     2\tbar\n");
    }

    #[test]
    fn number_lines_empty_input_produces_empty_output() {
        assert_eq!(number_lines(""), "");
    }

    #[test]
    fn corpus_stats_text_renders_structured_warnings() {
        let result = CorpusStatsResult {
            corpus: "wiki".to_string(),
            indexed_files: 1,
            total_chunks: 2,
            last_indexed_ms: None,
            unindexed_files: 3,
            warnings: vec![
                "include glob \"docs/**/*.md\" matched zero files".to_string(),
                "exclude glob \"tmp/**\" matched zero files".to_string(),
            ],
        };

        let text = render_corpus_stats_text(&result);
        for warning in &result.warnings {
            assert!(text.contains(warning), "text must include {warning:?}");
        }
        assert!(text.contains("warnings:"));
    }

    #[test]
    fn validate_cwd_rejects_empty() {
        let err = validate_cwd("").expect_err("empty cwd must be rejected");
        assert_eq!(err.code.0, -32602);
        assert!(err.message.contains("empty"));
    }

    #[test]
    fn validate_cwd_rejects_relative() {
        let err = validate_cwd("relative/dir").expect_err("relative cwd must be rejected");
        assert_eq!(err.code.0, -32602);
        assert!(err.message.contains("absolute"));
    }

    #[test]
    fn validate_cwd_rejects_nonexistent() {
        let err = validate_cwd("/no/such/hallouminate-test-dir")
            .expect_err("missing dir must be rejected");
        assert_eq!(err.code.0, -32602);
    }

    #[test]
    fn validate_cwd_rejects_non_directory() {
        let file = std::env::temp_dir().join("hallouminate-validate-cwd-test-file");
        std::fs::write(&file, b"not a dir").expect("write temp file");
        let err = validate_cwd(file.to_str().expect("utf8 path"))
            .expect_err("a file path is not a directory");
        assert_eq!(err.code.0, -32602);
        assert!(err.message.contains("directory"));
        std::fs::remove_file(&file).expect("cleanup temp file");
    }

    #[cfg(unix)]
    #[test]
    fn validate_cwd_rejects_inaccessible_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create temp directory");
        let path = dir.path();
        for mode in [0o000, 0o400] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("remove directory search permission");

            let err = validate_cwd(path.to_str().expect("utf8 path"))
                .expect_err("an inaccessible directory must be rejected");
            assert_eq!(err.code.0, -32602);
            assert!(err.message.contains("not accessible"));
        }

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("restore directory permissions");
    }

    #[test]
    fn validate_cwd_canonicalizes_valid_directory() {
        let dir = std::env::temp_dir();
        let resolved = validate_cwd(dir.to_str().expect("utf8 path")).expect("valid dir accepted");
        assert_eq!(resolved, dir.canonicalize().expect("canonicalize temp dir"));
    }

    #[test]
    fn index_summary_names_each_skipped_file_and_the_unnamed_rest() {
        let report = hallouminate_daemon::IndexReport {
            corpora: vec![hallouminate_daemon::CorpusReport {
                name: "docs".into(),
                files_upserted: 2,
                files_touched: 0,
                files_deleted: 0,
                files_skipped_empty: 0,
                files_skipped_unreadable: 3,
                skipped_unreadable: vec![
                    hallouminate_daemon::SkippedFileReport {
                        path: "/r/brief.html".into(),
                        reason: hallouminate_daemon::SkippedFileReason::UnsupportedFormat,
                    },
                    hallouminate_daemon::SkippedFileReport {
                        path: "/r/scan.pdf".into(),
                        reason: hallouminate_daemon::SkippedFileReason::ExtractionFailed {
                            error: "no text layer".into(),
                        },
                    },
                ],
                chunks_inserted: 7,
                embeddings_inserted: 7,
            }],
            warnings: Vec::new(),
        };
        assert_eq!(
            index_summary(&report),
            "docs: upserted=2 touched=0 deleted=0 unreadable=3 chunks+=7\n  skipped /r/brief.html: unsupported format\n  skipped /r/scan.pdf: extraction failed: no text layer\n  and 1 more unreadable files"
        );
    }

    #[test]
    fn index_summary_folds_a_multi_line_error_onto_one_line() {
        let report = hallouminate_daemon::IndexReport {
            corpora: vec![hallouminate_daemon::CorpusReport {
                name: "docs".into(),
                files_upserted: 0,
                files_touched: 0,
                files_deleted: 0,
                files_skipped_empty: 0,
                files_skipped_unreadable: 1,
                skipped_unreadable: vec![hallouminate_daemon::SkippedFileReport {
                    path: "/r/scan.pdf".into(),
                    reason: hallouminate_daemon::SkippedFileReason::ExtractionFailed {
                        error: "bad xref\n  at offset 12\r\n\tgave up".into(),
                    },
                }],
                chunks_inserted: 0,
                embeddings_inserted: 0,
            }],
            warnings: Vec::new(),
        };
        let summary = index_summary(&report);
        assert_eq!(summary.lines().count(), 2, "{summary}");
        assert!(
            summary
                .ends_with("skipped /r/scan.pdf: extraction failed: bad xref at offset 12 gave up"),
            "{summary}"
        );
    }

    #[test]
    fn index_tool_description_states_the_skip_cap() {
        let cap = hallouminate_domain::indexer::MAX_REPORTED_SKIPS.to_string();
        let description = HallouminateTools::index_tool_attr()
            .description
            .expect("index tool has a description");
        assert!(description.contains(&cap), "{description}");
    }

    const INSTRUCTIONS_MAX_CHARS: usize = 4_000;
    const CONSUMER_LOOP_MAX_END_CHARS: usize = 2_000;
    const CONSUMER_LOOP_HEADING: &str = "# Consumer loop";
    const AUTHORING_HEADING: &str = "# Authoring";

    #[test]
    fn server_instructions_fit_the_length_budget() {
        let length = SERVER_INSTRUCTIONS.chars().count();
        assert!(
            length <= INSTRUCTIONS_MAX_CHARS,
            "SERVER_INSTRUCTIONS is {length} chars; the budget is {INSTRUCTIONS_MAX_CHARS}"
        );
    }

    #[test]
    fn consumer_loop_leads_server_instructions() {
        let Some(loop_start) = SERVER_INSTRUCTIONS.find(CONSUMER_LOOP_HEADING) else {
            panic!("SERVER_INSTRUCTIONS has no `{CONSUMER_LOOP_HEADING}` section");
        };
        let body_start = loop_start + CONSUMER_LOOP_HEADING.len();
        let Some(body_len) = SERVER_INSTRUCTIONS[body_start..].find("\n# ") else {
            panic!("the consumer loop must end before a later section");
        };
        let loop_end = body_start + body_len;
        let loop_end_chars = SERVER_INSTRUCTIONS[..loop_end].chars().count();
        assert!(
            loop_end_chars <= CONSUMER_LOOP_MAX_END_CHARS,
            "the consumer loop ends at char {loop_end_chars}; the limit is {CONSUMER_LOOP_MAX_END_CHARS}"
        );
        let Some(authoring_start) = SERVER_INSTRUCTIONS.find(AUTHORING_HEADING) else {
            panic!("SERVER_INSTRUCTIONS has no `{AUTHORING_HEADING}` section");
        };
        assert!(
            loop_end <= authoring_start,
            "the consumer loop must come before the authoring section"
        );
        let body = &SERVER_INSTRUCTIONS[body_start..loop_end];
        let directives = [
            "one `ground` call per question by default",
            "Retry once with backoff if `error.data.retryable` is `true`",
            "once missing index coverage has been restored",
            "before the first edit",
            "Leave `snippet_chars` unset",
            "one turn",
            "`score`",
            "`read_markdown`",
            "` [<corpus>]`",
            "`absolute_path`",
            "Do not repeat a query",
        ];
        for directive in directives {
            assert!(
                body.contains(directive),
                "the consumer loop must state `{directive}`: {body}"
            );
        }
        let prefix = hallouminate_config::REPO_NOT_CONFIGURED_PREFIX;
        let contains_rule = format!("contains `{prefix}`");
        assert!(
            body.contains(&contains_rule),
            "the consumer loop must state `{contains_rule}`: {body}"
        );
        let prefix_rule = format!("starts with `{prefix}`");
        assert!(
            !body.contains(&prefix_rule),
            "the not-configured error carries a `config: ` prefix, so match a contained marker: {body}"
        );
    }

    #[test]
    fn required_authoring_rules_reach_authors() {
        let description = HallouminateTools::add_markdown_tool_attr()
            .description
            .expect("add_markdown tool has a description")
            .to_lowercase();
        let rules = [
            "one topic per file",
            "first non-blank line is h1",
            "file stem matches the slug",
            "lead with the conclusion",
            "`status`",
            "`owner`",
            "`verified`",
            "`confidence`",
            "`sources`",
            "`title`",
            "`description`",
            "`tags`",
            "`type`",
            "open each new topic page with frontmatter",
            "do not add these keys to old pages, `index.md` or `log.md`",
            "<!-- hallouminate:index-start -->",
            "<!-- hallouminate:index-end -->",
            "remove the markers",
            "[^n]",
        ];
        for rule in rules {
            assert!(
                description.contains(rule),
                "the add_markdown description must state `{rule}`"
            );
        }
        let instructions = SERVER_INSTRUCTIONS.to_lowercase();
        let headline_rules = [
            "one topic per file",
            "first non-blank line is h1",
            "open each new topic page with frontmatter",
            "file stem matches the slug",
            "lead with the conclusion",
            "[^n]",
        ];
        for rule in headline_rules {
            assert!(
                instructions.contains(rule),
                "the SERVER_INSTRUCTIONS authoring summary must state `{rule}`"
            );
        }
    }

    /// Backticked kebab-case tokens (`two-or-more-words`) in `text`.
    fn backticked_kebab_tokens(text: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for (index, span) in text.split('`').enumerate() {
            let is_code_span = index % 2 == 1;
            let is_kebab = span.contains('-')
                && span
                    .split('-')
                    .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_lowercase()));
            if is_code_span && is_kebab {
                found.insert(span.to_string());
            }
        }
        found
    }

    const GROUND_DESCRIPTION_MAX_CHARS: usize = 1_500;

    #[test]
    fn ground_description_stays_short_and_names_the_key_fields() {
        let description = HallouminateTools::ground_tool_attr()
            .description
            .expect("ground tool has a description");
        let length = description.chars().count();
        assert!(
            length <= GROUND_DESCRIPTION_MAX_CHARS,
            "ground description has {length} chars; the cap is {GROUND_DESCRIPTION_MAX_CHARS}"
        );
        for term in [
            "`warnings`",
            "`score`",
            "`read_markdown`",
            "`index-coverage`",
            "`index-reconciliation`",
        ] {
            assert!(description.contains(term), "missing {term}: {description}");
        }
        for code in backticked_kebab_tokens(&description) {
            assert!(
                warning_codes::ALL.contains(&code.as_str()),
                "ground description names unknown warning code `{code}`"
            );
        }
        for (index, span) in description.split('`').enumerate() {
            let is_code_span = index % 2 == 1;
            let Some(prefix) = span.strip_suffix('*') else {
                continue;
            };
            if !is_code_span {
                continue;
            }
            assert!(
                warning_codes::ALL
                    .iter()
                    .any(|code| code.starts_with(prefix)),
                "ground description names unknown warning code family `{span}`"
            );
        }
    }

    /// Lines of the `#### Warning codes` section in the MCP site page.
    fn site_warning_code_section() -> String {
        let page = include_str!("../../../../site/src/content/docs/mcp.md");
        let mut section = Vec::new();
        let mut inside = false;
        for line in page.lines() {
            if line.starts_with('#') {
                inside = line == "#### Warning codes";
                continue;
            }
            if inside {
                section.push(line);
            }
        }
        section.join("\n")
    }

    #[test]
    fn site_doc_documents_every_ground_warning_code() {
        let documented = backticked_kebab_tokens(&site_warning_code_section());
        let known: BTreeSet<String> = warning_codes::ALL
            .iter()
            .map(|code| (*code).to_string())
            .collect();
        assert_eq!(
            documented, known,
            "site/src/content/docs/mcp.md drifted from warning_codes::ALL"
        );
    }

    #[test]
    fn wiki_query_skill_lists_only_known_warning_codes() {
        let skill = include_str!("../../../../plugins/hallouminate/skills/wiki-query/SKILL.md");
        let warning_lines = skill
            .lines()
            .filter(|line| line.to_ascii_lowercase().contains("warning"))
            .collect::<Vec<_>>()
            .join("\n");
        let named = backticked_kebab_tokens(&warning_lines);
        assert!(!named.is_empty(), "SKILL.md names no warning codes");
        for code in &named {
            assert!(
                warning_codes::ALL.contains(&code.as_str()),
                "SKILL.md names unknown warning code `{code}`"
            );
        }
    }
}
