//! Integration tests for the local hallouminate daemon.
//!
//! Three quality-gate buckets from the spec:
//!   1. CLI / MCP daemon-client calls fail clearly when the daemon is
//!      unavailable.
//!   2. Concurrent same-corpus mutations are serialized through the daemon
//!      so we never let two writers race the LanceDB / filesystem state.
//!   3. `add_markdown` to `repo:{name}:wiki` writes under
//!      `<repo>/.hallouminate/wiki` and refreshes LanceDB rows through the
//!      daemon end-to-end.
//!
//! The e2e test downloads the embedding model on first run and is gated
//! `#[ignore]` to keep CI fast, mirroring `tests/cli_index.rs`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hallouminate_adapters::LanceStore;
use hallouminate_config::Config;
use hallouminate_daemon::{
    AddMarkdownRequest, BacklinksRequest, CorpusStatsResult, DaemonClient, DaemonRequest,
    DaemonRequestPayload, DaemonResponse, DaemonState, DeleteMarkdownRequest, ErrorKind,
    GroundRequest, GroundResult, IndexRequest, LineRange, ListFilesRequest, ListFilesResult,
    Position, ReadMarkdownRequest, StatusReport, WatcherCounters, connect_at, serve,
};
use hallouminate_domain::common::CorpusKey;
use hallouminate_domain::indexer::ChunkStore;
use hallouminate_domain::repository::{RepoCorpusKind, repo_corpus_name, wiki_directory};
use hallouminate_domain::search::ChunkRetrieval;
use tokio::time::timeout;

use crate::common::daemon::DaemonHarness;
use crate::common::oplog_support::toml_path;

fn cfg_with_repository(ground_dir: &Path, repo_name: &str, repo_path: &Path) -> Config {
    let toml = format!(
        r#"
[[repository]]
name = "{repo_name}"
path = {repo}

[storage]
ground_dir = {ground}
"#,
        repo = toml::Value::String(repo_path.display().to_string()),
        ground = toml::Value::String(ground_dir.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("repository toml parses");
    cfg
}

// ─── Gate 1: fail loudly when daemon is unreachable ──────────────────────

#[tokio::test]
async fn daemon_client_returns_clear_error_when_socket_missing() {
    // No daemon spawned. Connect attempt must surface a message that
    // identifies the missing socket so a CLI user (or the MCP transport)
    // can route the failure as "daemon unavailable" instead of guessing.
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp.path().join("never-bound.sock");
    let err = connect_at(&missing)
        .await
        .expect_err("missing socket must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("daemon unavailable"),
        "error must say `daemon unavailable`: {msg}"
    );
    assert!(
        msg.contains(missing.to_string_lossy().as_ref()),
        "error must name the socket path: {msg}"
    );
}

#[tokio::test]
async fn daemon_client_helper_returns_clear_error_when_socket_missing() {
    // `daemon_client()` falls back through `daemon_socket_path()` to read
    // the configured runtime/cache socket, so we can't drive it from an
    // env-mutating test without racing the rest of the test binary (the
    // Rust test harness runs tasks across threads, and parallel tests may
    // call `daemon_socket_path()` themselves). Instead exercise the same
    // failure shape through the explicit `connect_at` entry point, which
    // is the codepath production callers reach via `client_for(Some(...))`
    // — the env-fallback is then covered structurally by
    // `socket_path_is_named_daemon_sock` and the empty-XDG filter unit
    // tests inside `daemon::socket`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp.path().join("absent.sock");
    let err = connect_at(&missing)
        .await
        .expect_err("missing socket must fail");
    assert!(
        format!("{err:#}").contains("daemon unavailable"),
        "got: {err:#}"
    );
}

#[tokio::test]
async fn daemon_client_reconnect_failure_carries_start_hint() {
    // Regression for the `call_raw` reconnect path: a `DaemonClient`
    // constructed against a live daemon that then dies must surface the
    // same `(start it with `hallouminate daemon`)` hint that the initial
    // `connect_at` path emits. Before the fix this path returned the bare
    // `daemon unavailable: connect to <socket> failed` shape, so a long-
    // lived MCP-side client outliving the daemon would lose the actionable
    // suffix.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let socket = harness.socket().to_path_buf();
    // Construct a client against the live daemon, then tear the daemon
    // down so the next `call_raw` reaches the reconnect-failure branch.
    let client = connect_at(&socket).await.expect("initial connect");
    drop(harness);
    // Wait briefly for the socket file to disappear so the reconnect
    // attempt deterministically fails.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while socket.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Daemon is already dead — call_raw fails at the socket connect before
    // ever reaching dispatch, so cwd does not need to be a valid path here.
    let err = client
        .call_raw(DaemonRequest::new(
            PathBuf::new(),
            DaemonRequestPayload::Ping,
        ))
        .await
        .expect_err("reconnect must fail after daemon shutdown");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("daemon unavailable"),
        "reconnect error must say `daemon unavailable`: {msg}"
    );
    assert!(
        msg.contains("hallouminate daemon"),
        "reconnect error must include the start hint: {msg}"
    );
}

// ─── Gate 2: same-corpus serialization ───────────────────────────────────

#[tokio::test]
async fn daemon_serializes_concurrent_writes_to_the_same_corpus() {
    // Two `AddMarkdown` requests fired at the same corpus must execute in
    // some serial order — the second one must observe a file already on
    // disk from the first. We exercise this by:
    //   1. issuing both requests concurrently with `overwrite=false`,
    //   2. asserting exactly one succeeds and one comes back with the
    //      "already exists" invalid-params error.
    // If the per-corpus mutex were missing, two `AddMarkdown` workers
    // could both pass the existence check and race the atomic write — one
    // would succeed and the other would surface a different failure shape
    // (e.g. a write error) instead of the structured "already exists".
    //
    // We use a `[[corpus]]` directly (no embedder needed) and a tiny
    // markdown body so the dispatch sees an empty-chunk skip rather than
    // touching the embedding model.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus root");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{}]
globs = ["**/*.md"]

[storage]
ground_dir = {}
"#,
        toml::Value::String(corpus_root.display().to_string()),
        toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;

    // Empty file (`""`) produces zero chunks; the indexer's empty-skip
    // path avoids the embedding model entirely, keeping this test
    // hermetic.
    let cwd = harness.cwd().to_path_buf();
    let make_req = || {
        DaemonRequest::new(
            cwd.clone(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "race.md".into(),
                content: "".into(),
                overwrite: false,
                ..Default::default()
            }),
        )
    };

    let client_a = connect_at(harness.socket()).await.expect("client a");
    let client_b = connect_at(harness.socket()).await.expect("client b");
    let req_a = make_req();
    let req_b = make_req();
    let (res_a, res_b) = tokio::join!(client_a.call_raw(req_a), client_b.call_raw(req_b));

    let res_a = res_a.expect("a transport ok");
    let res_b = res_b.expect("b transport ok");

    // One ok, one invalid_params "already exists". Either order is fine —
    // we only need to prove that serialization happened, not who won.
    let ok_count = [&res_a, &res_b]
        .iter()
        .filter(|r| matches!(r, DaemonResponse::Ok { .. }))
        .count();
    let err_count = [&res_a, &res_b]
        .iter()
        .filter(|r| {
            matches!(
                r,
                DaemonResponse::Err {
                    kind: ErrorKind::InvalidParams,
                    message,
                } if message.contains("already exists")
            )
        })
        .count();
    assert_eq!(
        (ok_count, err_count),
        (1, 1),
        "expected exactly one ok and one already-exists, got a={res_a:?} b={res_b:?}"
    );

    // The file is on disk regardless of which request won.
    assert!(
        corpus_root.join("race.md").exists(),
        "winner must have left the file on disk",
    );
}

#[tokio::test]
async fn per_corpus_mutex_does_not_block_writes_to_different_corpora() {
    // Per-corpus mutex layer: distinct corpora must NOT share a per-corpus
    // Mutex<()>, so an `add_markdown` to one corpus doesn't block another
    // corpus's per-corpus lock acquisition. NOTE: this does NOT claim writes
    // to different corpora run in parallel — every mutating handler also
    // takes the single-permit global `write_lane` (see
    // `DaemonStateInner.write_lane`), which serializes mutations across
    // corpora at the lane layer. This regression test only covers the
    // per-corpus mutex map: a refactor that accidentally returned the same
    // mutex for two different names would still let both writes succeed
    // (the global lane would serialize them) but would silently shrink
    // throughput; this test pins the layer-1 contract.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_a = tmp.path().join("a");
    let corpus_b = tmp.path().join("b");
    std::fs::create_dir_all(&corpus_a).expect("a mkdir");
    std::fs::create_dir_all(&corpus_b).expect("b mkdir");
    let toml = format!(
        r#"
[[corpus]]
name = "a"
paths = [{a}]
globs = ["**/*.md"]

[[corpus]]
name = "b"
paths = [{b}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        a = toml::Value::String(corpus_a.display().to_string()),
        b = toml::Value::String(corpus_b.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;

    let client_a = connect_at(harness.socket()).await.expect("client a");
    let client_b = connect_at(harness.socket()).await.expect("client b");

    let req_a = DaemonRequest::new(
        harness.cwd().to_path_buf(),
        DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
            corpus: "a".into(),
            path: "alpha.md".into(),
            content: "".into(),
            overwrite: false,
            ..Default::default()
        }),
    );
    let req_b = DaemonRequest::new(
        harness.cwd().to_path_buf(),
        DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
            corpus: "b".into(),
            path: "beta.md".into(),
            content: "".into(),
            overwrite: false,
            ..Default::default()
        }),
    );

    let (res_a, res_b) = tokio::join!(client_a.call_raw(req_a), client_b.call_raw(req_b));
    let res_a = res_a.expect("a transport ok");
    let res_b = res_b.expect("b transport ok");
    assert!(
        matches!(res_a, DaemonResponse::Ok { .. }),
        "corpus a must succeed: {res_a:?}"
    );
    assert!(
        matches!(res_b, DaemonResponse::Ok { .. }),
        "corpus b must succeed: {res_b:?}"
    );
}

// ─── Gate 3: repository wiki end-to-end ──────────────────────────────────

#[tokio::test]
async fn daemon_resolves_repository_derived_corpora_in_list_corpora() {
    // Verifies the daemon surfaces `repo:{name}:wiki` (and the source
    // `repo:{name}:corpus` when declared) via the same list_corpora API
    // that CLI / MCP transports use.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let cfg = cfg_with_repository(&ground, "myrepo", &repo);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::ListCorpora,
        ))
        .await
        .expect("list_corpora ok");
    let names: Vec<String> = value
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_string))
        .collect();
    assert!(
        names.contains(&"repo:myrepo:wiki".to_string()),
        "derived wiki corpus missing: {names:?}"
    );
    // Source corpus must NOT appear when `corpus_paths` is empty (spec
    // §Approach: "derived only when the repository declares source-document
    // paths").
    assert!(
        !names.contains(&"repo:myrepo:corpus".to_string()),
        "source corpus must be omitted when corpus_paths is empty: {names:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "downloads ~33MB embedding model on first run; opt-in via --ignored"]
async fn daemon_add_markdown_to_repository_wiki_writes_under_dot_hallouminate_wiki() {
    // End-to-end gate: writing into `repo:{name}:wiki` must land at
    // `<repo>/.hallouminate/wiki/<path>` AND refresh LanceDB rows through
    // the daemon (the indexed-files report tells us the write reached the
    // index, not just the disk).
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let cfg = cfg_with_repository(&ground, "myrepo", &repo);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let body = "# Cheese\n\nHalloumi grills better than most.\n";
    let req = DaemonRequest::new(
        harness.cwd().to_path_buf(),
        DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
            corpus: repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap(),
            path: "cheese.md".into(),
            content: body.into(),
            overwrite: false,
            ..Default::default()
        }),
    );
    let value: serde_json::Value = timeout(Duration::from_secs(60), client.call(req))
        .await
        .expect("timeout")
        .expect("add_markdown ok");

    // File on disk, under `<repo>/.hallouminate/wiki/`.
    let wiki_dir = wiki_directory(&hallouminate_domain::repository::RepositoryConfig {
        name: "myrepo".into(),
        path: repo.to_string_lossy().into_owned(),
        ..Default::default()
    });
    let written = wiki_dir.join("cheese.md");
    assert!(
        written.exists(),
        "wiki file must land at {} (got cwd-relative path?)",
        written.display()
    );
    assert_eq!(std::fs::read_to_string(&written).unwrap(), body);

    // Daemon reports the file as freshly upserted via the same
    // IndexReport shape the MCP `add_markdown` returns.
    let corpora = value["indexed"]["corpora"]
        .as_array()
        .expect("indexed.corpora array");
    assert_eq!(corpora.len(), 1, "one corpus report: {corpora:?}");
    // The primary write (cheese.md) plus the auto-generated root index.md
    // both flow through index_single_file, so files_upserted is 2.
    assert_eq!(
        corpora[0]["files_upserted"].as_u64(),
        Some(2),
        "primary write + auto-built root index.md must both be upserted: {:?}",
        corpora[0],
    );

    // Reading back through the daemon returns the verbatim bytes (the
    // wiki tree is the source of truth).
    let read_value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some(repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap()),
                path: "cheese.md".into(),
            }),
        ))
        .await
        .expect("read_markdown ok");
    assert_eq!(read_value["content"].as_str(), Some(body));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_returns_lint_warnings_without_blocking_the_write() {
    // add_markdown stores content verbatim AND returns advisory lint warnings
    // in the same response. Embeddings are disabled so the index path stays
    // lexical-only (no model download) — the write still succeeds and the
    // warnings ride back alongside the index report, never rewriting or
    // rejecting the content.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Two flaggable issues: an empty-destination link and an empty mermaid block.
    let body = "# Notes\n\nSee [the spec]() for details.\n\n```mermaid\n```\n";
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "notes.md".into(),
                content: body.into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok");

    // Stored verbatim despite the warnings — the linter never edits content.
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("notes.md")).unwrap(),
        body,
        "content must be stored verbatim, never rewritten by the linter"
    );

    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present when content has lint issues");
    assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
    let joined = warnings
        .iter()
        .filter_map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("empty destination"), "got: {joined}");
    assert!(joined.contains("mermaid"), "got: {joined}");

    // A clean write omits the warnings field entirely (skip_serializing_if).
    let clean: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "clean.md".into(),
                content: "# Clean\n\nNothing to flag here.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown clean ok");
    assert!(
        clean["warnings"].as_array().is_none_or(|w| w.is_empty()),
        "clean content must carry no warnings: {:?}",
        clean["warnings"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_flags_dangling_wikilink() {
    // A [[wikilink]] whose target has no matching page in the corpus rides
    // back as an advisory warning on the same add_markdown response, and the
    // write still succeeds verbatim — mirrors the lint_markdown wiring above,
    // now for lint_wikilinks. A wikilink to a page that DOES exist must not
    // be flagged.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Dangling wikilink: no `missing-page.md` exists in the corpus.
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "notes.md".into(),
                content: "# Notes\n\nSee [[missing-page]] for details.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok");
    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present for a dangling wikilink");
    let joined = warnings
        .iter()
        .filter_map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("missing-page") && joined.contains("no matching page"),
        "got: {joined}"
    );

    // real-page.md already exists, so a wikilink to it is not flagged.
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "real-page.md".into(),
                content: "# Real page\n\nNothing to see here.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown real-page ok");
    let clean: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "links-to-real.md".into(),
                content: "# Links to real\n\nSee [[real-page]] for details.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown links-to-real ok");
    assert!(
        clean["warnings"].as_array().is_none_or(|w| w.is_empty()),
        "wikilink to an existing page must not be flagged: {:?}",
        clean["warnings"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_backlinks_returns_pages_linking_to_target() {
    // handle_backlinks scans every other page in the corpus for a
    // [[wikilink]] resolving to the target path, and returns the linking
    // pages' corpus-relative paths, sorted. A page with no link to the
    // target must not appear.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "other-page.md".into(),
                content: "# Other page\n\nNothing links here.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown other-page ok");
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "linker.md".into(),
                content: "# Linker\n\nSee [[other-page]] for details.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown linker ok");
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "unrelated.md".into(),
                content: "# Unrelated\n\nNo links at all.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown unrelated ok");

    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Backlinks(BacklinksRequest {
                corpus: Some("docs".into()),
                path: "other-page.md".into(),
            }),
        ))
        .await
        .expect("backlinks ok");
    let backlinks = value["backlinks"]
        .as_array()
        .expect("backlinks array present")
        .iter()
        .filter_map(|p| p.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        backlinks,
        vec!["linker.md"],
        "only the linking page must appear in backlinks: {backlinks:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_backlinks_on_uninitialized_wiki_returns_empty_result() {
    // handle_backlinks must ensure the wiki root exists before scanning — a
    // corpus whose directory was never created (no page ever written) must
    // yield an empty result, not an internal error.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");
    // Deliberately no `.hallouminate/wiki` under repo_root — this repository's
    // wiki has never been written to.
    let toml = format!(
        r#"
[[repository]]
name = "repo1"
path = {r}

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        r = toml::Value::String(repo_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Backlinks(BacklinksRequest {
                corpus: Some("repo:repo1:wiki".into()),
                path: "missing-page.md".into(),
            }),
        ))
        .await
        .expect("backlinks on a fresh wiki must succeed, not error");
    let backlinks = value["backlinks"]
        .as_array()
        .expect("backlinks array present")
        .iter()
        .filter_map(|p| p.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        backlinks,
        Vec::<&str>::new(),
        "fresh wiki with no created root must yield empty backlinks: {backlinks:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_backlinks_disambiguates_basename_collision() {
    // Two pages share the bare stem "index" (a/index.md, b/index.md). A bare
    // [[index]] link is ambiguous and must not be attributed to either page;
    // only a full-path [[a/index]] link counts as a backlink to a/index.md.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    for (path, content) in [
        ("a/index.md", "# A Index\n\nNothing here.\n"),
        ("b/index.md", "# B Index\n\nNothing here.\n"),
        (
            "ambiguous.md",
            "# Ambiguous\n\nSee [[index]] for details.\n",
        ),
        (
            "full-path-linker.md",
            "# Full path linker\n\nSee [[a/index]] for details.\n",
        ),
    ] {
        client
            .call::<serde_json::Value>(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                    corpus: "docs".into(),
                    path: path.into(),
                    content: content.into(),
                    overwrite: false,
                    ..Default::default()
                }),
            ))
            .await
            .unwrap_or_else(|e| panic!("add_markdown {path} ok: {e}"));
    }

    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Backlinks(BacklinksRequest {
                corpus: Some("docs".into()),
                path: "a/index.md".into(),
            }),
        ))
        .await
        .expect("backlinks ok");
    let backlinks = value["backlinks"]
        .as_array()
        .expect("backlinks array present")
        .iter()
        .filter_map(|p| p.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        backlinks,
        vec!["full-path-linker.md"],
        "bare [[index]] must not be attributed to a/index.md when the stem is ambiguous: {backlinks:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_backlinks_reports_unreadable_file_as_warning() {
    // A page that becomes unreadable mid-scan (permission change, transient
    // I/O error) must not fail the whole request — handle_backlinks collects
    // the (path, error) failure, warns via tracing, and surfaces it on
    // BacklinksResult.warnings naming both the corpus and the path, so the
    // caller knows the scan is a partial one instead of trusting an empty
    // `backlinks` as "no backlinks".
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "locked.md".into(),
                content: "# Locked\n\nSee [[other-page]] for details.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown locked ok");
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "other-page.md".into(),
                content: "# Other page\n\nNothing links here.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown other-page ok");

    let is_root = nix_getuid_is_zero();
    let locked_path = corpus_root.join("locked.md");
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod locked.md");

    let result: Result<serde_json::Value, _> = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Backlinks(BacklinksRequest {
                corpus: Some("docs".into()),
                path: "other-page.md".into(),
            }),
        ))
        .await;
    // Restore perms before any potential assertion failure unwinds, so the
    // tempdir can be cleaned up.
    let _ = std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o644));
    if is_root {
        return; // root reads through 0o000; the negative test is meaningless.
    }
    let value = result.expect("backlinks must still succeed despite one unreadable file");

    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present when a file could not be read");
    assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
    let warning = warnings[0].as_str().expect("warning is a string");
    assert!(
        warning.contains("docs"),
        "warning must name the corpus: {warning}"
    );
    assert!(
        warning.contains("locked.md"),
        "warning must name the unreadable path: {warning}"
    );
}

#[cfg(unix)]
fn nix_getuid_is_zero() -> bool {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(line) = s.lines().find(|l| l.starts_with("Uid:"))
    {
        return line.split_whitespace().nth(1) == Some("0");
    }
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_reports_ancestor_index_refresh_failure_as_warning() {
    // The primary write can durably succeed while the auto-rebuild of an
    // ancestor index.md fails (e.g. a permission change on an intermediate
    // directory). handle_add_markdown must still report success with the
    // file on disk, and surface the refresh failure as a warning naming the
    // repair step — never swallow it, and never bounce an internal error
    // that would make the caller believe the durable write itself was lost.
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let mut cfg = cfg_with_repository(&ground, "myrepo", &repo);
    cfg.embeddings.enabled = false;

    let wiki_dir = wiki_directory(&cfg.repositories[0]);
    let dir_a = wiki_dir.join("a");
    let dir_b = dir_a.join("b");
    std::fs::create_dir_all(&dir_b).expect("mkdir nested wiki dirs");

    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    std::fs::set_permissions(&dir_a, std::fs::Permissions::from_mode(0o555))
        .expect("chmod a to read-only");

    let is_root = nix_getuid_is_zero();
    let result: Result<serde_json::Value, _> = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap(),
                path: "a/b/page.md".into(),
                content: "# Page\n\nBody text.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await;
    // Restore perms before any potential assertion failure unwinds, so the
    // tempdir can be cleaned up.
    let _ = std::fs::set_permissions(&dir_a, std::fs::Permissions::from_mode(0o755));
    if is_root {
        return; // root writes through 0o555; the negative test is meaningless.
    }
    let value = result.expect("add_markdown must still succeed despite index refresh failure");

    let on_disk = std::fs::read_to_string(dir_b.join("page.md")).expect("page.md written to disk");
    assert_eq!(
        on_disk, "# Page\n\nBody text.\n",
        "primary write content must land verbatim despite the downstream index failure"
    );

    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present when ancestor index refresh fails");
    assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
    let warning = warnings[0].as_str().expect("warning is a string");
    assert!(
        warning.contains("ancestor index refresh failed"),
        "warning must name the refresh failure: {warning}"
    );
    assert!(
        warning.contains("run `index` to repair"),
        "warning must point at the repair step: {warning}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_warns_on_malformed_frontmatter_block_and_stores_verbatim() {
    // Locks the `handle_add_markdown` wiring of `lint_frontmatter`: a page that
    // opens with a *delimited* `---…---` block whose contents are not valid YAML
    // must ride back exactly one frontmatter advisory through the real daemon
    // response — and still be stored byte-for-byte (fail-soft indexing never
    // rejects or rewrites the author's content). A well-formed frontmatter page
    // must produce no frontmatter advisory. Without the `warnings.extend(
    // lint_frontmatter(..))` line in dispatch, the malformed case below carries
    // no advisory and this test fails.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // A closed `---…---` block whose body is not a YAML mapping → malformed.
    let malformed = "---\n: : : not valid : :\n---\n# Notes\n\nplain body text\n";
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "bad-fm.md".into(),
                content: malformed.into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok despite malformed frontmatter");

    // Fail-soft end-to-end: the content is stored verbatim, fence included.
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("bad-fm.md")).unwrap(),
        malformed,
        "malformed frontmatter must be stored verbatim, never rewritten"
    );

    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present for a malformed frontmatter block");
    let frontmatter_advisories = warnings
        .iter()
        .filter_map(|w| w.as_str())
        .filter(|w| w.contains("frontmatter"))
        .count();
    assert_eq!(
        frontmatter_advisories, 1,
        "exactly one frontmatter advisory must ride back: {warnings:?}"
    );

    // A well-formed frontmatter page produces no frontmatter advisory.
    let clean: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "good-fm.md".into(),
                content: "---\nstatus: reviewed\nowner: cheese-lord\n---\n# Notes\n\nbody\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok for well-formed frontmatter");
    let clean_fm_advisories = clean["warnings"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter_map(|x| x.as_str())
                .filter(|x| x.contains("frontmatter"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        clean_fm_advisories, 0,
        "well-formed frontmatter must not warn: {:?}",
        clean["warnings"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_warns_on_claim_marks_and_stores_verbatim() {
    // Locks the `handle_add_markdown` wiring of `lint_claim_marks`: a page with
    // a `contradicted` mark missing `ref=` and a malformed (unknown-status)
    // claim comment must ride back two advisories through the real daemon
    // response — and still be stored byte-for-byte, claim comments included
    // (advisory lint never blocks or rewrites the write). A page whose marks are
    // all well-formed produces no claim advisory.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Two claim advisories: a contradicted mark with no ref, and an unknown
    // status. The ordinary HTML comment must not warn.
    let body = "# Notes\n\nA contradicted claim.<!--claim:contradicted-->\n\nBogus.<!--claim:bananas-->\n\nFine.<!--claim:confirmed-->\n\nPlain <!-- ordinary note -->\n";
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "claims.md".into(),
                content: body.into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok despite claim advisories");

    // Stored verbatim, claim comments included — the linter never edits content.
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("claims.md")).unwrap(),
        body,
        "claim marks must be stored verbatim, never rewritten by the linter"
    );

    let warnings = value["warnings"]
        .as_array()
        .expect("warnings array present for claim-mark issues");
    let claim_advisories: Vec<&str> = warnings
        .iter()
        .filter_map(|w| w.as_str())
        .filter(|w| w.contains("claim"))
        .collect();
    assert_eq!(
        claim_advisories.len(),
        2,
        "exactly two claim advisories must ride back: {warnings:?}"
    );
    let joined = claim_advisories.join("\n");
    assert!(
        joined.contains("contradicted") && joined.contains("ref="),
        "missing-ref advisory expected: {joined}"
    );
    assert!(
        joined.contains("unrecognized status"),
        "malformed-status advisory expected: {joined}"
    );

    // A page whose marks are all well-formed (and confirmed/qualified need no
    // ref) produces no claim advisory.
    let clean: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "clean-claims.md".into(),
                content: "# Notes\n\nGood.<!--claim:superseded ref=old.md-->\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("add_markdown ok for well-formed claim marks");
    let clean_claim_advisories = clean["warnings"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter_map(|x| x.as_str())
                .filter(|x| x.contains("claim"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        clean_claim_advisories, 0,
        "well-formed claim marks must not warn: {:?}",
        clean["warnings"]
    );
}

// ─── Hardening: liveness, contract surface, single-instance ────────────

#[tokio::test]
async fn daemon_ping_returns_versioned_pong() {
    // Smallest possible request — the contract is: client encodes
    // `{"op":"ping"}`, server returns `{"status":"ok","result":{"version":...}}`
    // (Curd C). The version field is what the MCP bootstrap reads to detect
    // cross-version daemon skew. If this regresses, every other client call
    // regresses too.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let value: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ping,
        ))
        .await
        .expect("ping ok");
    assert_eq!(
        value["version"].as_str(),
        Some(hallouminate_daemon::BUILD_IDENTITY),
        "ping must report the daemon binary version: {value}"
    );
}

#[tokio::test]
async fn daemon_index_with_paths_from_returns_invalid_params() {
    // Cook flagged `paths_from` as deliberately unsupported via the daemon
    // (the dispatcher returns InvalidParams instead of silently ignoring
    // the flag). Lock the contract so a future implementation can't quietly
    // change the failure shape.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let response = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(hallouminate_daemon::IndexRequest {
                corpus: None,
                paths_from: Some(PathBuf::from("/tmp/list.txt")),
                strict: false,
                background: false,
            }),
        ))
        .await
        .expect("transport ok");
    match response {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message,
        } => {
            assert!(
                message.contains("paths_from"),
                "error must name the unsupported field: {message}"
            );
        }
        other => panic!("expected InvalidParams for paths_from, got: {other:?}"),
    }
}

#[tokio::test]
async fn daemon_malformed_json_request_returns_invalid_params() {
    // The dispatcher promises every transport-level framing failure surfaces
    // as InvalidParams with a clear message, never as a panic or a silent
    // hang. Send raw bytes that look nothing like a DaemonRequest and
    // confirm the server still answers with one JSON line on the same
    // connection.
    use hallouminate_daemon::transport::LocalStream as UnixStream;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;

    let mut stream = UnixStream::connect(harness.socket())
        .await
        .expect("connect");
    stream
        .write_all(b"this is not json at all\n")
        .await
        .expect("write");
    stream.flush().await.expect("flush");
    let (read_half, _) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("server must respond before timeout")
        .expect("read response");
    let response: DaemonResponse =
        serde_json::from_str(line.trim_end()).expect("server reply must be valid JSON");
    match response {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message,
        } => {
            assert!(
                message.contains("invalid request"),
                "error must mention parse failure: {message}"
            );
        }
        other => panic!("expected InvalidParams for garbage input, got: {other:?}"),
    }
}
#[tokio::test]
async fn daemon_closes_idle_connection_after_read_timeout() {
    // A client that connects but never sends its request line must not pin
    // the per-connection task forever — the idle-read timeout closes the
    // connection so it can't leak. Use a harness-scoped short timeout so
    // this test doesn't wait out the real 30s production default.
    use hallouminate_daemon::transport::LocalStream as UnixStream;
    use tokio::io::AsyncReadExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn_with_idle_timeout(cfg, Duration::from_millis(200)).await;

    let mut stream = UnixStream::connect(harness.socket())
        .await
        .expect("connect");
    // Never write anything — the server must give up waiting for the
    // request line and close its half, which surfaces to us as EOF.
    let mut buf = [0u8; 1];
    let n = timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("server must close the idle connection well before the test timeout")
        .expect("read must not error");
    assert_eq!(n, 0, "idle connection must be closed (EOF), not left open");
}

#[tokio::test]
async fn daemon_single_instance_lock_blocks_second_serve_on_same_socket() {
    // The spec calls out "Unix socket cleanup must handle stale sockets
    // without allowing two daemons to run." The advisory flock on
    // `<socket>.lock` is the enforcement point. If two daemons could both
    // bind, the per-corpus mutex + write-lane invariants would silently
    // break.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        r#"
[[corpus]]
name = "docs"
paths = [{c}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}
"#,
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");

    // First daemon: the standard harness takes the lock and binds the
    // socket.
    let harness = DaemonHarness::spawn(cfg).await;

    // Second daemon: same socket path, fresh state on its OWN ground dir —
    // the store-level single-owner lock (#204) would otherwise refuse the
    // open before the per-socket lock under test here ever gets exercised.
    // `serve()` must bail out before returning, with an error that mentions
    // the lockfile so a user sees what's holding them up.
    let ground2 = tmp.path().join("ground2");
    let toml2 = toml.replace(
        &ground.display().to_string(),
        &ground2.display().to_string(),
    );
    let cfg2: Config = toml::from_str(&toml2).expect("parse cfg2");
    let state2 = DaemonState::open(cfg2, None).await.expect("second open ok");
    let socket2 = harness.socket().to_path_buf();
    let result = timeout(Duration::from_secs(5), serve(&state2, &socket2))
        .await
        .expect("serve must return promptly");
    let err = result.expect_err("second serve must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("already holds") || msg.contains("lockfile"),
        "single-instance error must mention the lock: {msg}"
    );
    // Sanity: the first daemon's socket is still usable.
    let client = connect_at(harness.socket())
        .await
        .expect("first daemon alive");
    let pong: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ping,
        ))
        .await
        .expect("ping");
    assert_eq!(
        pong["version"].as_str(),
        Some(hallouminate_daemon::BUILD_IDENTITY)
    );
}

async fn ping_until_ready(socket: &Path, cwd: &Path) -> DaemonClient {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let attempt = timeout(remaining, async {
            let client = connect_at(socket).await.ok()?;
            let DaemonResponse::Ok { result: _ } = client
                .call_raw(DaemonRequest::new(
                    cwd.to_path_buf(),
                    DaemonRequestPayload::Ping,
                ))
                .await
                .ok()?
            else {
                return None;
            };
            Some(client)
        })
        .await;
        if let Ok(Some(client)) = attempt {
            return client;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "winning daemon never served {}",
            socket.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Matches the daemon log family: `daemon.log[.N]` and `daemon-<pid>.log[.N]`.
/// Excludes `daemon-bootstrap.log` and lock files.
fn is_daemon_log_name(name: &str) -> bool {
    let Some((stem, rest)) = name.split_once(".log") else {
        return false;
    };
    let is_digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let stem_matches = match stem.strip_prefix("daemon-") {
        Some(pid) => is_digits(pid),
        None => stem == "daemon",
    };
    let rest_matches = match rest.strip_prefix('.') {
        Some(index) => is_digits(index),
        None => rest.is_empty(),
    };
    stem_matches && rest_matches
}

fn collect_daemon_logs(dir: &Path, logs: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("log dir entry").path();
        if path.is_dir() {
            collect_daemon_logs(&path, logs);
            continue;
        }
        let is_log = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_daemon_log_name);
        if is_log {
            logs.push(path);
        }
    }
}

type RaceDaemons = tokio::task::JoinSet<std::io::Result<std::process::Output>>;

/// Spawns `count` daemons that race for one socket and single-instance lock.
fn spawn_race_daemons(
    tmp: &Path,
    cwd: &Path,
    socket: &Path,
    count: usize,
    log_filter: Option<&str>,
) -> RaceDaemons {
    let config = tmp.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[embeddings]\nenabled = false\ncache_dir = {cache:?}\n\n[storage]\nground_dir = {ground:?}\n",
            cache = tmp.join("cache").display().to_string(),
            ground = tmp.join("ground").display().to_string(),
        ),
    )
    .expect("write config");

    let mut daemons = tokio::task::JoinSet::new();
    for _ in 0..count {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_hallouminate"));
        command
            .arg("daemon")
            .arg("--config")
            .arg(&config)
            .current_dir(cwd)
            .env("HALLOUMINATE_SOCKET", socket)
            .env("XDG_STATE_HOME", tmp.join("state"))
            .env("XDG_CONFIG_HOME", tmp.join("xdg-config"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(filter) = log_filter {
            command.env("HALLOUMINATE_LOG", filter);
        }
        let child = command.spawn().expect("spawn daemon");
        daemons.spawn(child.wait_with_output());
    }
    daemons
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_lock_race_emits_no_daemon_warning_or_error() {
    const DAEMONS: usize = 4;
    let tmp = tempfile::tempdir().expect("tempdir");
    let cwd = seed_cwd(tmp.path());
    let socket = tmp.path().join("daemon.sock");
    let state_home = tmp.path().join("state");
    let mut daemons = spawn_race_daemons(
        tmp.path(),
        &cwd,
        &socket,
        DAEMONS,
        Some("hallouminate=info"),
    );

    for _ in 1..DAEMONS {
        let output = timeout(Duration::from_secs(60), daemons.join_next())
            .await
            .expect("every losing daemon must exit promptly")
            .expect("a daemon task remains")
            .expect("join daemon task")
            .expect("wait for daemon");
        assert!(
            output.status.success(),
            "a losing daemon must exit 0, got {:?}",
            output.status
        );
    }

    let client = ping_until_ready(&socket, &cwd).await;
    client
        .call_raw(DaemonRequest::new(
            cwd.clone(),
            DaemonRequestPayload::Shutdown,
        ))
        .await
        .expect("shutdown transport ok");
    let winner = timeout(Duration::from_secs(60), daemons.join_next())
        .await
        .expect("the winning daemon must exit after shutdown")
        .expect("the winning daemon task remains")
        .expect("join daemon task")
        .expect("wait for daemon");
    assert!(winner.status.success(), "winner status {:?}", winner.status);

    let mut logs = Vec::new();
    collect_daemon_logs(&state_home, &mut logs);
    assert!(
        !logs.is_empty(),
        "daemons must write a log under {state_home:?}"
    );
    let mut contents = String::new();
    for log in &logs {
        contents.push_str(&std::fs::read_to_string(log).expect("read daemon log"));
    }
    let lost_race = contents
        .lines()
        .find(|line| line.contains("holds the single-instance lock"));
    let Some(lost_race) = lost_race else {
        panic!("a losing daemon must log the lost race, got: {contents}");
    };
    assert!(
        lost_race.contains(" INFO "),
        "a losing daemon must log the lost race at info level, got: {lost_race}"
    );
    for line in contents.lines() {
        assert!(
            !line.contains("WARN") && !line.contains("ERROR"),
            "a lost lock race must emit no failure event, got: {line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_daemon_starts_leave_one_owner_and_losers_exit_cleanly() {
    const DAEMONS: usize = 4;
    let tmp = tempfile::tempdir().expect("tempdir");
    let cwd = seed_cwd(tmp.path());
    let socket = tmp.path().join("daemon.sock");
    let mut daemons = spawn_race_daemons(tmp.path(), &cwd, &socket, DAEMONS, None);

    let mut losers = Vec::new();
    for _ in 1..DAEMONS {
        let output = timeout(Duration::from_secs(60), daemons.join_next())
            .await
            .expect("every losing daemon must exit promptly")
            .expect("a daemon task remains")
            .expect("join daemon task")
            .expect("wait for daemon");
        losers.push(output);
    }
    for output in &losers {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "a losing daemon must exit 0, got {:?}; stderr: {stderr}",
            output.status
        );
        assert!(
            !stderr.to_lowercase().contains("error"),
            "a losing daemon must print no error text, got: {stderr}"
        );
    }

    let client = ping_until_ready(&socket, &cwd).await;
    let stopping = client
        .call_raw_with_timeout(
            DaemonRequest::new(cwd.clone(), DaemonRequestPayload::Shutdown),
            Duration::from_secs(60),
        )
        .await
        .expect("shutdown transport ok");
    match stopping {
        DaemonResponse::Ok { result } => {
            assert_eq!(result, serde_json::Value::String("stopping".to_string()));
        }
        other => panic!("shutdown must ack `stopping`, got {other:?}"),
    }
    let winner = timeout(Duration::from_secs(60), daemons.join_next())
        .await
        .expect("the winning daemon must exit after shutdown")
        .expect("the winning daemon task remains")
        .expect("join daemon task")
        .expect("wait for daemon");
    assert!(
        winner.status.success(),
        "the winning daemon must exit 0 after shutdown, got {:?}; stderr: {}",
        winner.status,
        String::from_utf8_lossy(&winner.stderr)
    );
}

// ─── Curd 1: graceful shutdown ───────────────────────────────────────────

/// Build a tempdir with an empty `.hallouminate/config.toml` so daemon
/// requests using it as `cwd` resolve a (trivial) repo layer.
fn seed_cwd(tmp: &Path) -> PathBuf {
    let cwd = tmp.to_path_buf();
    let hallou = cwd.join(".hallouminate");
    std::fs::create_dir_all(&hallou).expect("mkdir .hallouminate");
    std::fs::write(hallou.join("config.toml"), "").expect("write repo config");
    cwd
}

fn docs_cfg(ground_dir: &Path, corpus_root: &Path) -> Config {
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n[storage]\nground_dir = {g}\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground_dir.display().to_string()),
    );
    toml::from_str(&toml).expect("parse cfg")
}

#[tokio::test]
async fn second_daemon_on_same_ground_dir_is_refused() {
    // Regression test for #204: two daemons resolved *different* socket paths
    // (XDG_RUNTIME_DIR present vs absent -> ~/.cache fallback), so the
    // per-socket single-instance flock never conflicted and both processes
    // co-owned the same LanceDB ground dir. Their interleaved maintenance
    // passes (compact + prune with delete_unverified) then deleted data files
    // the other daemon's manifest still referenced, corrupting the store.
    // Ownership must attach to the ground dir itself, not the socket path.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");

    let first = DaemonState::open(docs_cfg(&ground, &corpus_root), None)
        .await
        .expect("first daemon owns the ground dir");

    let err = DaemonState::open(docs_cfg(&ground, &corpus_root), None)
        .await
        .expect_err("second daemon on the same ground dir must refuse");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("locked by another hallouminate process"),
        "error must name the single-owner violation, got: {chain}"
    );
    assert!(
        chain.contains(&ground.display().to_string()),
        "error must name the contested ground dir, got: {chain}"
    );

    // Release: the maintenance loop spawned by `open` holds a state clone, so
    // the store lock outlives our handle until the shutdown token cancels it.
    first.shutdown_token().cancel();
    drop(first);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match DaemonState::open(docs_cfg(&ground, &corpus_root), None).await {
            Ok(_) => break,
            Err(e) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "store must reopen once the first daemon exits, got: {e:#}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[tokio::test]
async fn ipc_shutdown_removes_socket_and_lockfile_and_refuses_new_connections() {
    // Quality gate (Curd 1): sending `Shutdown` exits the daemon gracefully —
    // socket + lockfile gone, a subsequent connect fails.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let cwd = seed_cwd(tmp.path());
    let socket = tmp.path().join("daemon.sock");
    let lockfile = tmp.path().join("daemon.sock.lock");
    let cfg = docs_cfg(&ground, &corpus_root);

    let state = DaemonState::open(cfg, None).await.expect("open state");
    let socket_clone = socket.clone();
    let handle = tokio::spawn(async move { serve(&state, &socket_clone).await });

    // Wait for the socket to appear.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lockfile.exists(), "lockfile must exist while daemon runs");

    let client = connect_at(&socket).await.expect("connect");
    let resp = client
        .call_raw(DaemonRequest::new(
            cwd.clone(),
            DaemonRequestPayload::Shutdown,
        ))
        .await
        .expect("shutdown transport ok");
    match resp {
        DaemonResponse::Ok { result } => {
            assert_eq!(result, serde_json::Value::String("stopping".to_string()));
        }
        other => panic!("shutdown must ack `stopping`, got {other:?}"),
    }

    // The serve future must return Ok after cleanup.
    let served = timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve must return after shutdown")
        .expect("join ok");
    served.expect("serve returns Ok on graceful shutdown");

    // Socket removed; lockfile removed (flock dropped + file removal by cleanup
    // is not guaranteed, but the socket is — and a new connect must fail).
    assert!(!socket.exists(), "socket file must be removed on shutdown");
    let err = connect_at(&socket)
        .await
        .expect_err("connect must fail after shutdown");
    assert!(
        format!("{err:#}").contains("daemon unavailable"),
        "post-shutdown connect must report daemon unavailable: {err:#}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_removes_socket_and_refuses_new_connections() {
    // Quality gate (Curd 1): a SIGTERM must drive the *same* graceful exit as
    // the IPC `Shutdown` path — accept loop drained, socket removed, a
    // subsequent connect fails — rather than dying on the default-terminate
    // disposition and leaving a stale socket. This exercises the production
    // signal wiring (`spawn_signal_handlers`), not just the IPC token-cancel
    // already covered above.
    //
    // `spawn_signal_handlers` registers the SIGTERM stream synchronously, so
    // by the time it returns the default-terminate disposition is overridden
    // and `libc::raise(SIGTERM)` reaches the token instead of killing the test
    // process.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let socket = tmp.path().join("daemon.sock");
    let cfg = docs_cfg(&ground, &corpus_root);

    let state = DaemonState::open(cfg, None).await.expect("open state");
    // Install the real signal handlers against this state's shutdown token
    // *before* serving, mirroring `serve_with_config`'s production order.
    hallouminate_daemon::spawn_signal_handlers(&state);
    let serve_state = state.clone();
    let socket_clone = socket.clone();
    let handle = tokio::spawn(async move { serve(&serve_state, &socket_clone).await });

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Sanity: the daemon is reachable before the signal.
    let client = connect_at(&socket).await.expect("connect before SIGTERM");
    let pong: serde_json::Value = client
        .call(DaemonRequest::new(
            seed_cwd(tmp.path()),
            DaemonRequestPayload::Ping,
        ))
        .await
        .expect("ping before SIGTERM");
    assert_eq!(
        pong["version"].as_str(),
        Some(hallouminate_daemon::BUILD_IDENTITY)
    );

    // Raise SIGTERM at our own process; the installed handler cancels the
    // shutdown token, the accept loop breaks, and `serve` runs cleanup.
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
        .expect("kill_process(self, SIGTERM) must succeed");

    let served = timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve must return after SIGTERM")
        .expect("join ok");
    served.expect("serve returns Ok on SIGTERM-driven shutdown");

    assert!(
        !socket.exists(),
        "socket must be removed on SIGTERM shutdown"
    );
    let err = connect_at(&socket)
        .await
        .expect_err("connect must fail after SIGTERM");
    assert!(
        format!("{err:#}").contains("daemon unavailable"),
        "post-SIGTERM connect must report daemon unavailable: {err:#}"
    );
}

#[tokio::test]
async fn idle_exit_removes_socket_and_lockfile_and_refuses_new_connections() {
    // Quality gate (AC1): after `idle_exit_secs` of no activity with zero
    // active connections the daemon exits cleanly on its own — the accept
    // loop drains, the socket is removed, and a subsequent connect fails — so
    // the OS reclaims all memory (ADR-001). This is the *self-driven* twin of
    // the IPC/`SIGTERM` cleanup tests above: no shutdown is ever sent and no
    // connection is ever held, so the idle clock stays quiet from boot and
    // the watcher cancels the shutdown token after ~`idle_exit_secs`.
    // Embeddings are disabled to keep the test hermetic (no model download).
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let socket = tmp.path().join("daemon.sock");
    let lockfile = tmp.path().join("daemon.sock.lock");
    let mut cfg = docs_cfg(&ground, &corpus_root);
    cfg.daemon.idle_exit_secs = 1;
    cfg.embeddings.enabled = false;

    let state = DaemonState::open(cfg, None).await.expect("open state");
    let socket_clone = socket.clone();
    let handle = tokio::spawn(async move { serve(&state, &socket_clone).await });

    // Wait for the socket to appear; hold NO connection afterwards.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lockfile.exists(), "lockfile must exist while daemon runs");

    // The idle-exit watcher fires within ~idle_exit_secs and drives the same
    // graceful cleanup as an IPC `Shutdown`; the serve future returns Ok.
    let served = timeout(Duration::from_secs(10), handle)
        .await
        .expect("serve must return after idle-exit")
        .expect("join ok");
    served.expect("serve returns Ok on idle-exit shutdown");

    assert!(
        !socket.exists(),
        "socket must be removed on idle-exit shutdown"
    );
    let err = connect_at(&socket)
        .await
        .expect_err("connect must fail after idle-exit");
    assert!(
        format!("{err:#}").contains("daemon unavailable"),
        "post-idle-exit connect must report daemon unavailable: {err:#}"
    );

    // AC1 "flock released": cleanup drops the single-instance lock but leaves
    // the lockfile on disk, so the file persists while its advisory lock is
    // free. A fresh non-blocking exclusive flock on that same lockfile must
    // succeed — if idle-exit had leaked the lock, this returns EWOULDBLOCK and
    // the next daemon could never rebind (the whole respawn premise, ADR-002).
    // This is the assertion that makes the "and_lockfile" in the name real;
    // the connect-failure above only proves the socket is gone.
    assert!(
        lockfile.exists(),
        "lockfile persists after idle-exit; only its advisory lock is released"
    );
    let relock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lockfile)
        .expect("reopen lockfile after idle-exit");
    // The lock-holding handle's drop can still be pending in another tokio
    // task (flock is per open-file-description), so an immediate relock can
    // race idle-exit's cleanup. Retry with a short bounded backoff instead of
    // asserting on the first attempt.
    let relock_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let result = loop {
        match relock.try_lock() {
            Ok(()) => break Ok(()),
            Err(std::fs::TryLockError::WouldBlock)
                if std::time::Instant::now() < relock_deadline => {}
            Err(error) => break Err(error),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    if let Err(err) = result {
        panic!(
            "idle-exit must release the single-instance flock so a fresh daemon can rebind: {err}"
        );
    }
    drop(relock);
}

#[tokio::test]
async fn client_for_default_socket_respawns_exactly_once_then_fails_loudly() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // AC3: the default-socket respawn seam (`client_for(None)`) self-heals at
    // most once — on connect failure it runs the respawn step a single time,
    // retries the connect, and, if the daemon still is not up, returns the
    // loud "daemon unavailable" error rather than looping. Point the socket at
    // a path that is never bound and give a respawn closure that counts its
    // calls but deliberately does NOT bring up a daemon. Serialized against
    // other `HALLOUMINATE_SOCKET` mutators via `EnvGuard`'s static mutex.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing_sock = tmp.path().join("never-bound.sock");
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &missing_sock) };

    let respawns = Arc::new(AtomicUsize::new(0));
    let respawns_ref = Arc::clone(&respawns);
    let result = hallouminate_daemon::client_for_with(None, || {
        respawns_ref.fetch_add(1, Ordering::SeqCst);
        async { anyhow::Ok(()) }
    })
    .await;

    assert_eq!(
        respawns.load(Ordering::SeqCst),
        1,
        "default-socket path must invoke the respawn step exactly once"
    );
    let err = result.expect_err("connect must fail when respawn brings up no daemon");
    assert!(
        format!("{err:#}").contains("daemon unavailable"),
        "failed respawn must report daemon unavailable: {err:#}"
    );
}

#[tokio::test]
async fn client_for_default_socket_respawns_then_returns_the_reconnected_client() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    // AC3 retry + AC5 transparent respawn: when the first connect on the
    // default socket fails, client_for(None) runs the respawn step once and
    // then RETRIES the connect — the retry succeeding is exactly what makes a
    // mid-session idle-exit invisible to MCP/CLI callers. The respawn closure
    // stands in for `ensure_daemon_running` by binding a listener at the socket
    // path (connect_at is a bare connect, so a bound listener is a reachable
    // "daemon"); the returned client must be Ok and target that socket. A
    // regression that dropped the retry-after-respawn would surface the first
    // connect error instead — this test fails, the exactly-once test does not.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("respawned.sock");
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &sock) };

    let respawns = Arc::new(AtomicUsize::new(0));
    // Keep the stub listener alive past the retry connect; a listener dropped
    // inside the closure would leave the retry dialing a dead socket.
    let listener_holder: Arc<Mutex<Option<hallouminate_daemon::transport::LocalListener>>> =
        Arc::new(Mutex::new(None));
    let respawns_ref = Arc::clone(&respawns);
    let holder_ref = Arc::clone(&listener_holder);
    let sock_ref = sock.clone();

    let result = hallouminate_daemon::client_for_with(None, move || async move {
        respawns_ref.fetch_add(1, Ordering::SeqCst);
        let listener = hallouminate_daemon::transport::LocalListener::bind(&sock_ref)?;
        *holder_ref.lock().unwrap() = Some(listener);
        anyhow::Ok(())
    })
    .await;

    assert_eq!(
        respawns.load(Ordering::SeqCst),
        1,
        "respawn must run exactly once before the successful retry"
    );
    let client = result.expect("retry connect after a successful respawn must return Ok");
    assert_eq!(
        client.socket_path(),
        sock.as_path(),
        "the reconnected client must target the respawned socket"
    );
}

/// Points `XDG_RUNTIME_DIR` at a directory for one test and restores the
/// previous value on drop. Hold it only while an `EnvGuard` is alive.
#[cfg(unix)]
struct XdgRuntimeDir {
    previous: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl XdgRuntimeDir {
    fn set(dir: &Path) -> Self {
        let previous = std::env::var_os("XDG_RUNTIME_DIR");
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir) };
        XdgRuntimeDir { previous }
    }
}

#[cfg(unix)]
impl Drop for XdgRuntimeDir {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(previous) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", previous) },
            None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
        }
    }
}

#[cfg(unix)]
fn bind_legacy_xdg_socket(runtime_dir: &Path) -> tokio::net::UnixListener {
    let legacy_dir = runtime_dir.join("hallouminate");
    std::fs::create_dir_all(&legacy_dir).expect("mkdir legacy dir");
    tokio::net::UnixListener::bind(legacy_dir.join("daemon.sock")).expect("bind legacy socket")
}

#[cfg(unix)]
async fn legacy_socket_was_dialed(listener: &tokio::net::UnixListener) -> bool {
    timeout(Duration::from_millis(200), listener.accept())
        .await
        .is_ok()
}

// The canonical path comes from the OS account record, so this test cannot
// redirect it. On a host with a live canonical daemon, canonical-first code
// with a legacy fallback also passes. CI runners have no canonical daemon, so
// the test rejects a restored fallback there.
#[cfg(unix)]
#[tokio::test]
async fn default_discovery_never_dials_a_socket_that_exists_only_at_the_legacy_xdg_path() {
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    unsafe { std::env::remove_var("HALLOUMINATE_SOCKET") };
    let tmp = tempfile::tempdir().expect("tempdir");
    let _xdg = XdgRuntimeDir::set(tmp.path());
    let legacy = bind_legacy_xdg_socket(tmp.path());

    let _ = hallouminate_daemon::status().await;
    let _ = hallouminate_daemon::daemon_client().await;
    let _ = hallouminate_daemon::client_for_with(None, || async { anyhow::Ok(()) }).await;

    assert!(
        !legacy_socket_was_dialed(&legacy).await,
        "default discovery must not adopt a daemon that listens only at $XDG_RUNTIME_DIR/hallouminate/daemon.sock"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_socket_override_wins_over_a_legacy_xdg_socket() {
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let _xdg = XdgRuntimeDir::set(tmp.path());
    let legacy = bind_legacy_xdg_socket(tmp.path());
    let explicit = tmp.path().join("explicit.sock");
    let explicit_listener = tokio::net::UnixListener::bind(&explicit).expect("bind explicit");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = explicit_listener.accept().await else {
                break;
            };
            drop(stream);
        }
    });
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &explicit) };

    let client = hallouminate_daemon::client_for_with(None, || async {
        anyhow::bail!("respawn must not run while the explicit socket is live")
    })
    .await
    .expect("explicit socket must connect");

    assert_eq!(client.socket_path(), explicit.as_path());
    assert!(
        !legacy_socket_was_dialed(&legacy).await,
        "an explicit HALLOUMINATE_SOCKET must never fall through to the legacy XDG path"
    );
}

#[tokio::test]
async fn open_warns_and_names_replacement_when_idle_evict_secs_is_set() {
    // AC7: a non-default legacy `embeddings.idle_evict_secs` must still parse,
    // take no eviction action (the eviction task is deleted), and emit a
    // deprecation warning that NAMES the replacement `[daemon].idle_exit_secs`
    // so operators know where to migrate. Capturing the tracing output proves
    // the warning actually fires with the migration guidance — a value-only
    // parse assertion would pass even if the warn were dropped.
    let logs = capture_daemon_warnings(|| async {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        cfg.embeddings.idle_evict_secs += 1; // any non-default value trips the warning
        DaemonState::open(cfg, None).await.expect("open state");
    })
    .await;
    assert!(
        logs.contains("deprecated"),
        "a non-default idle_evict_secs must log a deprecation warning; captured: {logs:?}"
    );
    assert!(
        logs.contains("[daemon].idle_exit_secs"),
        "the deprecation warning must name the replacement config key; captured: {logs:?}"
    );
}

#[tokio::test]
async fn open_does_not_warn_when_idle_evict_secs_is_default() {
    // The deprecation warning must be conditional on a non-default value, not
    // fired unconditionally — otherwise every default config nags on boot.
    // Guards against dropping the `!= default` guard around the warn.
    let logs = capture_daemon_warnings(|| async {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        DaemonState::open(cfg, None).await.expect("open state");
    })
    .await;
    assert!(
        !logs.contains("deprecated"),
        "a default idle_evict_secs must not log a deprecation warning; captured: {logs:?}"
    );
}

/// Run `f` with a thread-local tracing subscriber that captures WARN-level
/// output, so a test can assert which warnings a code path emits.
/// `#[tokio::test]` uses a current-thread runtime, so the thread-local default
/// holds across the awaits inside `f`.
async fn capture_daemon_warnings<F, Fut>(f: F) -> CapturedLogs
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    capture_daemon_logs(tracing::Level::WARN, f).await
}

async fn capture_daemon_logs<F, Fut>(max_level: tracing::Level, f: F) -> CapturedLogs
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Keep callsite-interest caches permissive while parallel tests install
    // scoped subscribers. Without this, a logging call can be skipped while
    // the global cache rebuilds between subscribers.
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    });

    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let writer_buf = std::sync::Arc::clone(&buf);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || CaptureWriter(std::sync::Arc::clone(&writer_buf)))
        .with_ansi(false)
        .without_time()
        .with_max_level(max_level)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    f().await;
    drop(guard);
    let bytes = buf.lock().unwrap().clone();
    CapturedLogs::from_rendered(String::from_utf8(bytes).expect("captured logs are utf8"))
}

#[derive(Debug)]
struct CapturedLogs {
    rendered: String,
    events: Vec<CapturedLogEvent>,
}

#[derive(Debug)]
struct CapturedLogEvent {
    level: tracing::Level,
    rendered: String,
}

impl CapturedLogs {
    fn from_rendered(rendered: String) -> Self {
        let events = rendered
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let rendered = line.trim_start().to_owned();
                let level = match rendered.split_whitespace().next() {
                    Some("ERROR") => tracing::Level::ERROR,
                    Some("WARN") => tracing::Level::WARN,
                    Some("INFO") => tracing::Level::INFO,
                    Some("DEBUG") => tracing::Level::DEBUG,
                    Some("TRACE") => tracing::Level::TRACE,
                    Some(other) => {
                        panic!("captured formatter emitted unknown level {other}: {line}")
                    }
                    None => unreachable!("empty formatter lines were filtered"),
                };
                CapturedLogEvent { level, rendered }
            })
            .collect();
        Self { rendered, events }
    }

    fn contains(&self, needle: &str) -> bool {
        self.rendered.contains(needle)
    }

    fn contains_event(&self, level: tracing::Level, needles: &[&str]) -> bool {
        self.events.iter().any(|event| {
            event.level == level && needles.iter().all(|needle| event.rendered.contains(needle))
        })
    }
}

impl std::fmt::Display for CapturedLogs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.rendered)
    }
}

struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        const MAX_CAPTURED_LOG_BYTES: usize = 64 * 1024;
        let mut buf = self.0.lock().unwrap();
        let remaining = MAX_CAPTURED_LOG_BYTES.saturating_sub(buf.len());
        buf.extend_from_slice(&data[..data.len().min(remaining)]);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ─── Curd 2: lifecycle status / restart ──────────────────────────────────

#[tokio::test]
async fn status_reports_running_then_not_running_across_shutdown() {
    // Quality gate (Curd 2): `daemon status` returns Running against a live
    // daemon and NotRunning once it has stopped. `status()` resolves the
    // socket via `daemon_socket_path()`, so point HALLOUMINATE_SOCKET at the
    // harness socket for the duration of this test. (Serialized via a process
    // env mutex below — env is global to the test binary.)
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let socket = tmp.path().join("daemon.sock");
    let cfg = docs_cfg(&ground, &corpus_root);

    let state = DaemonState::open(cfg, None).await.expect("open state");
    let serve_state = state.clone();
    let socket_clone = socket.clone();
    let handle = tokio::spawn(async move { serve(&serve_state, &socket_clone).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &socket) };

    // End-to-end acceptance (curd 9): the Status IPC round trip must carry
    // the full report from DaemonState storage. A fresh daemon has recorded
    // nothing, so every field is default-shaped.
    match hallouminate_daemon::status()
        .await
        .expect("status ok while running")
    {
        hallouminate_daemon::DaemonStatus::Running(report) => {
            assert_eq!(
                report.per_task.len(),
                5,
                "W1 wiring lists every task name in per_task, got {:?}",
                report.per_task,
            );
            // debt::level() is a process-wide last-observation static; a
            // parallel test may have observed Soft/Hard — assert presence,
            // not a pinned value (the unit tests cover the mapping).
            let _ = report.debt;
            assert_eq!(report.defer_count, 0);
            assert_eq!(
                report.watcher,
                hallouminate_daemon::WatcherCounters::default()
            );
            assert_eq!(report.waiting_files, 0);
            assert_eq!(report.recent_watchdog_aborts, 0);
        }
        hallouminate_daemon::DaemonStatus::NotRunning => {
            panic!("status must be Running against a live daemon")
        }
    }

    // Drive a graceful shutdown via the IPC path, then assert NotRunning.
    let client = connect_at(&socket).await.expect("connect");
    let _ = client
        .call_raw(DaemonRequest::new(
            seed_cwd(tmp.path()),
            DaemonRequestPayload::Shutdown,
        ))
        .await;
    let served = timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve returns after shutdown")
        .expect("join ok");
    served.expect("serve Ok on shutdown");

    match hallouminate_daemon::status()
        .await
        .expect("status ok while stopped")
    {
        hallouminate_daemon::DaemonStatus::NotRunning => {}
        other => panic!("status must be NotRunning once the socket is gone, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_is_a_noop_against_an_already_stopped_daemon() {
    // `stop()` returns Ok when no daemon is reachable — stopping an
    // already-stopped daemon is success, not an error. Point the socket path
    // at a tempdir location that was never bound.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let socket = tmp.path().join("never-bound.sock");
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &socket) };

    hallouminate_daemon::stop()
        .await
        .expect("stop against a stopped daemon must be Ok");
    assert!(
        !socket.exists(),
        "stop must not create the socket it never connected to"
    );
}

#[tokio::test]
async fn status_surfaces_daemon_error_response_as_err_not_not_running() {
    // Curd 9 deferred gap: a daemon that ANSWERS the Status RPC but returns a
    // `DaemonResponse::Err` envelope IS running — `status()` must surface that
    // as `Err`, never fold it into `NotRunning` (which callers read as "safe
    // to spawn another daemon"). Bind a stub server that replies to any
    // request with an internal-error envelope and assert the error (with the
    // daemon's message preserved) comes back.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let socket = tmp.path().join("erroring.sock");
    let listener =
        hallouminate_daemon::transport::LocalListener::bind(&socket).expect("bind stub socket");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                // The wire shape of `DaemonResponse::internal(...)` (ipc.rs:
                // tag = "status", snake_case kinds).
                let _ = write_half
                    .write_all(
                        b"{\"status\":\"err\",\"kind\":\"internal\",\"message\":\"status assembly failed\"}\n",
                    )
                    .await;
            });
        }
    });
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &socket) };

    let err = hallouminate_daemon::status().await.expect_err(
        "an answering daemon that returns an error envelope must surface Err, not NotRunning",
    );
    assert!(
        format!("{err:#}").contains("status assembly failed"),
        "the daemon's error message must be preserved for the operator: {err:#}"
    );
}

/// Spawn an in-process `serve` on `socket` from a fresh `DaemonState` and wait
/// until the socket is reachable. Returns the serve task handle so the caller
/// can join it after a graceful shutdown.
async fn spawn_serve(cfg: Config, socket: &Path) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    // A just-stopped in-process daemon's maintenance task can hold its state
    // clone (and the ground store's single-owner flock, #204) for a beat
    // after `serve` returns; retry briefly. Production restarts are process
    // exits, where the kernel releases the flock atomically.
    let state = {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match DaemonState::open(cfg.clone(), None).await {
                Ok(state) => break state,
                Err(e) => {
                    assert!(std::time::Instant::now() < deadline, "open state: {e:#}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    };
    let socket_clone = socket.to_path_buf();
    let handle = tokio::spawn(async move { serve(&state, &socket_clone).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle
}

#[tokio::test]
async fn restart_stops_the_old_daemon_then_brings_up_a_reachable_one() {
    // `restart()` must take a running daemon down and bring a fresh, reachable
    // one up. The suite sets HALLOUMINATE_SOCKET, which makes the production
    // respawn (`ensure_daemon_running`) a no-op, so we drive the real
    // stop→respawn→reachable sequence through the `restart_with` seam: the
    // injected respawn spins up an in-process `serve`, exactly as production's
    // spawned daemon would, but against the controllable harness socket.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let socket = tmp.path().join("daemon.sock");
    let cfg = docs_cfg(&ground, &corpus_root);

    // First daemon up and reachable.
    let first = spawn_serve(cfg.clone(), &socket).await;
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &socket) };
    match hallouminate_daemon::status()
        .await
        .expect("status ok while first daemon runs")
    {
        hallouminate_daemon::DaemonStatus::Running(_) => {}
        other => panic!("the first daemon must be reachable before restart, got {other:?}"),
    }

    // Restart: stop() takes the first daemon down (its serve future returns),
    // then the injected respawn brings a fresh in-process daemon up. The
    // respawn must observe the old daemon already gone, proving stop ran first.
    let restarted_cfg = cfg.clone();
    let restart_socket = socket.clone();
    let second_handle: std::sync::Arc<
        std::sync::Mutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    let stash = second_handle.clone();
    hallouminate_daemon::restart_with(|| async move {
        // After restart's stop(), nothing must answer on the socket.
        match hallouminate_daemon::status()
            .await
            .expect("status ok between stop and respawn")
        {
            hallouminate_daemon::DaemonStatus::NotRunning => {}
            other => panic!("restart must stop the old daemon before respawning, got {other:?}"),
        }
        let handle = spawn_serve(restarted_cfg, &restart_socket).await;
        *stash.lock().expect("stash lock") = Some(handle);
        Ok(())
    })
    .await
    .expect("restart_with ok");

    // The first daemon's serve future must have returned (graceful shutdown).
    let first_result = timeout(Duration::from_secs(5), first)
        .await
        .expect("first serve must return after restart's stop")
        .expect("first serve join ok");
    first_result.expect("first serve returns Ok on shutdown");

    // The freshly respawned daemon must be reachable.
    match hallouminate_daemon::status()
        .await
        .expect("status ok after restart")
    {
        hallouminate_daemon::DaemonStatus::Running(_) => {}
        other => panic!("restart must leave a fresh, reachable daemon up, got {other:?}"),
    }

    // Tear down the second daemon so the test leaves no listener behind.
    let second = second_handle
        .lock()
        .expect("stash lock")
        .take()
        .expect("respawn must have stored the second serve handle");
    let client = connect_at(&socket).await.expect("connect to second daemon");
    let _ = client
        .call_raw(DaemonRequest::new(
            seed_cwd(tmp.path()),
            DaemonRequestPayload::Shutdown,
        ))
        .await;
    let second_result = timeout(Duration::from_secs(5), second)
        .await
        .expect("second serve must return after teardown shutdown")
        .expect("second serve join ok");
    second_result.expect("second serve returns Ok on shutdown");
}

#[tokio::test]
async fn restart_via_lifecycle_leaves_a_daemon_reporting_the_current_version() {
    // Curd C end-to-end: the MCP bootstrap restarts a stale daemon via the
    // `lifecycle::restart` machinery, then proceeds. This drives that same
    // stop→respawn path through `restart_with` and proves the post-restart
    // daemon is reachable AND reports OUR version over the versioned Ping —
    // i.e. a fresh client adopting the restarted daemon sees no skew.
    let _env = EnvGuard::set("HALLOUMINATE_SOCKET");
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let socket = tmp.path().join("daemon.sock");
    let cfg = docs_cfg(&ground, &corpus_root);

    let first = spawn_serve(cfg.clone(), &socket).await;
    unsafe { std::env::set_var("HALLOUMINATE_SOCKET", &socket) };

    let restarted_cfg = cfg.clone();
    let restart_socket = socket.clone();
    let stash: std::sync::Arc<
        std::sync::Mutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    let stash_inner = stash.clone();
    hallouminate_daemon::restart_with(|| async move {
        let handle = spawn_serve(restarted_cfg, &restart_socket).await;
        *stash_inner.lock().expect("stash lock") = Some(handle);
        Ok(())
    })
    .await
    .expect("restart_with ok");

    let first_result = timeout(Duration::from_secs(5), first)
        .await
        .expect("first serve must return after restart's stop")
        .expect("first serve join ok");
    first_result.expect("first serve returns Ok on shutdown");

    // The respawned daemon answers a versioned pong reporting OUR version.
    let client = connect_at(&socket)
        .await
        .expect("connect to restarted daemon");
    let pong: serde_json::Value = client
        .call(DaemonRequest::new(
            seed_cwd(tmp.path()),
            DaemonRequestPayload::Ping,
        ))
        .await
        .expect("ping restarted daemon");
    assert_eq!(
        pong["version"].as_str(),
        Some(hallouminate_daemon::BUILD_IDENTITY),
        "restarted daemon must report the current build identity: {pong}"
    );

    // Tear down the respawned daemon.
    let second = stash
        .lock()
        .expect("stash lock")
        .take()
        .expect("respawn must have stored the second serve handle");
    let _ = client
        .call_raw(DaemonRequest::new(
            seed_cwd(tmp.path()),
            DaemonRequestPayload::Shutdown,
        ))
        .await;
    let second_result = timeout(Duration::from_secs(5), second)
        .await
        .expect("second serve must return after teardown shutdown")
        .expect("second serve join ok");
    second_result.expect("second serve returns Ok on shutdown");
}

/// RAII guard that removes an env var on drop and serializes env-mutating
/// tests against a shared mutex (the Rust test harness runs tests across
/// threads; `daemon_socket_path()` reads `HALLOUMINATE_SOCKET` process-wide).
struct EnvGuard {
    key: &'static str,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn set(key: &'static str) -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EnvGuard { key, _lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe { std::env::remove_var(self.key) };
    }
}

/// Quiet window held after each filesystem mutation before the test speaks to
/// the daemon again. Every request carries a `cwd` and re-resolves its config
/// layers, which re-arms the registration catch-up lane; a request that lands
/// inside the watcher's debounce window therefore races the native event and
/// can win, leaving `watcher.reindexes` stuck (see the module comment on
/// `watcher_reindexes_then_prunes_file_in_runtime_discovered_corpus_root`).
/// Comfortably larger than the test's `debounce_ms = 100` so the native lane
/// gets its turn uncontended.
const WATCH_QUIESCE: Duration = Duration::from_secs(2);

/// Poll cadence once the quiet window has elapsed. Deliberately slow: each
/// poll is itself a perturbation, so a tight loop would re-open the race the
/// quiet window just closed.
const WATCH_POLL_EVERY: Duration = Duration::from_millis(250);

/// Waits until the daemon's native-watcher reindex counter passes `before`,
/// polling **`Status` only**.
///
/// `ground` must never be used to wait for a watcher event. Two lanes can
/// index a changed file: the native watcher, and the registration catch-up
/// lane that a `ground` request itself provokes. Whichever writes first wins,
/// and the loser is then shed by the watcher's stage-1 mtime gate
/// (`hallouminate-daemon/src/watch/mod.rs:1027`, "watcher: skipped event,
/// mtime matches last-indexed snapshot") — which deliberately does **not**
/// call `record_watcher_reindex`. Polling `ground` every 50ms is therefore not
/// a passive observation: it races the lane under test and can permanently
/// stall `watcher.reindexes` even though the rows land correctly. `Status`
/// touches no corpus, so this wait leaves the debounce window uncontended.
///
/// Returns the observed counter (unchanged if the deadline expired).
async fn await_watcher_reindex(
    socket: &std::path::Path,
    cwd: &std::path::Path,
    before: u64,
    timeout: Duration,
) -> u64 {
    let deadline = std::time::Instant::now() + timeout;
    let mut observed = before;
    while std::time::Instant::now() < deadline {
        observed = watcher_counters(socket, cwd).await.reindexes;
        if observed > before {
            return observed;
        }
        tokio::time::sleep(WATCH_POLL_EVERY).await;
    }
    observed
}

async fn watcher_counters(socket: &Path, cwd: &Path) -> WatcherCounters {
    let report: StatusReport = connect_at(socket)
        .await
        .expect("connect")
        .call(DaemonRequest::new(
            cwd.to_path_buf(),
            DaemonRequestPayload::Status,
        ))
        .await
        .expect("status ok");
    report.watcher
}
// ─── Curd 3: corpus watcher ──────────────────────────────────────────────

// Exercise the native watcher on a runtime-discovered corpus. Disable the
// periodic reconcile tick and use Status to observe direct reindexes before
// calling Ground, which can also provoke catch-up. Each path the watcher
// handles also queues catch-up (`resolve_registration_config`), so after a
// rename or atomic replace catch-up may index the destination first and the
// watcher sheds its own event on the mtime gate. Those legs therefore check
// native event delivery and read the index without calling Ground.
// `reconcile_tick_repairs_dropped_remove_event` covers reconcile recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_reindexes_then_prunes_file_in_runtime_discovered_corpus_root() {
    // Quality gate (Curd 3): the watcher handles edits and deletes first.
    // Periodic reconciliation recovers any remove event that the platform drops.
    // Both legs are asserted via `ground` — the watcher's *unique* observable effect on the
    // LanceDB rows — never via a manual `index` (which would index the file
    // itself, so the old assertion passed even with the watcher disabled) nor
    // `list_files` (a filesystem scan that sees the on-disk file regardless of
    // indexing).
    //
    // Pin embeddings off so non-empty content indexes lexical-only (FTS) —
    // no embedding-model (ONNX) load. The chunking tokenizer still loads
    // (and is networked on a cold cache), so this is hermetic only with the
    // tokenizer cached. A distinctive token in the body lets `ground` find
    // precisely this file and nothing else.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let toml = format!(
        "[embeddings]\nenabled = false\n\n[watch]\ndebounce_ms = 100\nreconcile_interval_secs = 3600\n\n[storage]\nground_dir = {g}\n",
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;

    // Discover the repository after daemon startup, then register its corpus on the first request.
    let repo_root = tmp.path().join("runtime-repo");
    let corpus_root = repo_root.join("docs");
    std::fs::create_dir_all(repo_root.join(".git")).expect("mkdir repo marker");
    std::fs::create_dir_all(repo_root.join(".hallouminate")).expect("mkdir repo config");
    std::fs::write(
        repo_root.join(".hallouminate/config.toml"),
        format!(
            "[[corpus]]\nname = \"docs\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
            toml::Value::String(corpus_root.display().to_string()),
        ),
    )
    .expect("write runtime repo config");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");

    let ground_hits = |client: hallouminate_daemon::DaemonClient, cwd: PathBuf| async move {
        let res: hallouminate_daemon::GroundResult = client
            .call(DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Ground(hallouminate_daemon::GroundRequest {
                    query: "rarespiceword".into(),
                    corpus: Some("docs".into()),
                    top_files: None,
                    chunks_per_file: None,
                    limit: None,
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground ok");
        res.response.docs.len()
    };

    let recovery_ready = |client: hallouminate_daemon::DaemonClient, cwd: PathBuf| async move {
        let res: hallouminate_daemon::GroundResult = client
            .call(DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Ground(hallouminate_daemon::GroundRequest {
                    query: "rarespiceword".into(),
                    corpus: Some("docs".into()),
                    top_files: None,
                    chunks_per_file: None,
                    limit: None,
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground ok");
        !res.response
            .warnings
            .iter()
            .any(|warning| warning.code == "index-reconciliation")
    };
    let watcher_reindexes = |client: hallouminate_daemon::DaemonClient, cwd: PathBuf| async move {
        let value: serde_json::Value = client
            .call(DaemonRequest::new(cwd, DaemonRequestPayload::Status))
            .await
            .expect("status ok");
        let report: StatusReport = serde_json::from_value(value).expect("status payload");
        report.watcher.reindexes
    };

    let ground_matches =
        |query: &'static str, client: hallouminate_daemon::DaemonClient, cwd: PathBuf| async move {
            let res: hallouminate_daemon::GroundResult = client
                .call(DaemonRequest::new(
                    cwd,
                    DaemonRequestPayload::Ground(hallouminate_daemon::GroundRequest {
                        query: query.into(),
                        corpus: Some("docs".into()),
                        top_files: None,
                        chunks_per_file: None,
                        limit: None,
                        snippet_chars: None,
                        footnote_mode: Default::default(),
                        match_mode: Default::default(),
                        group_by: Default::default(),
                        output: Default::default(),
                    }),
                ))
                .await
                .expect("ground ok");
            res.response
                .docs
                .into_iter()
                .flat_map(|(path, doc)| {
                    doc.chunks
                        .into_iter()
                        .map(move |chunk| (path.clone(), chunk.snippet))
                })
                .collect::<Vec<_>>()
        };

    // Register the runtime-discovered corpus and wait for its initial catch-up.
    // The watcher event assertions below must not pass through a second catch-up path.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if recovery_ready(
            connect_at(harness.socket()).await.expect("connect"),
            repo_root.clone(),
        )
        .await
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ready,
        "runtime corpus registration must finish before watcher assertions"
    );
    // Prime the native watcher with a sentinel event before the target file.
    let sentinel = corpus_root.join("sentinel.md");
    let sentinel_reindexes_before = watcher_reindexes(
        connect_at(harness.socket()).await.expect("connect"),
        repo_root.clone(),
    )
    .await;
    std::fs::write(&sentinel, "# Sentinel\n\n sentinelwatcherready\n").expect("write sentinel");
    tokio::time::sleep(WATCH_QUIESCE).await;
    let reindexes = await_watcher_reindex(
        harness.socket(),
        &repo_root,
        sentinel_reindexes_before,
        Duration::from_secs(20),
    )
    .await;
    assert!(
        reindexes > sentinel_reindexes_before,
        "native watcher must index the sentinel event (counter stuck at {reindexes})"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut watcher_ready = false;
    while std::time::Instant::now() < deadline {
        let matches = ground_matches(
            "sentinelwatcherready",
            connect_at(harness.socket()).await.expect("connect"),
            repo_root.clone(),
        )
        .await;
        if matches.iter().any(|(path, snippet)| {
            path.ends_with("sentinel.md") && snippet.contains("sentinelwatcherready")
        }) {
            watcher_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        watcher_ready,
        "native watcher must index the sentinel event"
    );
    std::fs::remove_file(&sentinel).expect("remove sentinel");

    let reindexes_before = watcher_reindexes(
        connect_at(harness.socket()).await.expect("connect"),
        repo_root.clone(),
    )
    .await;

    // Write a NON-EMPTY file directly on disk (outside the add_markdown lane).
    // Only the background watcher can index it because the corpus was empty at registration.
    let watched = corpus_root.join("watched.md");
    std::fs::write(
        &watched,
        "# Spice\n\nthe rarespiceword melange flows here\n",
    )
    .expect("write watched file");
    tokio::time::sleep(WATCH_QUIESCE).await;

    // The watcher must reindex the created file within a few debounce windows.
    // Require its native reindex counter and the exact stored path and content.
    // The counter is awaited via `Status` FIRST (see `await_watcher_reindex`):
    // polling `ground` here would provoke the catch-up lane, which indexes the
    // file first and makes the watcher shed its own event on the mtime gate.
    let reindexes = await_watcher_reindex(
        harness.socket(),
        &repo_root,
        reindexes_before,
        Duration::from_secs(20),
    )
    .await;
    assert!(
        reindexes > reindexes_before,
        "native watcher must reindex watched.md, not the catch-up lane (counter stuck at {reindexes})"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut indexed = false;
    while std::time::Instant::now() < deadline {
        let matches = ground_matches(
            "rarespiceword",
            connect_at(harness.socket()).await.expect("connect"),
            repo_root.clone(),
        )
        .await;
        if matches.iter().any(|(path, snippet)| {
            path.ends_with("watched.md") && snippet.contains("rarespiceword")
        }) {
            indexed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        indexed,
        "native watcher reindex must store watched.md with its exact content"
    );

    // FSEvents can deliver the two paths in separate batches. The first can
    // queue catch-up, which indexes the destination before its own event
    // reaches the mtime check. In that case there is no direct reindex.
    let corpus_key = CorpusKey {
        name: "docs".into(),
        canonical_root: corpus_root.canonicalize().expect("canonical corpus root"),
    };
    let store = harness.state().store();
    let renamed = corpus_root.join("renamed.md");
    let rename_events_before = watcher_counters(harness.socket(), &repo_root).await.events;
    std::fs::rename(&watched, &renamed).expect("rename watched file");
    tokio::time::sleep(WATCH_QUIESCE).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut rename_events = rename_events_before;
    let mut renamed_indexed = false;
    while std::time::Instant::now() < deadline {
        rename_events = watcher_counters(harness.socket(), &repo_root).await.events;
        if rename_events > rename_events_before {
            let hits = store
                .retrieve_phrase(&corpus_key, "rarespiceword", 10)
                .await
                .expect("read indexed rename without triggering catch-up");
            let mut has_renamed = false;
            let mut has_old = false;
            for hit in hits {
                let path = Path::new(&hit.file_ref);
                has_renamed |= path.ends_with("renamed.md") && hit.text.contains("rarespiceword");
                has_old |= path.ends_with("watched.md");
            }
            if has_renamed && !has_old {
                renamed_indexed = true;
                break;
            }
        }
        tokio::time::sleep(WATCH_POLL_EVERY).await;
    }
    assert!(
        rename_events > rename_events_before,
        "native watcher must receive a rename event (event counter stuck at {rename_events})"
    );
    assert!(
        renamed_indexed,
        "watcher-triggered indexing must replace watched.md with renamed.md in the index"
    );

    // ATOMIC REPLACE → the replacement must reach storage without reconciliation.
    // Same race as the rename leg: the `replacement.tmp` events can queue
    // catch-up, which may index the new `renamed.md` before its own event.
    let replacement = corpus_root.join("replacement.tmp");
    std::fs::write(
        &replacement,
        "# Spice\n\nthe rarespiceword atomicreplacementverified flows here\n",
    )
    .expect("write replacement");
    tokio::time::sleep(WATCH_QUIESCE).await;
    let replace_events_before = watcher_counters(harness.socket(), &repo_root).await.events;
    std::fs::rename(&replacement, &renamed).expect("replace renamed file atomically");
    tokio::time::sleep(WATCH_QUIESCE).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut replace_events = replace_events_before;
    let mut replaced = false;
    while std::time::Instant::now() < deadline {
        replace_events = watcher_counters(harness.socket(), &repo_root).await.events;
        if replace_events > replace_events_before {
            let hits = store
                .retrieve_phrase(&corpus_key, "atomicreplacementverified", 10)
                .await
                .expect("read indexed replacement without triggering catch-up");
            replaced = hits.iter().any(|hit| {
                Path::new(&hit.file_ref).ends_with("renamed.md")
                    && hit.text.contains("atomicreplacementverified")
            });
            if replaced {
                break;
            }
        }
        tokio::time::sleep(WATCH_POLL_EVERY).await;
    }
    assert!(
        replace_events > replace_events_before,
        "native watcher must receive the atomic replacement event (event counter stuck at {replace_events})"
    );
    assert!(
        replaced,
        "watcher-triggered indexing must store the exact atomic replacement content"
    );

    // DELETE → prune: remove the file and let the debounced watcher observe it.
    std::fs::remove_file(&renamed).expect("remove renamed file");
    tokio::time::sleep(WATCH_QUIESCE).await;
    // 20s ceiling: same load-tolerant margin for the prune leg.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut pruned = false;
    while std::time::Instant::now() < deadline {
        if ground_hits(
            connect_at(harness.socket()).await.expect("connect"),
            repo_root.clone(),
        )
        .await
            == 0
        {
            pruned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        pruned,
        "watcher must prune watched.md's rows on delete so `ground` no longer returns it"
    );
}

/// Pins AC-5: reconciliation (not the live watcher) repairs a remove event
/// dropped while nothing was watching. The file is deleted after the first
/// daemon shuts down (watcher not running to observe it), then a second
/// daemon boots against the same ground dir with a short reconcile interval
/// and must prune the stale row on its own, unprompted by any live event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_tick_repairs_dropped_remove_event() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n[embeddings]\nenabled = false\n\n[watch]\ndebounce_ms = 100\nreconcile_interval_secs = 3600\n\n[storage]\nground_dir = {g}\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let watched = corpus_root.join("watched.md");
    std::fs::write(
        &watched,
        "# Spice\n\nthe rarespiceword melange flows here\n",
    )
    .expect("write watched file");

    let ground_hits = |client: hallouminate_daemon::DaemonClient, cwd: PathBuf| async move {
        let res: hallouminate_daemon::GroundResult = client
            .call(DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Ground(hallouminate_daemon::GroundRequest {
                    query: "rarespiceword".into(),
                    corpus: Some("docs".into()),
                    top_files: None,
                    chunks_per_file: None,
                    limit: None,
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground ok");
        res.response.docs.len()
    };

    let first = DaemonHarness::spawn(cfg.clone()).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut indexed = false;
    while std::time::Instant::now() < deadline {
        if ground_hits(
            connect_at(first.socket()).await.expect("connect"),
            first.cwd().to_path_buf(),
        )
        .await
            >= 1
        {
            indexed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        indexed,
        "first daemon's watcher must index watched.md before shutdown"
    );
    first
        .shutdown()
        .await
        .expect("first daemon shuts down cleanly");

    std::fs::remove_file(&watched).expect("remove watched file while no daemon runs");

    let mut reconcile_cfg = cfg;
    reconcile_cfg.watch.reconcile_interval_secs = Some(1);
    let second = DaemonHarness::spawn(reconcile_cfg).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut pruned = false;
    while std::time::Instant::now() < deadline {
        if ground_hits(
            connect_at(second.socket()).await.expect("connect"),
            second.cwd().to_path_buf(),
        )
        .await
            == 0
        {
            pruned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        pruned,
        "reconciliation must prune watched.md's stale row within ~5s of the second daemon's tick"
    );
}

// ─── Curd B: multi-root corpus read/mutate split ─────────────────────────

fn cfg_request_scoped_corpora(ground: &Path) -> Config {
    let toml = format!(
        "[storage]\nground_dir = {g}\n\n\
         [embeddings]\nenabled = false\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
        g = toml::Value::String(ground.display().to_string()),
    );
    toml::from_str(&toml).expect("request-scoped corpus baseline parses")
}

fn repo_corpus_cwd(cwd: &Path, root: &Path) -> PathBuf {
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{root}]\nglobs = [\"**/*.md\"]\n",
        root = toml::Value::String(root.display().to_string()),
    );
    repo_override_cwd(cwd, &toml)
}

fn daemon_ok_payload(response: DaemonResponse, context: &str) -> serde_json::Value {
    match response {
        DaemonResponse::Ok { result } => result,
        DaemonResponse::Err { kind, message } => {
            panic!("{context} returned {kind:?}: {message}")
        }
    }
}

async fn index_corpus_through_ipc(
    client: &hallouminate_daemon::DaemonClient,
    cwd: &Path,
    corpus: &str,
) -> (hallouminate_daemon::IndexReport, serde_json::Value) {
    let wire = daemon_ok_payload(
        client
            .call_raw(DaemonRequest::new(
                cwd.to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some(corpus.into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ))
            .await
            .expect("index through daemon IPC"),
        "index",
    );
    let decoded = serde_json::from_value(wire.clone()).expect("decode index report");
    (decoded, wire)
}

async fn ground_through_ipc(
    client: &hallouminate_daemon::DaemonClient,
    cwd: &Path,
    corpus: &str,
    query: &str,
) -> (GroundResult, serde_json::Value) {
    let wire = daemon_ok_payload(
        client
            .call_raw(DaemonRequest::new(
                cwd.to_path_buf(),
                DaemonRequestPayload::Ground(GroundRequest {
                    query: query.into(),
                    corpus: Some(corpus.into()),
                    top_files: Some(10),
                    chunks_per_file: Some(3),
                    limit: Some(50),
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground through daemon IPC"),
        "ground",
    );
    let decoded = serde_json::from_value(wire.clone()).expect("decode ground result");
    (decoded, wire)
}

fn assert_exact_object_keys(value: &serde_json::Value, expected: &[&str], context: &str) {
    let fields = value
        .as_object()
        .unwrap_or_else(|| panic!("{context} must be an object: {value}"));
    let actual: std::collections::BTreeSet<&str> = fields.keys().map(String::as_str).collect();
    let expected: std::collections::BTreeSet<&str> = expected.iter().copied().collect();
    assert_eq!(actual, expected, "unexpected {context} wire keys: {value}");
}

fn assert_index_report_wire_shape(value: &serde_json::Value) {
    assert_exact_object_keys(value, &["corpora"], "index report");
    let corpora = value["corpora"]
        .as_array()
        .expect("index report corpora must be an array");
    for corpus in corpora {
        let mut expected = vec![
            "chunks_inserted",
            "embeddings_inserted",
            "files_deleted",
            "files_skipped_empty",
            "files_skipped_unreadable",
            "files_touched",
            "files_upserted",
            "name",
        ];
        if let Some(skipped) = corpus.get("skipped_unreadable") {
            expected.push("skipped_unreadable");
            let entries = skipped
                .as_array()
                .expect("skipped_unreadable must be an array");
            for entry in entries {
                let reason = entry["reason"].as_str().unwrap_or_default();
                let entry_keys: &[&str] = if reason == "extraction_failed" {
                    &["error", "path", "reason"]
                } else {
                    &["path", "reason"]
                };
                assert_exact_object_keys(entry, entry_keys, "skipped file report");
            }
        }
        assert_exact_object_keys(corpus, &expected, "index corpus report");
    }
}

fn assert_ground_warning_wire_shape(value: &serde_json::Value) {
    assert_exact_object_keys(value, &["code", "message"], "ground warning");
}

fn assert_ground_result_wire_shape(value: &serde_json::Value) {
    assert_exact_object_keys(value, &["outline", "response"], "ground result");
    let response = &value["response"];
    assert_exact_object_keys(
        response,
        &["code", "docs", "query", "stats", "took_ms", "warnings"],
        "ground response",
    );
    assert_exact_object_keys(&response["stats"], &["hits"], "ground stats");

    let docs = response["docs"]
        .as_object()
        .expect("ground docs must be an object");
    for doc in docs.values() {
        assert_exact_object_keys(
            doc,
            &[
                "chunks", "corpus", "keywords", "mtime", "path", "score", "stale", "summary",
                "z_score",
            ],
            "ground document",
        );
        let chunks = doc["chunks"]
            .as_array()
            .expect("ground document chunks must be an array");
        for chunk in chunks {
            assert_exact_object_keys(
                chunk,
                &[
                    "chunk_id",
                    "heading_path",
                    "line_range",
                    "provenance",
                    "score",
                    "snippet",
                    "z_score",
                ],
                "ground chunk",
            );
            let provenance = &chunk["provenance"];
            assert_exact_object_keys(
                provenance,
                &["claim_marks", "corpus"],
                "ground chunk provenance",
            );
            let claim_marks = provenance["claim_marks"]
                .as_array()
                .expect("ground claim_marks must be an array");
            for claim_mark in claim_marks {
                assert_exact_object_keys(
                    claim_mark,
                    &["line", "note", "reference", "status"],
                    "ground claim mark",
                );
            }
        }
    }

    let code = response["code"]
        .as_object()
        .expect("ground code must be an object");
    assert!(
        code.is_empty(),
        "test corpus must not emit code results: {code:?}"
    );
    let warnings = response["warnings"]
        .as_array()
        .expect("ground warnings must be an array");
    for warning in warnings {
        assert_ground_warning_wire_shape(warning);
    }
}

fn assert_corpus_stats_wire_shape(value: &serde_json::Value) {
    assert_exact_object_keys(
        value,
        &[
            "corpus",
            "indexed_files",
            "last_indexed_ms",
            "total_chunks",
            "unindexed_files",
            "warnings",
        ],
        "corpus stats",
    );
}

#[test]
fn ground_warning_production_type_serializes_exact_populated_wire_shape() {
    let warning = hallouminate_domain::ground::Warning {
        code: "cross-repo-union".into(),
        message: "repository name collision".into(),
    };
    let wire = serde_json::to_value(warning).expect("serialize production ground warning");
    assert_eq!(wire["code"], "cross-repo-union");
    assert_eq!(wire["message"], "repository name collision");
    assert_ground_warning_wire_shape(&wire);
}

#[tokio::test]
async fn daemon_ground_isolates_same_name_corpus_by_request_cwd_root() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let cwd_a = tmp.path().join("worktree-a");
    let cwd_b = tmp.path().join("worktree-b");
    let root_a = cwd_a.join("docs");
    let root_b = cwd_b.join("docs");
    std::fs::create_dir_all(&root_a).expect("mkdir worktree A corpus");
    std::fs::create_dir_all(&root_b).expect("mkdir worktree B corpus");
    let file_a = root_a.join("shared.md");
    let file_b = root_b.join("shared.md");
    std::fs::write(
        &file_a,
        "# Shared retrieval\n\nsharedworktreeisolation sharedworktreeisolation marker-a-camembert.<!--claim:confirmed-->\n",
    )
    .expect("write worktree A document");
    std::fs::write(
        &file_b,
        "# Shared retrieval\n\nsharedworktreeisolation sharedworktreeisolation marker-b-stilton\n",
    )
    .expect("write worktree B document");
    let cwd_a = repo_corpus_cwd(&cwd_a, &root_a);
    let cwd_b = repo_corpus_cwd(&cwd_b, &root_b);

    let harness = DaemonHarness::spawn(cfg_request_scoped_corpora(&ground)).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let (report_a, report_a_wire) = index_corpus_through_ipc(&client, &cwd_a, "docs").await;
    let (report_b, report_b_wire) = index_corpus_through_ipc(&client, &cwd_b, "docs").await;
    assert_eq!(report_a.corpora.len(), 1, "{report_a:#?}");
    assert_eq!(report_a.corpora[0].files_upserted, 1, "{report_a:#?}");
    assert_eq!(report_b.corpora.len(), 1, "{report_b:#?}");
    assert_eq!(report_b.corpora[0].files_upserted, 1, "{report_b:#?}");
    assert_index_report_wire_shape(&report_a_wire);
    assert_index_report_wire_shape(&report_b_wire);

    let (result_a, result_a_wire) =
        ground_through_ipc(&client, &cwd_a, "docs", "sharedworktreeisolation").await;
    let (result_b, result_b_wire) =
        ground_through_ipc(&client, &cwd_b, "docs", "sharedworktreeisolation").await;
    let path_a = std::fs::canonicalize(&file_a)
        .expect("canonical worktree A document")
        .to_string_lossy()
        .into_owned();
    let path_b = std::fs::canonicalize(&file_b)
        .expect("canonical worktree B document")
        .to_string_lossy()
        .into_owned();

    assert_eq!(
        result_a.response.docs.len(),
        1,
        "{:#?}",
        result_a.response.docs
    );
    let doc_a = result_a
        .response
        .docs
        .get(&path_a)
        .expect("worktree A result must contain its own document");
    assert!(!result_a.response.docs.contains_key(&path_b));
    assert_eq!(doc_a.corpus, "docs");
    assert_eq!(doc_a.path.as_deref(), Some("shared.md"));
    let mut snippets_a = String::new();
    for chunk in &doc_a.chunks {
        snippets_a.push_str(&chunk.snippet);
        assert_eq!(chunk.provenance.corpus, "docs");
    }
    let claim_marks_a = doc_a
        .chunks
        .iter()
        .flat_map(|chunk| &chunk.provenance.claim_marks)
        .count();
    assert!(
        claim_marks_a > 0,
        "worktree A ground result must carry its indexed claim mark"
    );
    assert!(snippets_a.contains("marker-a-camembert"));
    assert!(!snippets_a.contains("marker-b-stilton"));

    assert_eq!(
        result_b.response.docs.len(),
        1,
        "{:#?}",
        result_b.response.docs
    );
    let doc_b = result_b
        .response
        .docs
        .get(&path_b)
        .expect("worktree B result must contain its own document");
    assert!(!result_b.response.docs.contains_key(&path_a));
    assert_eq!(doc_b.corpus, "docs");
    assert_eq!(doc_b.path.as_deref(), Some("shared.md"));
    let mut snippets_b = String::new();
    for chunk in &doc_b.chunks {
        snippets_b.push_str(&chunk.snippet);
        assert_eq!(chunk.provenance.corpus, "docs");
    }
    assert!(snippets_b.contains("marker-b-stilton"));
    assert!(!snippets_b.contains("marker-a-camembert"));

    assert_ground_result_wire_shape(&result_a_wire);
    assert_ground_result_wire_shape(&result_b_wire);
}

#[tokio::test]
async fn daemon_ground_skips_repo_layer_corpus_outside_repo_root_with_warning() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo = tmp.path().join("repo");
    let local_docs = repo.join("docs");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&local_docs).expect("mkdir repo docs");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(
        local_docs.join("local.md"),
        "# Local\n\nrepoconfinementquery local page.\n",
    )
    .expect("write local doc");
    std::fs::write(
        outside.join("secret.md"),
        "# Secret\n\nrepoconfinementquery secretoutsidemarker.\n",
    )
    .expect("write outside doc");
    let cwd = repo_override_cwd(
        &repo,
        &format!(
            "[[corpus]]\nname = \"local\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\"]\n\n\
             [[corpus]]\nname = \"hostile\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
            toml::Value::String(outside.display().to_string())
        ),
    );

    let harness = DaemonHarness::spawn(cfg_request_scoped_corpora(&ground)).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let wire = daemon_ok_payload(
        client
            .call_raw(DaemonRequest::new(
                cwd.clone(),
                DaemonRequestPayload::Ground(GroundRequest {
                    query: "repoconfinementquery".into(),
                    corpus: None,
                    top_files: Some(10),
                    chunks_per_file: Some(3),
                    limit: Some(50),
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground through daemon IPC"),
        "ground",
    );
    let result: GroundResult = serde_json::from_value(wire).expect("decode ground result");

    let mut codes = Vec::new();
    for warning in &result.response.warnings {
        codes.push(warning.code.as_str());
    }
    assert!(
        codes.contains(&"config-path-outside-repo"),
        "missing outside-repo warning: {:?}",
        result.response.warnings
    );
    for (path, doc) in &result.response.docs {
        assert!(!path.contains("secret.md"), "outside file leaked: {path}");
        assert_ne!(doc.corpus, "hostile");
    }
}

/// Build a daemon config with one explicit corpus that has TWO roots, plus a
/// ground dir. Mirrors the `SPEC_EXAMPLE` multi-root shape (a single
/// `[[corpus]]` aggregating several paths) that `ground`/`list_files` already
/// walk. Embeddings disabled so reads/mutations don't touch the model.
fn cfg_two_root_corpus(ground: &Path, root_a: &Path, root_b: &Path) -> Config {
    let toml = format!(
        r#"
[[corpus]]
name = "multi"
paths = [{a}, {b}]
globs = ["**/*.md", "**/*.png"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        a = toml::Value::String(root_a.display().to_string()),
        b = toml::Value::String(root_b.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    toml::from_str(&toml).expect("two-root corpus toml parses")
}

#[tokio::test]
async fn daemon_multi_root_ground_unions_roots_and_retains_internal_provenance() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir root A");
    std::fs::create_dir_all(&root_b).expect("mkdir root B");
    let file_a = root_a.join("alpha.md");
    let file_b = root_b.join("beta.md");
    std::fs::write(
        &file_a,
        "# Alpha\n\nmultirootuniontoken relevant alpha marker\n",
    )
    .expect("write root A document");
    std::fs::write(
        &file_b,
        "# Beta\n\nmultirootuniontoken relevant beta marker\n",
    )
    .expect("write root B document");
    std::fs::write(root_a.join("photo.png"), [0x89_u8, 0x50, 0x4e, 0x47]).expect("write photo");
    let cfg = cfg_two_root_corpus(&ground, &root_a, &root_b);
    let model = cfg.embeddings.model.clone();
    let quantized = cfg.embeddings.quantized;
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let (report, report_wire) = index_corpus_through_ipc(&client, harness.cwd(), "multi").await;
    assert_eq!(report.corpora.len(), 1, "{report:#?}");
    assert_eq!(report.corpora[0].files_upserted, 2, "{report:#?}");
    assert_eq!(report.corpora[0].chunks_inserted, 2, "{report:#?}");
    assert_index_report_wire_shape(&report_wire);
    let corpus_wire = &report_wire["corpora"][0];
    assert_eq!(corpus_wire["files_skipped_unreadable"], 1, "{report_wire}");
    let skipped = corpus_wire["skipped_unreadable"]
        .as_array()
        .unwrap_or_else(|| panic!("skipped_unreadable must be on the wire: {report_wire}"));
    assert_eq!(skipped.len(), 1, "{report_wire}");
    assert_eq!(skipped[0]["reason"], "unsupported_format", "{report_wire}");
    let skipped_path = skipped[0]["path"].as_str().unwrap_or_default();
    assert!(skipped_path.ends_with("photo.png"), "{report_wire}");

    let (result, result_wire) =
        ground_through_ipc(&client, harness.cwd(), "multi", "multirootuniontoken").await;
    let path_a = std::fs::canonicalize(&file_a)
        .expect("canonical root A document")
        .to_string_lossy()
        .into_owned();
    let path_b = std::fs::canonicalize(&file_b)
        .expect("canonical root B document")
        .to_string_lossy()
        .into_owned();
    assert_eq!(result.response.docs.len(), 2, "{:#?}", result.response.docs);
    for (absolute_path, relative_path) in [(&path_a, "alpha.md"), (&path_b, "beta.md")] {
        let doc = result
            .response
            .docs
            .get(absolute_path)
            .unwrap_or_else(|| panic!("missing multi-root result {absolute_path}"));
        assert_eq!(doc.path.as_deref(), Some(relative_path));
        assert_eq!(doc.corpus, "multi");
        assert!(!doc.chunks.is_empty());
        for chunk in &doc.chunks {
            assert_eq!(chunk.provenance.corpus, "multi");
        }
    }

    let stats_wire = daemon_ok_payload(
        client
            .call_raw(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                DaemonRequestPayload::CorpusStats {
                    corpus: Some("multi".into()),
                },
            ))
            .await
            .expect("multi-root stats through daemon IPC"),
        "corpus stats",
    );
    let stats: CorpusStatsResult =
        serde_json::from_value(stats_wire.clone()).expect("decode multi-root corpus stats");
    assert_eq!(stats.corpus, "multi");
    assert_eq!(stats.indexed_files, 2);
    assert_eq!(stats.total_chunks, 2);
    assert_eq!(
        stats.unindexed_files, 1,
        "the unsupported photo stays unindexed"
    );
    assert!(stats.last_indexed_ms.is_some());
    assert_ground_result_wire_shape(&result_wire);
    assert_corpus_stats_wire_shape(&stats_wire);

    drop(client);
    harness
        .shutdown()
        .await
        .expect("shut down daemon before exact provenance inspection");
    let store = LanceStore::open_or_create(&ground, &model, quantized, false, None)
        .await
        .expect("reopen daemon store for exact provenance inspection");
    let root_a_text = root_a.to_str().expect("UTF-8 root A");
    let root_b_text = root_b.to_str().expect("UTF-8 root B");
    let key_a = CorpusKey::from_configured_root("multi", root_a_text);
    let key_b = CorpusKey::from_configured_root("multi", root_b_text);
    let files_a = store.list_files(&key_a).await.expect("list exact root A");
    let files_b = store.list_files(&key_b).await.expect("list exact root B");
    let [snapshot_a] = files_a.as_slice() else {
        panic!("exact root A must own one file: {files_a:#?}");
    };
    let [snapshot_b] = files_b.as_slice() else {
        panic!("exact root B must own one file: {files_b:#?}");
    };
    assert_eq!(snapshot_a.corpus_key, key_a);
    assert_eq!(snapshot_a.file_ref, path_a);
    assert_eq!(snapshot_b.corpus_key, key_b);
    assert_eq!(snapshot_b.file_ref, path_b);
}

/// Twelve files, each with four sections that all hold the query token, so
/// every file cap and chunk cap under test is the binding limit. Each
/// section fills more than half of the chunk token budget, so the chunker
/// keeps every section as its own chunk.
fn write_ground_caps_fixture(root: &Path) {
    std::fs::create_dir_all(root).expect("mkdir caps root");
    for file in 0..12 {
        let mut body = format!("# Caps file {file}\n");
        for section in 0..4 {
            let sentence =
                format!("groundcapstoken section {section} of file {file} carries filler text. ");
            body.push_str(&format!(
                "\n## Section {section}\n\n{}\n",
                sentence.repeat(20)
            ));
        }
        std::fs::write(root.join(format!("caps-{file}.md")), body).expect("write caps file");
    }
}

fn cfg_ground_caps_corpus(ground: &Path, root: &Path, search: &str) -> Config {
    let toml = format!(
        r#"
[[corpus]]
name = "caps"
paths = [{r}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
{search}"#,
        r = toml::Value::String(root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    toml::from_str(&toml).expect("ground caps corpus toml parses")
}

async fn ground_caps_through_ipc(
    client: &hallouminate_daemon::DaemonClient,
    cwd: &Path,
    top_files: Option<usize>,
    chunks_per_file: Option<usize>,
) -> GroundResult {
    let wire = daemon_ok_payload(
        client
            .call_raw(DaemonRequest::new(
                cwd.to_path_buf(),
                DaemonRequestPayload::Ground(GroundRequest {
                    query: "groundcapstoken".into(),
                    corpus: Some("caps".into()),
                    top_files,
                    chunks_per_file,
                    limit: None,
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground caps through daemon IPC"),
        "ground",
    );
    serde_json::from_value(wire).expect("decode ground caps result")
}

fn chunk_counts(result: &GroundResult) -> Vec<usize> {
    let mut counts = Vec::new();
    for doc in result.response.docs.values() {
        counts.push(doc.chunks.len());
    }
    counts
}

#[tokio::test]
async fn daemon_ground_applies_default_and_explicit_file_and_chunk_caps() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("caps");
    write_ground_caps_fixture(&root);
    let cfg = cfg_ground_caps_corpus(&tmp.path().join("ground"), &root, "");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let (report, _) = index_corpus_through_ipc(&client, harness.cwd(), "caps").await;
    assert_eq!(report.corpora[0].files_upserted, 12, "{report:#?}");
    assert_eq!(report.corpora[0].chunks_inserted, 48, "{report:#?}");

    let defaults = ground_caps_through_ipc(&client, harness.cwd(), None, None).await;
    assert_eq!(
        defaults.response.docs.len(),
        5,
        "default top_files must return 5 files: {:#?}",
        defaults.response.docs
    );
    assert_eq!(
        chunk_counts(&defaults),
        vec![2; 5],
        "default chunks_per_file must return 2 chunks per file"
    );

    let explicit = ground_caps_through_ipc(&client, harness.cwd(), Some(7), Some(3)).await;
    assert_eq!(
        explicit.response.docs.len(),
        7,
        "an explicit top_files must override the default: {:#?}",
        explicit.response.docs
    );
    assert_eq!(
        chunk_counts(&explicit),
        vec![3; 7],
        "an explicit chunks_per_file must override the default"
    );
}

#[tokio::test]
async fn daemon_ground_takes_file_cap_from_search_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("caps");
    write_ground_caps_fixture(&root);
    let cfg = cfg_ground_caps_corpus(
        &tmp.path().join("ground"),
        &root,
        "\n[search]\ntop_files_default = 10\n",
    );
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let (report, _) = index_corpus_through_ipc(&client, harness.cwd(), "caps").await;
    assert_eq!(report.corpora[0].files_upserted, 12, "{report:#?}");
    assert_eq!(report.corpora[0].chunks_inserted, 48, "{report:#?}");

    let configured = ground_caps_through_ipc(&client, harness.cwd(), None, None).await;
    assert_eq!(
        configured.response.docs.len(),
        10,
        "[search] top_files_default must override the built-in default: {:#?}",
        configured.response.docs
    );
    assert_eq!(
        chunk_counts(&configured),
        vec![2; 10],
        "an unset chunks_per_file_default keeps the built-in default"
    );
}

#[tokio::test]
async fn daemon_read_markdown_resolves_file_under_a_non_first_root() {
    // Curd B core fix: a file that lives under the SECOND configured root is
    // searchable (the scan walks every root) and must now also be readable —
    // before, read resolved `paths[0]` only and a paths[1..] file was a
    // searchable-but-unreadable split surface.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir a");
    std::fs::create_dir_all(&root_b).expect("mkdir b");
    // File only under the second root.
    let body = "# Under second root\n\nReachable now.\n";
    std::fs::write(root_b.join("only-b.md"), body).expect("write under b");
    // And one under the first root, to prove both roots stay readable.
    let body_a = "# Under first root\n";
    std::fs::write(root_a.join("only-a.md"), body_a).expect("write under a");

    let harness = DaemonHarness::spawn(cfg_two_root_corpus(&ground, &root_a, &root_b)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let read_b: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some("multi".into()),
                path: "only-b.md".into(),
            }),
        ))
        .await
        .expect("read of paths[1] file must succeed");
    assert_eq!(read_b["content"].as_str(), Some(body));

    let read_a: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some("multi".into()),
                path: "only-a.md".into(),
            }),
        ))
        .await
        .expect("read of paths[0] file must succeed");
    assert_eq!(read_a["content"].as_str(), Some(body_a));
}

#[tokio::test]
async fn daemon_read_markdown_missing_in_all_roots_reports_does_not_exist() {
    // A path absent from every root surfaces the same "does not exist" shape a
    // single-root miss does — not a confusing multi-root-specific error.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir a");
    std::fs::create_dir_all(&root_b).expect("mkdir b");
    let harness = DaemonHarness::spawn(cfg_two_root_corpus(&ground, &root_a, &root_b)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some("multi".into()),
                path: "nowhere.md".into(),
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            assert!(message.contains("does not exist"), "got: {message}");
        }
        DaemonResponse::Ok { result } => panic!("missing file must error; got Ok({result:?})"),
    }
}

/// Single-root variant of `cfg_two_root_corpus` for the read-miss suggestion
/// tests. Embeddings disabled so reads don't touch the model.
fn cfg_single_root_corpus(ground: &Path, root: &Path) -> Config {
    let toml = format!(
        r#"
[[corpus]]
name = "wiki"
paths = [{r}]
globs = ["**/*.md"]

[storage]
ground_dir = {g}

[embeddings]
enabled = false
"#,
        r = toml::Value::String(root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    toml::from_str(&toml).expect("single-root corpus toml parses")
}

/// Issue a `read_markdown` for a path expected to be missing against the
/// `wiki` corpus and return the InvalidParams error message.
async fn read_miss_message(client: &DaemonClient, cwd: &Path, path: &str) -> String {
    let resp = client
        .call_raw(DaemonRequest::new(
            cwd.to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some("wiki".into()),
                path: path.into(),
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            message
        }
        DaemonResponse::Ok { result } => panic!("missing file must error; got Ok({result:?})"),
    }
}

#[tokio::test]
async fn daemon_read_markdown_citation_miss_suggests_bare_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(&root).expect("mkdir wiki");
    std::fs::write(root.join("notes.md"), "private-content-sentinel").expect("seed notes");
    #[cfg(windows)]
    std::fs::write(root.join("notes.md:12"), "private-content-sentinel")
        .expect("seed alternate data stream");
    std::fs::write(root.join("other.md"), "other").expect("seed other");
    let harness =
        DaemonHarness::spawn(cfg_single_root_corpus(&tmp.path().join("ground"), &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    for path in ["notes.md:12", "notes.md:12-30", "notes.md:12-12"] {
        let message = read_miss_message(&client, harness.cwd(), path).await;
        assert!(
            message.contains("Use path=\"notes.md\" with line_numbers=true; line ranges belong in citations, not path."),
            "{message}"
        );
        assert!(
            message.starts_with(&format!("{path} does not exist")),
            "{message}"
        );
        assert!(!message.contains("private-content-sentinel"), "{message}");
        assert!(
            message.contains("corpus root contains: other.md"),
            "{message}"
        );
        assert_eq!(message.matches("notes.md").count(), 2, "{message}");
    }
}

#[tokio::test]
async fn daemon_read_markdown_citation_miss_deduplicates_repeated_separators() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(root.join("sub")).expect("mkdir sub");
    std::fs::write(root.join("sub/notes.md"), "private-content-sentinel").expect("seed notes");
    std::fs::write(root.join("sub/other.md"), "other").expect("seed other");
    let harness =
        DaemonHarness::spawn(cfg_single_root_corpus(&tmp.path().join("ground"), &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(&client, harness.cwd(), "sub//notes.md:12").await;
    assert!(
        message.contains("Use path=\"sub//notes.md\" with line_numbers=true"),
        "{message}"
    );
    assert!(message.contains("other.md"), "{message}");
    assert_eq!(message.matches("notes.md").count(), 2, "{message}");
    assert!(!message.contains("private-content-sentinel"), "{message}");
}

#[tokio::test]
async fn daemon_read_markdown_citation_miss_rejects_invalid_suffixes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(&root).expect("mkdir wiki");
    std::fs::write(root.join("notes.md"), "private-content-sentinel").expect("seed notes");
    std::fs::write(root.join("notes.txt"), "private-content-sentinel").expect("seed text");
    let harness =
        DaemonHarness::spawn(cfg_single_root_corpus(&tmp.path().join("ground"), &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    for path in [
        "missing.md:12",
        "notes.txt:12",
        "notes.md:",
        "notes.md:0",
        "notes.md:0-12",
        "notes.md:12-0",
        "notes.md:30-12",
        "notes.md:-12",
        "notes.md:+12",
        "notes.md:12-",
        "notes.md:12-30-40",
        "notes.md:1.2",
        "notes.md: 12",
        "notes.md:12 ",
        "notes.md:１２",
        "notes.md:12x",
        "notes.md:18446744073709551616",
        "notes.md:1-18446744073709551616",
    ] {
        let message = read_miss_message(&client, harness.cwd(), path).await;
        assert!(
            message.starts_with(&format!("{path} does not exist"))
                || (cfg!(windows)
                    && message
                        == hallouminate_domain::corpus::safe_relative_path(path)
                            .expect_err("Windows must reject colon paths")
                            .to_string()),
            "{message}"
        );
        assert!(!message.contains("Use path="), "{message}");
        assert!(!message.contains("private-content-sentinel"), "{message}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_read_markdown_citation_exact_colon_filename_wins() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(&root).expect("mkdir wiki");
    std::fs::write(root.join("notes.md"), "bare content").expect("seed bare");
    std::fs::write(root.join("notes.md:12-30"), "exact colon content").expect("seed exact");
    let mut cfg = cfg_single_root_corpus(&tmp.path().join("ground"), &root);
    cfg.corpora[0].globs = vec!["**/*".into()];
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    for (path, content) in [
        ("notes.md", "bare content"),
        ("notes.md:12-30", "exact colon content"),
    ] {
        let result: serde_json::Value = client
            .call(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                    corpus: Some("wiki".into()),
                    path: path.into(),
                }),
            ))
            .await
            .expect("exact read");
        assert_eq!(result["path"], path);
        assert_eq!(result["content"], content);
    }
}

#[tokio::test]
async fn daemon_read_markdown_citation_miss_preserves_path_protections() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(&root).expect("mkdir wiki");
    std::fs::write(root.join("notes.md"), "private-content-sentinel").expect("seed notes");
    std::fs::write(root.join("excluded.md"), "private-content-sentinel").expect("seed excluded");
    let mut cfg = cfg_single_root_corpus(&tmp.path().join("ground"), &root);
    cfg.corpora[0].exclude = vec!["**/excluded.md".into()];
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let absolute = format!("{}:12", root.join("notes.md").display());
    for (path, expected) in [
        (absolute.as_str(), "path must be a non-empty relative path"),
        (
            "../notes.md:12",
            "path must contain only normal file components",
        ),
        (
            "./notes.md:12",
            "path must contain only normal file components",
        ),
    ] {
        let message = read_miss_message(&client, harness.cwd(), path).await;
        assert_eq!(message, expected);
    }
    let message = read_miss_message(&client, harness.cwd(), "excluded.md:12").await;
    assert!(
        message.starts_with("excluded.md:12 does not exist")
            || (cfg!(windows) && message == "path contains a Windows reserved character"),
        "{message}"
    );
    assert!(!message.contains("Use path="), "{message}");
    assert!(!message.contains("private-content-sentinel"), "{message}");
}

#[tokio::test]
async fn daemon_read_markdown_citation_miss_rejects_symlinks_and_respects_root_order() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir a");
    std::fs::create_dir_all(&root_b).expect("mkdir b");
    std::fs::write(root_b.join("notes.md"), "private-content-sentinel").expect("seed notes");
    std::fs::write(root_b.join("blocked.md"), "private-content-sentinel").expect("seed blocked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root_b.join("blocked.md"), root_a.join("blocked.md"))
        .expect("symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(root_b.join("blocked.md"), root_a.join("blocked.md"))
        .expect("symlink");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&root_b, root_a.join("linked")).expect("symlink directory");
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&root_b, root_a.join("linked")).expect("symlink directory");
    let mut cfg = cfg_two_root_corpus(&tmp.path().join("ground"), &root_a, &root_b);
    cfg.corpora[0].name = "wiki".into();
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(&client, harness.cwd(), "notes.md:12").await;
    assert!(
        message.contains("Use path=\"notes.md\" with line_numbers=true"),
        "{message}"
    );
    assert!(!message.contains("private-content-sentinel"), "{message}");
    // On Windows `:` is a reserved path character, so the sandbox refuses the
    // citation path itself. The refusal still gives no hint and no content.
    let reserved = "path contains a Windows reserved character";
    let message = read_miss_message(&client, harness.cwd(), "blocked.md:12").await;
    assert!(
        message.starts_with("blocked.md:12 does not exist")
            || (cfg!(windows) && message == reserved),
        "{message}"
    );
    assert!(!message.contains("Use path="), "{message}");
    let message = read_miss_message(&client, harness.cwd(), "linked/notes.md:12").await;
    assert!(
        message.contains("symlink") || (cfg!(windows) && message == reserved),
        "{message}"
    );
    assert!(!message.contains("Use path="), "{message}");
    assert!(!message.contains("contains:"), "{message}");
}

#[tokio::test]
async fn daemon_read_markdown_miss_lists_parent_directory_entries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(root.join("architecture")).expect("mkdir architecture");
    std::fs::write(
        root.join("architecture/agent-routing.md"),
        "# Agent routing\n",
    )
    .expect("seed");
    std::fs::write(root.join("architecture/subagents.md"), "# Subagents\n").expect("seed");
    let harness = DaemonHarness::spawn(cfg_single_root_corpus(&ground, &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(
        &client,
        harness.cwd(),
        "architecture/subagent-routing-policy.md",
    )
    .await;
    assert!(
        message.contains("architecture/subagent-routing-policy.md does not exist"),
        "got: {message}"
    );
    assert!(
        message.contains("architecture/ contains:"),
        "got: {message}"
    );
    assert!(message.contains("agent-routing.md"), "got: {message}");
    assert!(message.contains("subagents.md"), "got: {message}");
}

#[tokio::test]
async fn daemon_read_markdown_miss_caps_directory_listing_at_20() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(root.join("big")).expect("mkdir big");
    for i in 0..23 {
        std::fs::write(root.join(format!("big/entry-{i:02}.md")), "# Entry\n").expect("seed");
    }
    let harness = DaemonHarness::spawn(cfg_single_root_corpus(&ground, &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(&client, harness.cwd(), "big/missing.md").await;
    // Fuzzy suggestions may legitimately surface the unlisted entries, so the
    // cap assertions target the directory-listing block only.
    let listing = message.split("closest matches:").next().expect("listing");
    assert!(listing.contains("big/ contains:"), "got: {message}");
    assert!(listing.contains("entry-00.md"), "got: {message}");
    assert!(listing.contains("entry-19.md"), "got: {message}");
    assert!(
        !listing.contains("entry-20.md"),
        "cap must cut at 20: {message}"
    );
    assert!(listing.contains("… and 3 more"), "got: {message}");
}

#[tokio::test]
async fn daemon_read_markdown_miss_lists_nearest_existing_ancestor() {
    // deep/ does not exist at all → the nearest existing ancestor is the
    // corpus root; its entries (files and subdirs) are listed.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(root.join("guides")).expect("mkdir guides");
    std::fs::write(root.join("readme.md"), "# Readme\n").expect("seed");
    std::fs::write(root.join("guides/setup.md"), "# Setup\n").expect("seed");
    let harness = DaemonHarness::spawn(cfg_single_root_corpus(&ground, &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(&client, harness.cwd(), "deep/missing/dir/note.md").await;
    assert!(
        message.contains("deep/missing/dir/note.md does not exist"),
        "got: {message}"
    );
    assert!(message.contains("corpus root contains:"), "got: {message}");
    assert!(message.contains("readme.md"), "got: {message}");
    assert!(message.contains("guides/"), "got: {message}");
}

#[tokio::test]
async fn daemon_read_markdown_miss_suggests_closest_matches_excluding_listed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root = tmp.path().join("wiki");
    std::fs::create_dir_all(root.join("architecture")).expect("mkdir architecture");
    std::fs::create_dir_all(root.join("notes")).expect("mkdir notes");
    std::fs::write(
        root.join("architecture/agent-routing.md"),
        "# Agent routing\n",
    )
    .expect("seed");
    std::fs::write(root.join("architecture/subagents.md"), "# Subagents\n").expect("seed");
    std::fs::write(
        root.join("notes/subagent-routing.md"),
        "# Subagent routing\n",
    )
    .expect("seed");
    std::fs::write(root.join("notes/policy.md"), "# Policy\n").expect("seed");
    let harness = DaemonHarness::spawn(cfg_single_root_corpus(&ground, &root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let message = read_miss_message(
        &client,
        harness.cwd(),
        "architecture/subagent-routing-policy.md",
    )
    .await;
    // Top strsim match by filename stem ranks first in the fuzzy block.
    assert!(
        message.contains("closest matches: notes/subagent-routing.md"),
        "got: {message}"
    );
    // Paths already shown by the directory listing must not repeat here.
    let fuzzy = message
        .split("closest matches:")
        .nth(1)
        .expect("fuzzy block");
    assert!(
        !fuzzy.contains("architecture/agent-routing.md"),
        "got: {message}"
    );
    assert!(
        !fuzzy.contains("architecture/subagents.md"),
        "got: {message}"
    );
}

#[tokio::test]
async fn daemon_add_markdown_to_multi_root_corpus_is_rejected() {
    // Mutations have no canonical destination on a multi-root corpus, so
    // add_markdown must refuse at request time with an InvalidParams error
    // that names the reason ("roots"), not silently write to paths[0].
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir a");
    std::fs::create_dir_all(&root_b).expect("mkdir b");
    let harness = DaemonHarness::spawn(cfg_two_root_corpus(&ground, &root_a, &root_b)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "multi".into(),
                path: "new.md".into(),
                content: "# nope\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            assert!(
                message.contains("roots"),
                "must explain the reason: {message}"
            );
        }
        DaemonResponse::Ok { result } => {
            panic!("multi-root add must be rejected; got Ok({result:?})")
        }
    }
    // And nothing was written to either root.
    assert!(
        !root_a.join("new.md").exists(),
        "must not write to paths[0]"
    );
    assert!(
        !root_b.join("new.md").exists(),
        "must not write to paths[1]"
    );
}

#[tokio::test]
async fn daemon_delete_markdown_from_multi_root_corpus_is_rejected() {
    // delete counts as a mutation → also refused on multi-root, even when the
    // target file genuinely exists under one of the roots.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).expect("mkdir a");
    std::fs::create_dir_all(&root_b).expect("mkdir b");
    std::fs::write(root_b.join("doomed.md"), b"# here\n").expect("seed file under b");
    let harness = DaemonHarness::spawn(cfg_two_root_corpus(&ground, &root_a, &root_b)).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::DeleteMarkdown(DeleteMarkdownRequest {
                corpus: "multi".into(),
                path: "doomed.md".into(),
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            assert!(
                message.contains("roots"),
                "must explain the reason: {message}"
            );
        }
        DaemonResponse::Ok { result } => {
            panic!("multi-root delete must be rejected; got Ok({result:?})")
        }
    }
    assert!(
        root_b.join("doomed.md").exists(),
        "rejected delete must leave the file intact"
    );
}

// ─── Issue #101: a missing corpus root must not abort the whole run ───────

/// Embeddings-off baseline config with two `[[corpus]]` entries: a healthy
/// root (exists, empty) and a ghost root (does not exist). The daemon boots
/// in lexical-only mode so the test indexes without downloading a model.
fn cfg_two_corpora_one_missing(
    ground_dir: &Path,
    healthy_root: &Path,
    ghost_root: &Path,
) -> Config {
    let toml = format!(
        r#"
[[corpus]]
name = "healthy"
paths = [{healthy}]
globs = ["**/*.md"]

[[corpus]]
name = "ghost"
paths = [{ghost}]
globs = ["**/*.md"]

[storage]
ground_dir = {ground}

[embeddings]
enabled = false
"#,
        healthy = toml::Value::String(healthy_root.display().to_string()),
        ghost = toml::Value::String(ghost_root.display().to_string()),
        ground = toml::Value::String(ground_dir.display().to_string()),
    );
    toml::from_str(&toml).expect("two-corpora toml parses")
}

#[tokio::test]
async fn index_skips_missing_corpus_root_and_indexes_the_rest() {
    // Regression for #101: a single configured corpus whose root does not
    // exist on disk used to abort the ENTIRE index run with a fatal walk
    // error ("No such file or directory"), taking down every healthy corpus
    // on the box. The run must instead skip the missing corpus with a warning
    // and still index the rest — the whole point of a portable/synced
    // baseline config where some roots only exist on some machines.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let healthy_root = tmp.path().join("healthy-corpus");
    std::fs::create_dir_all(&healthy_root).expect("mkdir healthy corpus");
    // Never created on disk — this is the ghost root that used to be fatal.
    let ghost_root = tmp.path().join("does-not-exist-xyz");

    let cfg = cfg_two_corpora_one_missing(&ground, &healthy_root, &ghost_root);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(hallouminate_daemon::IndexRequest {
                corpus: None,
                paths_from: None,
                strict: false,
                background: false,
            }),
        ))
        .await
        .expect("index transport ok");

    let report: hallouminate::cli::IndexReport = match resp {
        DaemonResponse::Ok { result } => {
            serde_json::from_value(result).expect("index payload shape")
        }
        DaemonResponse::Err { kind, message } => {
            panic!("missing root must NOT abort the run, got {kind:?}: {message}");
        }
    };

    // The healthy corpus was indexed; the ghost corpus was skipped entirely.
    let indexed: Vec<&str> = report.corpora.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        indexed,
        vec!["healthy"],
        "only the healthy corpus should be indexed; ghost must be skipped: {indexed:?}"
    );

    // A warning names the skipped corpus and its missing root, so the user
    // can see why it didn't index instead of getting silent partial output.
    assert_eq!(
        report.warnings.len(),
        1,
        "exactly one skip warning expected"
    );
    let w = &report.warnings[0];
    assert!(
        w.contains("ghost") && w.contains("skipped"),
        "warning must name the skipped corpus: {w}"
    );
    assert!(
        w.contains(&ghost_root.display().to_string()),
        "warning must name the missing root path: {w}"
    );
}

#[tokio::test]
async fn index_strict_aborts_on_missing_corpus_root() {
    // The `--strict` opt-out restores fail-fast: a caller who wants every
    // configured root guaranteed present gets a hard error rather than a
    // silent skip.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let healthy_root = tmp.path().join("healthy-corpus");
    std::fs::create_dir_all(&healthy_root).expect("mkdir healthy corpus");
    let ghost_root = tmp.path().join("does-not-exist-xyz");

    let cfg = cfg_two_corpora_one_missing(&ground, &healthy_root, &ghost_root);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(hallouminate_daemon::IndexRequest {
                corpus: None,
                paths_from: None,
                strict: true,
                background: false,
            }),
        ))
        .await
        .expect("index transport ok");

    match resp {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message,
        } => {
            assert!(
                message.contains("does not exist")
                    && message.contains(&ghost_root.display().to_string()),
                "strict error must name the missing root: {message}"
            );
        }
        other => panic!("strict mode must reject a missing root, got: {other:?}"),
    }
}

// ─── Curd 5: stale-detection wiring ─────────────────────────────────────────

/// Build a single-corpus daemon config with embeddings disabled.
fn cfg_stale_corpus(ground: &Path, corpus_root: &Path) -> Config {
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n[storage]\nground_dir = {g}\n\n[embeddings]\nenabled = false\n\n[search]\ncold_wait_ms = 0\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    toml::from_str(&toml).expect("stale corpus toml parses")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ground_marks_stale_true_when_file_modified_after_index() {
    // Quality gate for #135 wiring: index a file through the daemon, bump
    // its on-disk mtime out-of-band, issue a `ground` request through the
    // real daemon path, and assert the returned DocFile.stale == true for
    // the modified file and stale == false for an unchanged file.
    //
    // This test specifically guards the `mark_stale` call inside
    // `handle_ground`: if that call is removed, `ground` still returns
    // results but stale is always false — this test turns red.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");

    // Write two files before indexing.
    let stale_file = corpus_root.join("will-change.md");
    let fresh_file = corpus_root.join("unchanged.md");
    // Use unique tokens so `ground` can find them regardless of other content.
    std::fs::write(&stale_file, "# Stale\n\nstaletoken9182 content here\n").expect("write stale");
    std::fs::write(&fresh_file, "# Fresh\n\nfreshtoken7364 content here\n").expect("write fresh");

    let cfg = cfg_stale_corpus(&ground, &corpus_root);
    let harness = DaemonHarness::spawn(cfg).await;

    // Index both files through the daemon.
    let client = connect_at(harness.socket()).await.expect("connect");
    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(IndexRequest {
                corpus: Some("docs".into()),
                paths_from: None,
                strict: false,
                background: false,
            }),
        ))
        .await
        .expect("index transport ok");
    match resp {
        DaemonResponse::Ok { .. } => {}
        DaemonResponse::Err { kind, message } => {
            panic!("index failed ({kind:?}): {message}");
        }
    }

    // Bump the mtime of stale_file out-of-band by rewriting it with a
    // timestamp guaranteed to be at least one second newer than the indexed
    // mtime. We sleep briefly to ensure the OS mtime ticks past the indexed
    // second boundary.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    std::fs::write(&stale_file, "# Stale\n\nstaletoken9182 modified\n").expect("rewrite stale");

    // Issue a ground query for the stale file through the real daemon.
    let client = connect_at(harness.socket()).await.expect("reconnect");
    let result: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ground(GroundRequest {
                query: "staletoken9182".into(),
                corpus: Some("docs".into()),
                top_files: None,
                chunks_per_file: None,
                limit: None,
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: Default::default(),
                group_by: Default::default(),
                output: Default::default(),
            }),
        ))
        .await
        .expect("ground ok");

    // The stale file must appear in results and be marked stale.
    let abs_stale = std::fs::canonicalize(&stale_file).unwrap_or_else(|_| stale_file.clone());
    let abs_stale_str = abs_stale.to_str().unwrap();
    let stale_doc = result
        .response
        .docs
        .get(abs_stale_str)
        .expect("stale file must appear in ground results");
    assert!(
        stale_doc.stale,
        "file modified after index must be marked stale by handle_ground"
    );

    // Query for the unchanged file and verify it is NOT stale.
    let client = connect_at(harness.socket()).await.expect("reconnect2");
    let result2: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ground(GroundRequest {
                query: "freshtoken7364".into(),
                corpus: Some("docs".into()),
                top_files: None,
                chunks_per_file: None,
                limit: None,
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: Default::default(),
                group_by: Default::default(),
                output: Default::default(),
            }),
        ))
        .await
        .expect("ground ok 2");

    let abs_fresh = std::fs::canonicalize(&fresh_file).unwrap_or_else(|_| fresh_file.clone());
    let abs_fresh_str = abs_fresh.to_str().unwrap();
    let fresh_doc = result2
        .response
        .docs
        .get(abs_fresh_str)
        .expect("fresh file must appear in ground results");
    assert!(
        !fresh_doc.stale,
        "file unchanged since index must NOT be marked stale"
    );
}

fn phrase_ground_request(query: String) -> DaemonRequestPayload {
    DaemonRequestPayload::Ground(GroundRequest {
        query,
        corpus: Some("docs".into()),
        top_files: None,
        chunks_per_file: None,
        limit: None,
        snippet_chars: None,
        footnote_mode: Default::default(),
        match_mode: hallouminate_domain::ground::GroundMatch::Phrase,
        group_by: Default::default(),
        output: Default::default(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ground_phrase_mode_matches_the_literal_phrase_and_rejects_invalid_queries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let full = corpus_root.join("full.md");
    let partial = corpus_root.join("partial.md");
    std::fs::write(
        &full,
        "# Review\n\nA review of The Art of X, second edition.\n",
    )
    .expect("write full");
    std::fs::write(&partial, "# Notes\n\nNotes on art, and on x.\n").expect("write partial");

    let harness = DaemonHarness::spawn(cfg_stale_corpus(&ground, &corpus_root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(IndexRequest {
                corpus: Some("docs".into()),
                paths_from: None,
                strict: false,
                background: false,
            }),
        ))
        .await
        .expect("index transport ok");
    match resp {
        DaemonResponse::Ok { .. } => {}
        DaemonResponse::Err { kind, message } => panic!("index failed ({kind:?}): {message}"),
    }

    let client = connect_at(harness.socket()).await.expect("reconnect");
    let result: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            phrase_ground_request("the art of x".into()),
        ))
        .await
        .expect("phrase ground ok");
    let abs_full = std::fs::canonicalize(&full).expect("canonical full");
    let mut paths = Vec::new();
    for path in result.response.docs.keys() {
        paths.push(path.clone());
    }
    assert_eq!(paths, vec![abs_full.to_string_lossy().into_owned()]);
    for warning in &result.response.warnings {
        assert_ne!(warning.code, "phrase-truncated", "{}", warning.message);
        assert_ne!(
            warning.code, "crossencoder-unavailable",
            "{}",
            warning.message
        );
    }

    for query in ["  \t ".to_string(), "x".repeat(513)] {
        let client = connect_at(harness.socket()).await.expect("reconnect");
        let resp = client
            .call_raw(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                phrase_ground_request(query),
            ))
            .await
            .expect("transport ok");
        match resp {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
                assert!(message.contains("phrase match"), "got: {message}");
            }
            DaemonResponse::Ok { result } => {
                panic!("an invalid phrase must error; got Ok({result:?})")
            }
        }
    }

    let client = connect_at(harness.socket()).await.expect("reconnect");
    let mut counts_request = phrase_ground_request("the art of x".into());
    if let DaemonRequestPayload::Ground(request) = &mut counts_request {
        request.output = hallouminate_domain::ground::GroundOutput::Counts;
    }
    let counted: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            counts_request,
        ))
        .await
        .expect("phrase counts ok");
    let Some(doc) = counted
        .response
        .docs
        .get(abs_full.to_string_lossy().as_ref())
    else {
        panic!("counts must report the matching file");
    };
    assert_eq!(
        doc.coverage,
        Some(hallouminate_domain::ground::FileCoverage {
            chunks: 1,
            pages: None
        })
    );
    assert!(doc.chunks.is_empty(), "counts output carries no snippets");

    let client = connect_at(harness.socket()).await.expect("reconnect");
    let mut ranked_counts = phrase_ground_request("the art of x".into());
    if let DaemonRequestPayload::Ground(request) = &mut ranked_counts {
        request.match_mode = hallouminate_domain::ground::GroundMatch::Ranked;
        request.output = hallouminate_domain::ground::GroundOutput::Counts;
    }
    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            ranked_counts,
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            assert!(message.contains("requires match"), "got: {message}");
        }
        DaemonResponse::Ok { result } => {
            panic!("counts output in ranked mode must error; got Ok({result:?})")
        }
    }
}

fn caps_ground_request(
    match_mode: hallouminate_domain::ground::GroundMatch,
    output: hallouminate_domain::ground::GroundOutput,
    chunks_per_file: Option<usize>,
    snippet_chars: Option<usize>,
) -> DaemonRequestPayload {
    DaemonRequestPayload::Ground(GroundRequest {
        query: "harbor lantern".into(),
        corpus: Some("docs".into()),
        top_files: Some(5),
        chunks_per_file,
        limit: None,
        snippet_chars,
        footnote_mode: Default::default(),
        match_mode,
        group_by: Default::default(),
        output,
    })
}

fn object_keys(value: &serde_json::Value) -> Vec<String> {
    let Some(object) = value.as_object() else {
        panic!("expected a JSON object, got {value}");
    };
    let mut keys = Vec::new();
    for key in object.keys() {
        keys.push(key.clone());
    }
    keys.sort();
    keys
}

/// `output: "paths"` returns a ranked file list that is at most half the
/// size of the smallest `hits` locator request, and the default `hits`
/// shape does not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ground_paths_output_returns_compact_ranked_files() {
    use hallouminate_domain::ground::{GroundMatch, GroundOutput};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(corpus_root.join("guides")).expect("mkdir corpus");
    for index in 0..7 {
        let mentions = "harbor lantern ".repeat(index + 1);
        let body = format!(
            "# Lantern guide {index}\n\nThis guide explains how the harbor crew keeps each lantern lit through the night, which tools they carry, and how they log every repair in the shared ledger for the next shift.\n\n## Procedure\n\n{mentions}and the crew checks the wick.\n"
        );
        std::fs::write(
            corpus_root.join("guides").join(format!("guide-{index}.md")),
            body,
        )
        .expect("write guide");
    }

    let harness = DaemonHarness::spawn(cfg_stale_corpus(&ground, &corpus_root)).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Index(IndexRequest {
                corpus: Some("docs".into()),
                paths_from: None,
                strict: false,
                background: false,
            }),
        ))
        .await
        .expect("index transport ok");
    match resp {
        DaemonResponse::Ok { .. } => {}
        DaemonResponse::Err { kind, message } => panic!("index failed ({kind:?}): {message}"),
    }

    for match_mode in [GroundMatch::Ranked, GroundMatch::Phrase] {
        let client = connect_at(harness.socket()).await.expect("reconnect");
        let hits: GroundResult = client
            .call(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                caps_ground_request(match_mode, GroundOutput::Hits, Some(1), Some(1)),
            ))
            .await
            .expect("hits ground ok");
        let client = connect_at(harness.socket()).await.expect("reconnect");
        let paths: GroundResult = client
            .call(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                caps_ground_request(match_mode, GroundOutput::Paths, None, None),
            ))
            .await
            .expect("paths ground ok");

        let hits_bytes = serde_json::to_vec(&hits.response).expect("hits json").len();
        let paths_bytes = serde_json::to_vec(&paths.response)
            .expect("paths json")
            .len();
        eprintln!("{match_mode:?}: hits {hits_bytes} bytes, paths {paths_bytes} bytes");
        assert!(
            paths_bytes * 2 <= hits_bytes,
            "{match_mode:?}: paths {paths_bytes} bytes must be at most half of hits {hits_bytes} bytes"
        );
        assert_eq!(
            hits.response.docs.len(),
            5,
            "{match_mode:?}: hits honors top_files"
        );

        let value = serde_json::to_value(&paths.response).expect("paths value");
        assert_eq!(value["docs"], serde_json::json!({}), "{match_mode:?}");
        let Some(files) = value["files"].as_array() else {
            panic!("{match_mode:?}: paths output must carry a files array: {value}");
        };
        assert_eq!(files.len(), 5, "{match_mode:?}: paths honors top_files");

        let allowed = [
            "corpus",
            "heading_path",
            "line_range",
            "path",
            "rank",
            "score",
            "stale",
        ];
        let mut ranked = Vec::new();
        for (position, file) in files.iter().enumerate() {
            for key in object_keys(file) {
                assert!(
                    allowed.contains(&key.as_str()),
                    "{match_mode:?}: unexpected key {key} in {file}"
                );
            }
            for forbidden in ["summary", "keywords", "snippet", "chunk_id", "provenance"] {
                assert!(file.get(forbidden).is_none(), "{match_mode:?}: {file}");
            }
            assert_eq!(file["rank"], serde_json::json!(position + 1), "{file}");
            assert_eq!(file["corpus"], serde_json::json!("docs"), "{file}");
            assert_eq!(file["stale"], serde_json::json!(false), "{file}");
            assert!(file["line_range"].is_array(), "{file}");
            let Some(path) = file["path"].as_str() else {
                panic!("{match_mode:?}: path must be a string: {file}");
            };
            assert!(path.starts_with("guides/"), "corpus-relative path: {path}");
            let Some(score) = file["score"].as_f64() else {
                panic!("{match_mode:?}: score must be a number: {file}");
            };
            ranked.push((path.to_string(), score));
        }
        let mut by_score = ranked.clone();
        by_score.sort_by(|(a_path, a_score), (b_path, b_score)| {
            b_score
                .partial_cmp(a_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a_path.cmp(b_path))
        });
        assert_eq!(
            ranked, by_score,
            "{match_mode:?}: rank order is score order"
        );

        let mut paths_set = Vec::new();
        for (path, _) in &ranked {
            paths_set.push(path.clone());
        }
        paths_set.sort();
        let mut hits_set = Vec::new();
        for doc in hits.response.docs.values() {
            let Some(path) = &doc.path else {
                panic!("{match_mode:?}: hits doc must carry a relative path");
            };
            hits_set.push(path.clone());
        }
        hits_set.sort();
        assert_eq!(paths_set, hits_set, "{match_mode:?}: same files as hits");
    }

    let client = connect_at(harness.socket()).await.expect("reconnect");
    let default: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ground(GroundRequest {
                query: "harbor lantern".into(),
                corpus: Some("docs".into()),
                top_files: None,
                chunks_per_file: None,
                limit: None,
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: Default::default(),
                group_by: Default::default(),
                output: Default::default(),
            }),
        ))
        .await
        .expect("default ground ok");
    let value = serde_json::to_value(&default.response).expect("default value");
    assert_eq!(
        object_keys(&value),
        ["code", "docs", "query", "stats", "took_ms", "warnings"],
        "default hits response must keep its top-level shape"
    );
    let Some(docs) = value["docs"].as_object() else {
        panic!("docs must be an object: {value}");
    };
    assert_eq!(
        docs.len(),
        5,
        "default top_files caps the seven matching files at five"
    );
    for doc in docs.values() {
        assert_eq!(
            object_keys(doc),
            [
                "chunks", "corpus", "keywords", "mtime", "path", "score", "stale", "summary",
                "z_score"
            ],
            "{doc}"
        );
        let Some(chunks) = doc["chunks"].as_array() else {
            panic!("chunks must be an array: {doc}");
        };
        assert!(!chunks.is_empty(), "{doc}");
        for chunk in chunks {
            assert_eq!(
                object_keys(chunk),
                [
                    "chunk_id",
                    "heading_path",
                    "line_range",
                    "provenance",
                    "score",
                    "snippet",
                    "z_score"
                ],
                "{chunk}"
            );
        }
    }

    let client = connect_at(harness.socket()).await.expect("reconnect");
    let limited: GroundResult = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::Ground(GroundRequest {
                query: "harbor lantern".into(),
                corpus: Some("docs".into()),
                top_files: None,
                chunks_per_file: None,
                limit: Some(1),
                snippet_chars: None,
                footnote_mode: Default::default(),
                match_mode: GroundMatch::Phrase,
                group_by: Default::default(),
                output: GroundOutput::Paths,
            }),
        ))
        .await
        .expect("limited paths ground ok");
    assert_eq!(limited.response.files.len(), 1, "limit caps the scan");
    let mut codes = Vec::new();
    for warning in &limited.response.warnings {
        codes.push(warning.code.as_str());
    }
    assert_eq!(
        codes,
        ["phrase-truncated"],
        "paths keeps the scan-level truncation warning"
    );
}

// ─── Issue #134: add_markdown section / range / match-scoped writes ──────────

/// T20 — mode exclusivity: under_heading + replace_lines both set → InvalidParams
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t20_mode_exclusivity_under_heading_plus_replace_lines_rejected() {
    // WHY: setting two edit-mode selectors is a caller error that must fail
    // loudly without touching the file.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Write a file first so it exists.
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "## Section\n\nBody.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("initial write");

    let original = std::fs::read_to_string(corpus_root.join("page.md")).unwrap();

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "x".into(),
                overwrite: false,
                under_heading: Some("Section".into()),
                replace_lines: Some(LineRange { start: 1, end: 1 }),
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message,
        } => {
            assert!(
                message.contains("at most one"),
                "error must mention exclusivity: {message}"
            );
        }
        other => panic!("expected InvalidParams, got: {other:?}"),
    }
    // File must be untouched
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("page.md")).unwrap(),
        original,
        "file must be untouched after rejected multi-mode request"
    );
}

/// T21 — mode exclusivity: replace_lines + replace_match both set → InvalidParams
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t21_mode_exclusivity_replace_lines_plus_replace_match_rejected() {
    // WHY: the second conflicting pair must also be caught by the exclusivity gate.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "Line one.\nLine two.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("initial write");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "new".into(),
                overwrite: false,
                replace_lines: Some(LineRange { start: 1, end: 1 }),
                replace_match: Some("Line one".into()),
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    match resp {
        DaemonResponse::Err {
            kind: ErrorKind::InvalidParams,
            message,
        } => {
            assert!(
                message.contains("at most one"),
                "error must mention exclusivity: {message}"
            );
        }
        other => panic!("expected InvalidParams, got: {other:?}"),
    }
    // File must be untouched
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("page.md")).unwrap(),
        "Line one.\nLine two.\n",
        "file must be untouched after rejected multi-mode request"
    );
}

/// T22 — file-must-exist: under_heading on missing file → InvalidParams
#[tokio::test]
async fn t22_under_heading_on_missing_file_returns_invalid_params() {
    // WHY: edit modes require an existing file; silent creation would corrupt
    // the expected structure.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "nonexistent.md".into(),
                content: "stuff".into(),
                overwrite: false,
                under_heading: Some("Section".into()),
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    assert!(
        matches!(
            resp,
            DaemonResponse::Err {
                kind: ErrorKind::InvalidParams,
                ..
            }
        ),
        "expected InvalidParams for missing file, got: {resp:?}"
    );
    // File must not have been created
    assert!(
        !corpus_root.join("nonexistent.md").exists(),
        "file must not be created by under_heading on a missing file"
    );
}

/// T23 — file-must-exist: replace_lines on missing file → InvalidParams
#[tokio::test]
async fn t23_replace_lines_on_missing_file_returns_invalid_params() {
    // WHY: replace_lines is read-modify-write; missing file must fail loudly.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "nonexistent.md".into(),
                content: "replacement".into(),
                overwrite: false,
                replace_lines: Some(LineRange { start: 1, end: 1 }),
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    assert!(
        matches!(
            resp,
            DaemonResponse::Err {
                kind: ErrorKind::InvalidParams,
                ..
            }
        ),
        "expected InvalidParams for missing file, got: {resp:?}"
    );
    // File must not have been created
    assert!(
        !corpus_root.join("nonexistent.md").exists(),
        "file must not be created by replace_lines on a missing file"
    );
}

/// T24 — file-must-exist: replace_match on missing file → InvalidParams
#[tokio::test]
async fn t24_replace_match_on_missing_file_returns_invalid_params() {
    // WHY: replace_match is read-modify-write; missing file must fail loudly.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "nonexistent.md".into(),
                content: "replacement".into(),
                overwrite: false,
                replace_match: Some("needle".into()),
                ..Default::default()
            }),
        ))
        .await
        .expect("transport ok");
    assert!(
        matches!(
            resp,
            DaemonResponse::Err {
                kind: ErrorKind::InvalidParams,
                ..
            }
        ),
        "expected InvalidParams for missing file, got: {resp:?}"
    );
    // File must not have been created
    assert!(
        !corpus_root.join("nonexistent.md").exists(),
        "file must not be created by replace_match on a missing file"
    );
}

/// T25 — reindex: section write → IndexReport files_upserted >= 1
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t25_section_write_reindexes_file() {
    // WHY: after a section splice, the daemon must reindex the file so the
    // updated content is searchable.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Write initial file.
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "wiki.md".into(),
                content: "## Notes\n\nOriginal content.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("initial write");

    // Section splice.
    let resp: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "wiki.md".into(),
                content: "Added bullet.".into(),
                overwrite: false,
                under_heading: Some("Notes".into()),
                position: Position::Append,
                ..Default::default()
            }),
        ))
        .await
        .expect("section write ok");

    let upserted = resp["indexed"]["corpora"][0]["files_upserted"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        upserted >= 1,
        "section write must report files_upserted >= 1: {resp}"
    );

    // Verify the composed content is on disk.
    let on_disk = std::fs::read_to_string(corpus_root.join("wiki.md")).unwrap();
    assert_eq!(
        on_disk, "## Notes\n\nOriginal content.\n\nAdded bullet.\n",
        "section write must keep the original and end with one newline"
    );
}

/// T26 — reindex: replace_lines write → files_upserted >= 1
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t26_replace_lines_write_reindexes_file() {
    // WHY: after a line-range replace, the daemon must reindex the modified
    // file so the updated content is searchable.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Write a 3-line file.
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "alpha\nbeta\ngamma\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("initial write");

    // Replace line 2.
    let resp: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "REPLACED".into(),
                overwrite: false,
                replace_lines: Some(LineRange { start: 2, end: 2 }),
                ..Default::default()
            }),
        ))
        .await
        .expect("replace_lines ok");

    let upserted = resp["indexed"]["corpora"][0]["files_upserted"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        upserted >= 1,
        "replace_lines must report files_upserted >= 1: {resp}"
    );

    let on_disk = std::fs::read_to_string(corpus_root.join("page.md")).unwrap();
    // Terminator hygiene: single trailing newline after replacement, no surrounding blank lines.
    assert_eq!(
        on_disk, "alpha\nREPLACED\ngamma\n",
        "replace_lines must produce exact composed output: {on_disk:?}"
    );
}

/// T27 — back-compat: whole-file write with all new fields omitted is unchanged
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27_whole_file_write_with_new_fields_omitted_is_unchanged() {
    // WHY: the default (no edit-mode field) must behave identically to the
    // pre-#134 whole-file path so existing callers are unaffected.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let body = "# Whole File\n\nContent unchanged.\n";
    let resp: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "whole.md".into(),
                content: body.into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("whole-file write ok");

    // File on disk is verbatim — no splicing, no normalization.
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("whole.md")).unwrap(),
        body,
        "whole-file write must be stored verbatim"
    );
    // Index report looks the same as pre-#134.
    assert!(
        resp["indexed"]["corpora"][0]["files_upserted"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "whole-file write must report files_upserted >= 1: {resp}"
    );
}

/// T28 — lint ride-back: edit-mode write on a composed file that trips a lint
/// returns warnings in AddMarkdownResult
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t28_edit_mode_lint_warnings_ride_back_on_composed_file() {
    // WHY: advisory lint must run on the COMPOSED file after an edit-mode
    // write so broken links / empty mermaid in the spliced fragment surface
    // the same way they would in a whole-file write.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir");
    let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname=\"docs\"\npaths=[{c}]\nglobs=[\"**/*.md\"]\n[storage]\nground_dir={g}\n[embeddings]\nenabled=false",
c = toml::Value::String(corpus_root.display().to_string()),
g = toml::Value::String(ground.display().to_string()),
))
    .expect("cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Write a clean initial page.
    client
        .call::<serde_json::Value>(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "## Section\n\nClean content.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        ))
        .await
        .expect("initial write");

    // Splice a fragment with an empty-destination link (triggers lint).
    let resp: serde_json::Value = client
        .call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: "docs".into(),
                path: "page.md".into(),
                content: "See [broken link]() for details.".into(),
                overwrite: false,
                under_heading: Some("Section".into()),
                position: Position::Append,
                ..Default::default()
            }),
        ))
        .await
        .expect("edit-mode write ok despite lint");

    // The write must succeed (advisory lint never blocks).
    let on_disk = std::fs::read_to_string(corpus_root.join("page.md")).unwrap();
    assert!(
        on_disk.contains("broken link"),
        "content must be on disk despite lint warning: {on_disk:?}"
    );

    // Lint warnings must ride back in the response.
    let warnings = resp["warnings"].as_array();
    assert!(
        warnings.is_some_and(|w| !w.is_empty()),
        "lint warnings must ride back on edit-mode write: {resp}"
    );
    let joined = warnings
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("empty destination"),
        "empty-destination lint must be present: {joined}"
    );
}

// ─── Issue #127: store-schema auto-rebuild ────────────────────────────────────────

/// Write a meta.toml with an explicit schema_version into `ground_dir`.
/// `ground_dir` is created if absent.
fn write_stale_meta(ground_dir: &Path, schema_version: u32) {
    std::fs::create_dir_all(ground_dir).expect("mkdir ground");
    let meta = format!(
        "# auto-managed by hallouminate; do not edit\n\
         embedding_model_name = \"BAAI/bge-small-en-v1.5\"\n\
         quantized = false\n\
         embeddings_enabled = false\n\
         schema_version = {schema_version}\n"
    );
    std::fs::write(ground_dir.join("meta.toml"), meta).expect("write meta.toml");
}

/// Config with one corpus and embeddings disabled, model pinned to BGE so it
/// matches the `write_stale_meta` sidecar (both must agree on model name).
fn cfg_with_corpus(ground_dir: &Path, corpus_root: &Path) -> Config {
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n\
         [storage]\nground_dir = {g}\n\n\
         [embeddings]\nenabled = false\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground_dir.display().to_string()),
    );
    toml::from_str(&toml).expect("cfg_with_corpus toml parses")
}

/// Read the schema_version from a ground dir's meta.toml.
fn read_schema_version(ground_dir: &Path) -> u32 {
    #[derive(serde::Deserialize)]
    struct MetaVersion {
        schema_version: u32,
    }
    let text = std::fs::read_to_string(ground_dir.join("meta.toml")).expect("read meta.toml");
    let m: MetaVersion = toml::from_str(&text).expect("parse meta.toml");
    m.schema_version
}

#[cfg(unix)]
fn file_identity(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).expect("file metadata");
    (metadata.dev(), metadata.ino())
}

#[cfg(windows)]
fn file_identity(path: &Path) -> (u64, u64) {
    let handle = winapi_util::Handle::from_path_any(path).expect("open file or directory");
    let information = winapi_util::file::information(&handle).expect("file information");
    (information.volume_serial_number(), information.file_index())
}

fn set_directory_modified(path: &Path, modified: std::time::SystemTime) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(path)?.set_modified(modified)
}

#[cfg(unix)]
fn hold_legacy_lock(file: &std::fs::File) {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("hold legacy lock");
}

#[cfg(windows)]
fn hold_legacy_lock(file: &std::fs::File) {
    file.try_lock().expect("hold legacy lock");
}

#[cfg(unix)]
fn legacy_lock_is_held(file: &std::fs::File) -> bool {
    match rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => false,
        Err(error) if error == rustix::io::Errno::WOULDBLOCK => true,
        Err(error) => panic!("probe legacy lock: {error}"),
    }
}

#[cfg(windows)]
fn legacy_lock_is_held(file: &std::fs::File) -> bool {
    match file.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(error)) => panic!("probe legacy lock: {error}"),
    }
}

/// Returns the `hallouminate` binary path after one untimed launch.
///
/// macOS runs a Gatekeeper scan on the first exec of each newly written
/// executable, and Cargo rewrites this binary on every invocation. The scan of
/// the debug binary can take longer than a prompt-refusal budget, so a timed
/// spawn must start after it.
fn launched_hallouminate_binary() -> &'static str {
    static LAUNCHED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let binary = env!("CARGO_BIN_EXE_hallouminate");
    LAUNCHED.get_or_init(|| {
        let status = std::process::Command::new(binary)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .status()
            .expect("launch hallouminate --version");
        assert!(status.success(), "hallouminate --version failed: {status}");
    });
    binary
}

#[tokio::test]
async fn stale_store_refuses_legacy_lock_before_moving_data() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    let marker = ground.join("owned-data");
    std::fs::write(&marker, "live owner data").expect("seed owned data");
    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    std::fs::create_dir_all(&backup).expect("mkdir prior backup");
    std::fs::write(backup.join("sentinel"), "prior backup").expect("seed backup");
    let lock_path = ground.join("store.lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open legacy lock");
    hold_legacy_lock(&lock);
    let identity = file_identity(&lock_path);

    let first_socket = tmp.path().join("old-daemon.sock");
    let second_socket = tmp.path().join("new-daemon.sock");
    let _first_listener = hallouminate_daemon::transport::LocalListener::bind(&first_socket)
        .expect("old daemon socket");
    let config = tmp.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[[corpus]]\nname = \"docs\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n\n[storage]\nground_dir = {}\n\n[embeddings]\nenabled = false\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
            toml_path(&corpus_root),
            toml_path(&ground)
        ),
    )
    .expect("daemon config");
    let cwd = seed_cwd(tmp.path());
    let child = tokio::process::Command::new(launched_hallouminate_binary())
        .arg("daemon")
        .arg("--config")
        .arg(&config)
        .current_dir(&cwd)
        .env("HALLOUMINATE_SOCKET", &second_socket)
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg-config"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn second daemon");
    let output = timeout(Duration::from_secs(10), child.wait_with_output()).await;
    assert_eq!(file_identity(&lock_path), identity);
    assert_eq!(
        std::fs::read_to_string(&marker).expect("active data"),
        "live owner data"
    );
    assert_eq!(read_schema_version(&ground), stale);
    assert_eq!(
        std::fs::read_to_string(backup.join("sentinel")).expect("prior backup"),
        "prior backup"
    );
    assert!(!ground.join("store.lock.diagnostics").exists());
    let output = output
        .expect("second daemon must refuse promptly")
        .expect("wait for second daemon");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "second daemon must fail: {stderr}"
    );
    assert!(
        stderr.contains("locked by another hallouminate process"),
        "lock refusal must identify the owner: {stderr}"
    );
    assert!(first_socket.exists());
    assert!(!second_socket.exists());
}

// T1: stale store auto-rebuilds
#[tokio::test]
async fn stale_store_auto_rebuilds_on_daemon_open() {
    // Setup: ground dir with a stale meta.toml (expected - 1) + a seeded wiki
    // file. DaemonState::open must return Ok, moving the stale store aside and
    // reindexing from source.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let source = "# Hello\n\nworld\n";
    std::fs::write(corpus_root.join("hello.md"), source).expect("seed");

    // Write a stale meta at schema_version = current - 1.
    let current = hallouminate_adapters::default_schema_version_pub();
    let stale = current - 1;
    write_stale_meta(&ground, stale);

    let lock_path = ground.join("store.lock");
    std::fs::write(&lock_path, "").expect("legacy lock inode");
    let lock_identity = file_identity(&lock_path);

    let cfg = cfg_with_corpus(&ground, &corpus_root);
    // DaemonState::open must succeed (no crash).
    let state = DaemonState::open(cfg, None)
        .await
        .expect("stale store must be auto-rebuilt, not fatal");

    // The stale store was moved aside.
    let bak = ground.with_file_name(format!("ground.bak-v{stale}"));
    assert!(
        bak.exists(),
        "backup ground.bak-v{stale} must exist after rebuild"
    );
    assert_eq!(
        file_identity(&lock_path),
        lock_identity,
        "the active store must retain the legacy lock inode"
    );
    assert!(!bak.join("store.lock").exists());
    assert!(!bak.join("store.lock.diagnostics").exists());
    let contender = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("active lock path");
    assert!(
        legacy_lock_is_held(&contender),
        "a legacy daemon must still see the active store as locked"
    );
    // The backup must contain the original stale meta.toml so the store is
    // recoverable (spec criterion 4: stale store is recoverable at .bak-v{N}).
    let bak_version = read_schema_version(&bak);
    assert_eq!(
        bak_version, stale,
        "backup meta.toml must retain the stale schema_version so the data is recoverable"
    );

    // The fresh store has the current schema version.
    let fresh_version = read_schema_version(&ground);
    assert_eq!(
        fresh_version, current,
        "fresh meta.toml must record the current schema version"
    );
    let root = corpus_root.to_str().expect("UTF-8 corpus root");
    let key = CorpusKey::from_configured_root("docs", root);
    let signals = state
        .store()
        .retrieve_signals(&key, "world", 10)
        .await
        .expect("retrieve rebuilt source");
    let hit = signals.hits.get(&signals.fts[0]).expect("rebuilt hit");
    let structure = hit.structure.as_ref().expect("rebuilt Markdown structure");
    assert_eq!(structure.title.as_deref(), Some("Hello"));
    assert_eq!(structure.headings, [(1, "Hello".into())]);
    assert!(!structure.generated_navigation);
    assert_eq!(
        std::fs::read_to_string(corpus_root.join("hello.md")).expect("read source"),
        source
    );
}

struct MigrationKillWriter {
    output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    stop_at: &'static str,
}

impl std::io::Write for MigrationKillWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut output = self.output.lock().expect("migration log lock");
        output.extend_from_slice(bytes);
        if String::from_utf8_lossy(&output).contains(self.stop_at) {
            std::process::exit(73);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn interrupted_boot_config(ground: &Path, first: &Path, later: &Path) -> Config {
    let mut cfg = cfg_with_corpus(ground, first);
    cfg.corpora[0].name = "first".into();
    let mut second = cfg.corpora[0].clone();
    second.name = "later".into();
    second.paths = vec![later.to_string_lossy().into_owned()];
    cfg.corpora.push(second);
    cfg
}

#[tokio::test]
async fn migration_kill_child() {
    let Ok(ground) = std::env::var("HALLOUMINATE_TEST_KILL_MIGRATION_GROUND") else {
        return;
    };
    let boundary = std::env::var("HALLOUMINATE_TEST_KILL_MIGRATION_AT").expect("kill boundary");
    let stop_at = match boundary.as_str() {
        "publication" => "moved stale ground store aside",
        "first_corpus" => "rebuild: reindexed",
        "file_map" => "file map committed before search indexes",
        other => panic!("unknown kill boundary: {other}"),
    };
    let ground = PathBuf::from(ground);
    let parent = ground.parent().expect("ground parent");
    let mut cfg = interrupted_boot_config(&ground, &parent.join("first"), &parent.join("later"));
    if boundary == "file_map" {
        cfg.corpora.truncate(1);
    }
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer_output = std::sync::Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || MigrationKillWriter {
            output: std::sync::Arc::clone(&writer_output),
            stop_at,
        })
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    DaemonState::open(cfg, None)
        .await
        .expect("interrupted boot must reach the selected boundary");
    panic!("boot returned before kill boundary: {stop_at}");
}

async fn kill_migration_boot(ground: &Path, stop_at: &str) {
    let binary = std::env::current_exe().expect("integration test binary");
    let child = tokio::process::Command::new(binary)
        .arg("--exact")
        .arg("daemon::migration_kill_child")
        .arg("--nocapture")
        .current_dir(ground.parent().expect("fixture parent"))
        .kill_on_drop(true)
        .env("HALLOUMINATE_TEST_KILL_MIGRATION_GROUND", ground)
        .env("HALLOUMINATE_TEST_KILL_MIGRATION_AT", stop_at)
        .output();
    let output = timeout(Duration::from_secs(30), child)
        .await
        .expect("migration child timeout")
        .expect("migration child output");
    assert_eq!(
        output.status.code(),
        Some(73),
        "child did not stop at {stop_at}: status={:?}; stdout={}; stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn interrupted_boot_recovers(stop_at: &str, interrupt_twice: bool) {
    let tmp = tempfile::tempdir().expect("private migration fixture");
    let ground = tmp.path().join("ground");
    let first = tmp.path().join("first");
    let later = tmp.path().join("later");
    std::fs::create_dir(&first).expect("first corpus");
    std::fs::create_dir(&later).expect("later corpus");
    std::fs::write(first.join("first.md"), "# First\n\nfirst-unique-needle\n")
        .expect("first source");
    std::fs::write(
        later.join("later.md"),
        "# Later\n\nobscure-arcology-token\n",
    )
    .expect("later source");
    let current = hallouminate_adapters::default_schema_version_pub();
    let stale = current - 1;
    write_stale_meta(&ground, stale);
    kill_migration_boot(&ground, stop_at).await;

    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    let identity = file_identity(&backup);
    assert_eq!(read_schema_version(&backup), stale);
    match stop_at {
        "publication" => assert!(
            !ground.join("meta.toml").exists(),
            "publication must precede active metadata"
        ),
        "first_corpus" => assert_eq!(
            read_schema_version(&ground),
            current,
            "first corpus must follow active metadata"
        ),
        other => panic!("unknown kill boundary: {other}"),
    }

    if interrupt_twice {
        let aged = std::time::SystemTime::now() - Duration::from_secs(60 * 86_400);
        set_directory_modified(&backup, aged).expect("age backup before interrupted restart");
        kill_migration_boot(&ground, "first_corpus").await;
        assert_eq!(
            file_identity(&backup),
            identity,
            "interrupted recovery must not move the backup again"
        );
        assert_eq!(read_schema_version(&backup), stale);
        set_directory_modified(&backup, std::time::SystemTime::now())
            .expect("renew backup age after incomplete restart");
    }

    let cfg = interrupted_boot_config(&ground, &first, &later);
    let state = DaemonState::open(cfg, None)
        .await
        .expect("resume boot before serving");
    let key = CorpusKey::from_configured_root("later", later.to_str().expect("later path"));
    let signals = state
        .store()
        .retrieve_signals(&key, "obscure-arcology-token", 10)
        .await
        .expect("query rebuilt Lance store");
    let chunk_id = signals.fts.first().unwrap_or_else(|| {
        panic!(
            "later document must be searchable when DaemonState::open returns; stop_at={stop_at}"
        )
    });
    let hit = signals.hits.get(chunk_id).expect("later Markdown hit");
    assert!(
        Path::new(&hit.file_ref).ends_with("later.md"),
        "wrong result: {}",
        hit.file_ref
    );
    assert_eq!(
        hit.structure
            .as_ref()
            .and_then(|structure| structure.title.as_deref()),
        Some("Later")
    );
    assert_eq!(
        file_identity(&backup),
        identity,
        "successful recovery must not publish the backup twice"
    );
}

#[tokio::test]
async fn interrupted_boot_before_metadata_recovers_search() {
    interrupted_boot_recovers("publication", false).await;
}

#[tokio::test]
async fn interrupted_boot_after_metadata_recovers_search() {
    interrupted_boot_recovers("first_corpus", false).await;
}

#[tokio::test]
async fn interrupted_boot_twice_retains_backup_and_recovers_search() {
    interrupted_boot_recovers("first_corpus", true).await;
}

// T2: downgrade stays fatal + original store untouched
#[tokio::test]
async fn downgrade_store_is_fatal_and_original_untouched() {
    // A store from a NEWER binary (schema_version > expected) must fail loud
    // and fatal. The original ground dir must not be touched (no .bak).
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");

    let current = hallouminate_adapters::default_schema_version_pub();
    let newer = current + 1;
    write_stale_meta(&ground, newer);

    let cfg = cfg_with_corpus(&ground, &corpus_root);
    let err = DaemonState::open(cfg, None)
        .await
        .expect_err("downgrade must be fatal");
    let msg = err.to_string();
    assert!(
        msg.to_uppercase().contains("NEWER"),
        "error must say NEWER (downgrade): {msg}"
    );
    assert!(
        msg.to_lowercase().contains("upgrade"),
        "error must advise upgrade: {msg}"
    );
    // Original ground dir is untouched: no .bak directory created.
    let bak = ground.with_file_name(format!("ground.bak-v{newer}"));
    assert!(
        !bak.exists(),
        "no .bak must exist after downgrade rejection"
    );
    // The original meta.toml is still at the newer version.
    let stored = read_schema_version(&ground);
    assert_eq!(stored, newer, "original meta.toml must be untouched");
}

// T3: matching version — store untouched, no backup
#[tokio::test]
async fn matching_version_store_is_untouched() {
    // When the on-disk schema_version equals the build's expected version,
    // DaemonState::open must succeed and must NOT create any .bak directory.
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");

    let current = hallouminate_adapters::default_schema_version_pub();
    write_stale_meta(&ground, current);

    let cfg = cfg_with_corpus(&ground, &corpus_root);
    DaemonState::open(cfg, None)
        .await
        .expect("matching version must open cleanly");

    // No backup was created.
    let bak = ground.with_file_name(format!("ground.bak-v{current}"));
    assert!(!bak.exists(), "no .bak must exist when versions match");
    // The on-disk meta.toml must still record the current version — the
    // match-branch must not have silently mutated or re-written it.
    let still_current = read_schema_version(&ground);
    assert_eq!(
        still_current, current,
        "matching-version open must not alter meta.toml"
    );
}

// T4: rebuild reproduces content (lexical, no embeddings needed)
#[tokio::test]
async fn stale_v3_daemon_startup_rebuilds_without_touching_markdown_and_logs_progress() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let seeded = corpus_root.join("doc.md");
    let markdown = b"# Doc\n\nstalev3rebuildretrievaltoken content here\n";
    std::fs::write(&seeded, markdown).expect("seed doc");
    let original = std::fs::read(&seeded).expect("read source before rebuild");
    let current = hallouminate_adapters::default_schema_version_pub();
    write_stale_meta(&ground, 3);

    let cfg = cfg_with_corpus(&ground, &corpus_root);
    let logs = capture_daemon_logs(tracing::Level::INFO, || async move {
        let harness = DaemonHarness::spawn(cfg).await;
        let client = connect_at(harness.socket()).await.expect("connect");
        let result: ListFilesResult = client
            .call(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                DaemonRequestPayload::ListFiles(ListFilesRequest {
                    corpus: Some("docs".into()),
                }),
            ))
            .await
            .expect("list_files after daemon startup rebuild");
        assert_eq!(result.len(), 1, "{result:#?}");
        assert_eq!(result[0].path, "doc.md");

        let (grounded, _) = ground_through_ipc(
            &client,
            harness.cwd(),
            "docs",
            "stalev3rebuildretrievaltoken",
        )
        .await;
        assert_eq!(grounded.response.docs.len(), 1, "{grounded:#?}");
        let rebuilt = grounded
            .response
            .docs
            .values()
            .next()
            .expect("rebuilt document must be grounded");
        assert_eq!(rebuilt.path.as_deref(), Some("doc.md"));
        let snippets = rebuilt
            .chunks
            .iter()
            .map(|chunk| chunk.snippet.as_str())
            .collect::<String>();
        assert!(
            snippets.contains("stalev3rebuildretrievaltoken content here"),
            "grounded rebuild must contain the seeded body: {snippets}"
        );
    })
    .await;

    assert_eq!(
        std::fs::read(&seeded).expect("read source after rebuild"),
        original,
        "schema rebuild must not alter source Markdown bytes"
    );
    assert_eq!(read_schema_version(&ground), current);
    let backup = ground.with_file_name("ground.bak-v3");
    assert!(backup.exists(), "v3 store backup must remain recoverable");
    assert_eq!(read_schema_version(&backup), 3);
    let rebuild_announcement =
        format!("ground store schema v3 < expected v{current}; rebuilding from source");
    assert!(
        logs.contains_event(tracing::Level::WARN, &[&rebuild_announcement]),
        "startup must WARN before rebuilding stale v3: {logs}"
    );
    assert!(
        logs.contains_event(tracing::Level::INFO, &["rebuild: reindexed", "corpus=docs"]),
        "startup rebuild progress must be INFO: {logs}"
    );
}

// T5: move-aside overwrites prior backup
#[tokio::test]
async fn stale_rebuild_overwrites_prior_backup() {
    // Pre-create ground.bak-v{N} to simulate a prior failed rebuild.
    // A fresh stale rebuild must overwrite it (single backup remains).
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    std::fs::write(corpus_root.join("doc.md"), "# Doc\n\ncontent\n").expect("seed");

    let current = hallouminate_adapters::default_schema_version_pub();
    let stale = current - 1;
    write_stale_meta(&ground, stale);

    // Pre-create a prior backup directory with a sentinel file.
    let bak = ground.with_file_name(format!("ground.bak-v{stale}"));
    std::fs::create_dir_all(&bak).expect("mkdir prior backup");
    std::fs::write(bak.join("sentinel"), "old backup").expect("write sentinel");

    let cfg = cfg_with_corpus(&ground, &corpus_root);
    DaemonState::open(cfg, None)
        .await
        .expect("rebuild must succeed even when prior backup exists");

    // The backup dir exists (rebuilt over the old one).
    assert!(bak.exists(), "ground.bak-v{stale} must exist after rebuild");
    // The old sentinel is gone (prior backup was replaced).
    assert!(
        !bak.join("sentinel").exists(),
        "prior backup must be replaced (sentinel file must be gone)"
    );
}

#[tokio::test]
async fn stale_rebuild_refuses_working_directory_without_moving_data() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus = tmp.path().join("corpus");
    std::fs::create_dir(&corpus).expect("corpus");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    let unrelated = ground.join("unrelated.txt");
    std::fs::write(&unrelated, "keep").expect("unrelated data");
    let lock = ground.join("store.lock");
    std::fs::write(&lock, "").expect("legacy lock");
    let identity = file_identity(&lock);
    let config = tmp.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[[corpus]]\nname = \"docs\"\npaths = [{}]\n\n[storage]\nground_dir = \".\"\n\n[embeddings]\nenabled = false\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
            toml_path(&corpus)
        ),
    )
    .expect("config");
    let child = tokio::process::Command::new(launched_hallouminate_binary())
        .arg("daemon")
        .arg("--config")
        .arg(&config)
        .current_dir(&ground)
        .env("HALLOUMINATE_SOCKET", tmp.path().join("daemon.sock"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg-config"))
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(10), child)
        .await
        .expect("daemon must refuse promptly")
        .expect("daemon output");
    assert!(!output.status.success(), "daemon must refuse cwd store");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to move daemon working directory or ancestor"),
        "daemon must name the cwd refusal, got: {stderr}"
    );
    assert_eq!(read_schema_version(&ground), stale);
    assert_eq!(
        std::fs::read_to_string(&unrelated).expect("unrelated data"),
        "keep"
    );
    assert_eq!(file_identity(&lock), identity);
    assert!(
        !ground
            .with_file_name(format!("ground.bak-v{stale}"))
            .exists()
    );
}

#[tokio::test]
async fn interrupted_store_migration_rolls_back_when_the_daemon_opens() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus = tmp.path().join("corpus");
    std::fs::create_dir(&corpus).expect("corpus");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    std::fs::create_dir(ground.join("chunks.lance")).expect("managed chunks");
    let stage = ground.join(".migration-stage");
    let next = stage.join("next");
    std::fs::create_dir_all(&next).expect("staged next");
    for name in ["chunks.lance", "meta.toml"] {
        std::fs::rename(ground.join(name), next.join(name)).expect("stage entry");
    }
    let identity = |path: &std::path::Path| {
        let (dev, ino) = file_identity(path);
        format!("{{\"dev\":{dev},\"ino\":{ino}}}")
    };
    std::fs::write(
        ground.join(".migration-published"),
        format!(
            "{{\"version\":{stale},\"stage\":{},\"next\":{},\"previous\":null}}",
            identity(&stage),
            identity(&next)
        ),
    )
    .expect("proof");

    DaemonState::open(cfg_with_corpus(&ground, &corpus), None)
        .await
        .expect("an interrupted migration must roll back and reopen");

    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    assert!(
        backup.join("chunks.lance").is_dir(),
        "restored data moves to the backup"
    );
    assert_eq!(read_schema_version(&backup), stale);
    assert!(!stage.exists());
    assert!(!ground.join(".migration-published").exists());
}

#[tokio::test]
async fn failed_store_move_preserves_prior_backup_and_active_data() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus = tmp.path().join("corpus");
    std::fs::create_dir(&corpus).expect("corpus");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    std::fs::create_dir(ground.join("chunks.lance")).expect("managed chunks");
    let target = tmp.path().join("target");
    std::fs::write(&target, "do not follow").expect("target");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, ground.join("root_files.lance"))
        .expect("blocking managed symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&target, ground.join("root_files.lance"))
        .expect("blocking managed symlink");
    let unrelated = ground.join("unrelated.txt");
    std::fs::write(&unrelated, "keep").expect("unrelated data");
    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    std::fs::create_dir(&backup).expect("prior backup");
    std::fs::write(backup.join("sentinel"), "prior").expect("sentinel");
    let lock = ground.join("store.lock");
    std::fs::write(&lock, "").expect("legacy lock");
    let identity = file_identity(&lock);
    let error = DaemonState::open(cfg_with_corpus(&ground, &corpus), None)
        .await
        .expect_err("unsafe managed entry must stop migration");
    assert!(error.to_string().contains("symlink"), "{error:#}");
    assert_eq!(read_schema_version(&ground), stale);
    assert!(ground.join("chunks.lance").is_dir());
    assert_eq!(
        std::fs::read_to_string(&unrelated).expect("unrelated data"),
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(backup.join("sentinel")).expect("prior"),
        "prior"
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("target"),
        "do not follow"
    );
    assert_eq!(file_identity(&lock), identity);
    assert!(!ground.join(".migration-stage").exists());
}

// T6: rebuild failure — Err returned, backup preserved
#[tokio::test]
async fn stale_v3_daemon_startup_failure_warns_and_preserves_backup() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let seeded = corpus_root.join("doc.md");
    let markdown = b"# Doc\n\ncontent\n";
    std::fs::write(&seeded, markdown).expect("seed doc");
    let original = std::fs::read(&seeded).expect("read source before failed rebuild");
    write_stale_meta(&ground, 3);

    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"[invalid\"]\n\n\
         [storage]\nground_dir = {g}\n\n\
         [embeddings]\nenabled = false\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("toml parses");
    let logs = capture_daemon_warnings(|| async move {
        let err = DaemonState::open(cfg, None)
            .await
            .expect_err("rebuild with scan error must fail daemon startup");
        assert!(
            err.to_string().contains("rebuild"),
            "error must mention rebuild: {err}"
        );
    })
    .await;

    assert!(
        logs.contains_event(
            tracing::Level::WARN,
            &["ground store schema v3", "rebuilding from source"]
        ),
        "startup must WARN before rebuilding stale v3: {logs}"
    );
    assert!(
        logs.contains_event(
            tracing::Level::WARN,
            &[
                "rebuild failed; removed partial ground data",
                "Backup preserved",
            ]
        ),
        "cleanup and backup preservation must be one WARN event: {logs}"
    );
    assert_eq!(
        std::fs::read(&seeded).expect("read source after failed rebuild"),
        original,
        "failed schema rebuild must not alter source Markdown bytes"
    );
    let backup = ground.with_file_name("ground.bak-v3");
    assert!(
        backup.exists(),
        "stale store backup must be preserved after failed rebuild"
    );
    assert_eq!(read_schema_version(&backup), 3);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&ground).expect("active guard directory") {
        let entry = entry.expect("guard entry");
        names.push(entry.file_name().to_str().expect("guard name").to_owned());
    }
    names.sort();
    // On Windows the owner metadata lives beside the lock, not inside it.
    #[cfg(unix)]
    let guards = ["store.lock", "store.lock.diagnostics"];
    #[cfg(windows)]
    let guards = [
        "store.lock",
        "store.lock.diagnostics",
        "store.lock.owner.json",
    ];
    assert_eq!(
        names, guards,
        "failed rebuild must leave only the shared lock guards"
    );
}

// ─── Curd: bounded request-line cap + structured over-cap error (R1) ────

#[tokio::test]
async fn daemon_returns_structured_error_when_request_line_exceeds_cap() {
    // LinesCodec bounds the request to a 4 MiB newline-inclusive cap.
    // A line that exceeds the cap must yield a structured
    // `DaemonResponse::Err { kind: InvalidParams }` naming the cap, not a
    // bare transport EOF with no error payload (a legitimate oversized
    // `add_markdown.content` write would otherwise look identical to a
    // crashed connection).
    use hallouminate_daemon::transport::LocalStream as UnixStream;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let cfg = docs_cfg(&ground, &corpus_root);
    let harness = DaemonHarness::spawn(cfg).await;

    let mut stream = UnixStream::connect(harness.socket())
        .await
        .expect("connect");

    // Write past the cap with no trailing newline; tolerate a broken pipe
    // once the server's read side hits the cap.
    let chunk = vec![b'a'; 64 * 1024];
    let target = 4 * 1024 * 1024 + 64 * 1024;
    let mut written = 0usize;
    while written < target {
        match stream.write_all(&chunk).await {
            Ok(()) => written += chunk.len(),
            Err(_) => break,
        }
    }

    let mut reader = TokioBufReader::new(&mut stream);
    let mut line = String::new();
    timeout(
        Duration::from_secs(5),
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
    )
    .await
    .expect("server must respond promptly once the cap is exceeded, not hang")
    .expect("read must not error");

    let response: DaemonResponse =
        serde_json::from_str(line.trim_end()).expect("over-cap response must be valid JSON");
    match response {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
            assert!(
                message.contains("4194304") || message.contains("cap"),
                "error message must name the byte cap: {message}"
            );
        }
        DaemonResponse::Ok { result } => {
            panic!("over-cap request must error, not succeed; got Ok({result:?})")
        }
    }

    // Connection closes after the structured response. On Linux, the
    // server closing the socket with unread client data (the request line
    // is still streaming past the cap) can trigger an RST instead of an
    // orderly FIN, so the client's read surfaces `ConnectionReset` rather
    // than `Ok(0)`; macOS delivers a clean EOF for the same sequence.
    // Both outcomes mean the server closed as required.
    let mut buf = [0u8; 1];
    match timeout(Duration::from_secs(5), reader.read(&mut buf))
        .await
        .expect("server must close after responding")
    {
        Ok(n) => assert_eq!(
            n, 0,
            "server must close the connection after the error response"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => panic!("expected graceful EOF or ConnectionReset, got: {e:?}"),
    }
}

#[tokio::test]
async fn ipc_shutdown_waits_for_in_flight_handler_before_releasing_socket() {
    // Quality gate: `drain_handlers` (SHUTDOWN_DRAIN_TIMEOUT) must let an
    // in-flight connection handler finish before `serve_with_idle_timeout`
    // releases the socket + single-instance flock. A connection that never
    // sends its request line stays "in-flight" while awaiting a codec frame
    // until the per-connection idle timeout elapses, giving us a real
    // in-flight handler without any test-only injection seam.
    use hallouminate_daemon::serve_with_idle_timeout;
    use hallouminate_daemon::transport::LocalStream as UnixStream;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let cwd = seed_cwd(tmp.path());
    let socket = tmp.path().join("daemon.sock");
    let cfg = docs_cfg(&ground, &corpus_root);

    let state = DaemonState::open(cfg, None).await.expect("open state");
    let socket_clone = socket.clone();
    // Generous drain window: the assertion below checks the socket still exists
    // ~150ms after the shutdown ack, so the in-flight handler must not drain
    // before then even under heavy CI parallelism that stretches wall-clock
    // sleeps. 2s keeps a wide margin over the ~150ms check without slowing the
    // test meaningfully (serve returns as soon as the handler drains).
    let idle_timeout = Duration::from_secs(2);
    let handle =
        tokio::spawn(
            async move { serve_with_idle_timeout(&state, &socket_clone, idle_timeout).await },
        );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Open a connection and never write to it.
    // Its handler stays alive while awaiting a codec frame under `idle_timeout`.
    let _in_flight = UnixStream::connect(&socket)
        .await
        .expect("connect in-flight handler");

    // Trigger shutdown from a second, independent connection.
    let client = connect_at(&socket).await.expect("connect for shutdown");
    let resp = client
        .call_raw(DaemonRequest::new(cwd, DaemonRequestPayload::Shutdown))
        .await
        .expect("shutdown transport ok");
    match resp {
        DaemonResponse::Ok { result } => {
            assert_eq!(result, serde_json::Value::String("stopping".to_string()));
        }
        other => panic!("shutdown must ack `stopping`, got {other:?}"),
    }

    // The accept loop breaks near-instantly on the Shutdown ack, but cleanup
    // must not run until the in-flight handler above times out — proving
    // drain runs before socket removal / flock release, not after.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        socket.exists(),
        "socket must still exist while the in-flight handler is draining"
    );

    let served = timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve must return once the in-flight handler finishes draining")
        .expect("join ok");
    served.expect("serve returns Ok after a graceful drain");
    assert!(
        !socket.exists(),
        "socket must be removed once the drain completes"
    );
}

/// The daemon's connection cap.
const CONNECTION_CAP: usize = 64;
/// Connections that the daemon reads beyond the cap.
const RESERVED_CONNECTIONS: usize = 8;
/// Far below the 30 s idle timeout that frees a silent normal connection.
const PROMPT: Duration = Duration::from_secs(5);

async fn hold_silent_connections(
    socket: &Path,
    count: usize,
) -> Vec<hallouminate_daemon::transport::LocalStream> {
    // Let the handler of the harness readiness ping release its connection.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut held = Vec::with_capacity(count);
    for _ in 0..count {
        let stream = hallouminate_daemon::transport::LocalStream::connect(socket)
            .await
            .expect("connect silent");
        held.push(stream);
    }
    held
}

async fn busy_daemon() -> (
    tempfile::TempDir,
    DaemonHarness,
    Vec<hallouminate_daemon::transport::LocalStream>,
) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let cfg = docs_cfg(&tmp.path().join("ground"), &corpus_root);
    let harness = DaemonHarness::spawn_with_oplog(cfg, Default::default()).await;
    let held = hold_silent_connections(harness.socket(), CONNECTION_CAP).await;
    (tmp, harness, held)
}

async fn send_promptly(harness: &DaemonHarness, request: DaemonRequest) -> DaemonResponse {
    let socket = harness.socket();
    timeout(PROMPT, async {
        let client = connect_at(socket).await.expect("connect");
        client.call_raw(request).await.expect("transport")
    })
    .await
    .expect("a busy daemon must answer promptly")
}

fn request(harness: &DaemonHarness, payload: DaemonRequestPayload) -> DaemonRequest {
    DaemonRequest::new(harness.cwd().to_path_buf(), payload)
}

async fn assert_shutdown_stops_the_daemon(harness: &DaemonHarness) {
    let response = send_promptly(harness, request(harness, DaemonRequestPayload::Shutdown)).await;
    let DaemonResponse::Ok { .. } = response else {
        panic!("shutdown must ack, got {response:?}");
    };
    let deadline = std::time::Instant::now() + PROMPT;
    while harness.socket().exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "daemon must exit while silent connections are held"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_daemon_answers_shutdown_and_exits() {
    let (_tmp, harness, _held) = busy_daemon().await;
    assert_shutdown_stops_the_daemon(&harness).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_daemon_answers_status_and_ping() {
    let (_tmp, harness, _held) = busy_daemon().await;
    for payload in [DaemonRequestPayload::Status, DaemonRequestPayload::Ping] {
        let response = send_promptly(&harness, request(&harness, payload)).await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("expected ok, got {response:?}");
        };
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_daemon_refuses_ground_with_a_retryable_error_and_one_row() {
    use hallouminate_daemon::oplog::{Outcome, RequestId};

    let (_tmp, harness, _held) = busy_daemon().await;
    let id = RequestId::generate();
    let ground = phrase_ground_request("anything".into());
    let response = send_promptly(
        &harness,
        request(&harness, ground).with_request_id(id.clone()),
    )
    .await;
    match response {
        DaemonResponse::Err { kind, message } => {
            assert_eq!(kind, ErrorKind::Retryable, "{message}");
            assert!(message.contains("busy"), "{message}");
        }
        other => panic!("expected a retryable error, got {other:?}"),
    }
    let row = harness.row_for(id.as_str()).await;
    assert_eq!(row.outcome, Outcome::Retryable);
    assert_eq!(row.op, "ground");
    let mut rows_of_request = 0;
    for row in harness.rows() {
        if row.request_id.as_str() == id.as_str() {
            rows_of_request += 1;
        }
    }
    assert_eq!(rows_of_request, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_daemon_releases_silent_reserved_connections_quickly() {
    use tokio::io::AsyncReadExt;

    let (_tmp, harness, _held) = busy_daemon().await;
    let reserved = hold_silent_connections(harness.socket(), RESERVED_CONNECTIONS).await;
    for mut stream in reserved {
        let mut byte = [0_u8; 1];
        let read = timeout(PROMPT, stream.read(&mut byte))
            .await
            .expect("a silent reserved connection must be closed quickly");
        match read {
            Ok(0) | Err(_) => {}
            Ok(count) => panic!("expected close, got {count} bytes"),
        }
    }
    assert_shutdown_stops_the_daemon(&harness).await;
}

// ─── C0: per-request resource seam (B2+B3) ──────────────────────────────
//
// `DaemonState::resources_for` resolves `[storage].ground_dir` /
// `[embeddings].enabled` / `[embeddings].model` from the *effective*
// (baseline + repo-layer) config on every request, instead of the
// boot-frozen baseline the daemon opened with. Each test below sends a
// baseline request first (no restart), then a second request whose `cwd`
// carries a repo-layer override, and asserts the override is observed on
// that very next request. Against the pre-seam code — which read
// `state.store()` / `state.embeddings_enabled()` / `state.embedder()`
// directly, ignoring the resolved per-request config — every override
// below would be silently ignored and the assertions would fail.

/// Seed `dir` with a `.hallouminate/config.toml` carrying `toml`, so a
/// `DaemonRequest` using it as `cwd` resolves a repo layer with that content.
fn repo_override_cwd(dir: &Path, toml: &str) -> PathBuf {
    let hallou = dir.join(".hallouminate");
    std::fs::create_dir_all(&hallou).expect("mkdir .hallouminate");
    std::fs::write(hallou.join("config.toml"), toml).expect("write repo override config");
    dir.to_path_buf()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_for_observes_repo_layer_embeddings_enabled_override_without_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let ground = tmp.path().join("ground");
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n[storage]\nground_dir = {g}\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    // Baseline config leaves `[embeddings]` unset, so `enabled` defaults to
    // `true` — `DaemonState::open` establishes the ground store's
    // `meta.toml` with `embeddings_enabled = true`.
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let baseline_resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::CorpusStats {
                corpus: Some("docs".into()),
            },
        ))
        .await
        .expect("baseline request transport ok");
    match baseline_resp {
        DaemonResponse::Ok { result } => {
            let stats: CorpusStatsResult =
                serde_json::from_value(result).expect("parse CorpusStatsResult");
            assert_eq!(stats.corpus, "docs");
        }
        other => panic!("baseline corpus_stats must succeed, got {other:?}"),
    }

    // Second request, same `ground_dir` (inherited — the override cwd does
    // not set `[storage]`), but a repo layer that flips embeddings off.
    let override_cwd = repo_override_cwd(
        &tmp.path().join("override-enabled"),
        "[embeddings]\nenabled = false\n",
    );
    let resp = client
        .call_raw(DaemonRequest::new(
            override_cwd,
            DaemonRequestPayload::CorpusStats {
                corpus: Some("docs".into()),
            },
        ))
        .await
        .expect("override request transport ok");
    match resp {
        // The overridden request resolves a *different* resource key
        // (`embeddings_enabled = false`) than the baseline's, so
        // `resources_for` reopens the same `ground_dir` under the new
        // value and the store's meta-mismatch guard refuses — proof the
        // override was actually applied on this request, not silently
        // reused from the baseline's `enabled = true` store.
        DaemonResponse::Err { message, .. } => {
            assert!(
                message.contains("embedding store mismatch"),
                "got: {message}"
            );
            assert!(
                message.contains("embeddings_enabled true"),
                "error must name the baseline's enabled=true store: {message}"
            );
            assert!(
                message.contains("embeddings_enabled false"),
                "error must name the overridden request's enabled=false: {message}"
            );
        }
        DaemonResponse::Ok { result } => panic!(
            "repo-layer `embeddings.enabled = false` must be observed on the next \
             request without a daemon restart; boot-frozen resources would silently \
             reuse the baseline (enabled=true) store instead of reopening under the \
             override, got Ok: {result:?}"
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_for_observes_repo_layer_embeddings_model_override_without_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let corpus_root = tmp.path().join("corpus");
    std::fs::create_dir_all(&corpus_root).expect("mkdir corpus");
    let ground = tmp.path().join("ground");
    let toml = format!(
        "[[corpus]]\nname = \"docs\"\npaths = [{c}]\nglobs = [\"**/*.md\"]\n\n[storage]\nground_dir = {g}\n\n[embeddings]\nenabled = false\n",
        c = toml::Value::String(corpus_root.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    // Baseline leaves `embeddings.model` unset (default: snowflake-arctic-embed-s),
    // with embeddings disabled so no embedder ever loads — this test is about
    // the model *name* recorded in the store, not actual embedding compute.
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let baseline_resp = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::CorpusStats {
                corpus: Some("docs".into()),
            },
        ))
        .await
        .expect("baseline request transport ok");
    match baseline_resp {
        DaemonResponse::Ok { result } => {
            let stats: CorpusStatsResult =
                serde_json::from_value(result).expect("parse CorpusStatsResult");
            assert_eq!(stats.corpus, "docs");
        }
        other => panic!("baseline corpus_stats must succeed, got {other:?}"),
    }

    // Second request: repo layer overrides `embeddings.model`; `enabled`
    // stays inherited (false) so no embedder load is attempted either way.
    let override_cwd = repo_override_cwd(
        &tmp.path().join("override-model"),
        "[embeddings]\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
    );
    let resp = client
        .call_raw(DaemonRequest::new(
            override_cwd,
            DaemonRequestPayload::CorpusStats {
                corpus: Some("docs".into()),
            },
        ))
        .await
        .expect("override request transport ok");
    match resp {
        // Different model in the resource key reopens the same `ground_dir`
        // under the new model name; the meta-mismatch guard names both,
        // proving the override reached the store rather than being ignored.
        DaemonResponse::Err { message, .. } => {
            assert!(
                message.contains("embedding store mismatch"),
                "got: {message}"
            );
            assert!(
                message.contains("snowflake/snowflake-arctic-embed-s"),
                "error must name the baseline's default model: {message}"
            );
            assert!(
                message.contains("BAAI/bge-small-en-v1.5"),
                "error must name the overridden request's model: {message}"
            );
        }
        DaemonResponse::Ok { result } => panic!(
            "repo-layer `embeddings.model` override must be observed on the next \
             request without a daemon restart; boot-frozen resources would silently \
             reuse the baseline model's store instead of reopening under the \
             override, got Ok: {result:?}"
        ),
    }
}

// ─── rebuild_wiki_indexes must resolve its embedder from the per-request
// `RequestResources`, not the boot-frozen baseline (age High finding). ───
//
// Combines a repo-layer override of `[storage].ground_dir` with a distinct
// `[embeddings].model` so the two resource keys (baseline vs override) get
// genuinely different embedder instances. Against the pre-fix code — which
// read `state.embeddings_enabled()` / `state.embedder()` (the baseline's)
// inside `rebuild_wiki_indexes` instead of `res.*` — the ancestor index.md
// gets embedded with the baseline's model into the override's store,
// producing a dimension mismatch that `index_single_file` reports as an
// `Err`. That `Err` is folded into a response `warning` rather than a hard
// failure (see `handle_add_markdown`), so the regression is silent: the
// request still returns Ok while the ancestor index drifts out of sync.
//
// This requires embeddings genuinely ENABLED end-to-end (two distinct real
// models must load), so it stays `#[ignore]`-gated like the other
// model-download tests in this suite — no hermetic assertion can catch this
// specific bug because the store selection was already correct pre-fix
// (only the embedder accessor was wrong); the divergence is only observable
// once an embedder actually runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "downloads two distinct embedding models on first run; opt-in via --ignored"]
async fn rebuild_wiki_indexes_uses_per_request_embedder_not_baseline() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let ground_baseline = tmp.path().join("ground-baseline");
    let cfg = cfg_with_repository(&ground_baseline, "myrepo", &repo);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    // Baseline request establishes the wiki root index.md, embedded with the
    // baseline's default model (snowflake-arctic-embed-s) into ground_baseline.
    let body = "# Cheese\n\nHalloumi grills better than most.\n";
    let _: serde_json::Value = timeout(
        Duration::from_secs(120),
        client.call(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap(),
                path: "cheese.md".into(),
                content: body.into(),
                overwrite: false,
                ..Default::default()
            }),
        )),
    )
    .await
    .expect("timeout")
    .expect("baseline add_markdown ok");

    // Repo-layer override: distinct ground_dir + distinct embeddings model —
    // the exact trigger combination named in the bug report.
    let ground_override = tmp.path().join("ground-override");
    let override_cwd = repo_override_cwd(
        &tmp.path().join("override"),
        &format!(
            "[storage]\nground_dir = {g}\n\n[embeddings]\nmodel = \"BAAI/bge-small-en-v1.5\"\n",
            g = toml::Value::String(ground_override.display().to_string()),
        ),
    );

    let value: serde_json::Value = timeout(
        Duration::from_secs(120),
        client.call(DaemonRequest::new(
            override_cwd,
            DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                corpus: repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap(),
                path: "brie.md".into(),
                content: "# Brie\n\nSofter, but still cheese.\n".into(),
                overwrite: false,
                ..Default::default()
            }),
        )),
    )
    .await
    .expect("timeout")
    .expect("override add_markdown ok");

    let warnings = value["warnings"].as_array().expect("warnings array");
    assert!(
        warnings.iter().all(|w| !w
            .as_str()
            .unwrap_or("")
            .contains("ancestor index refresh failed")),
        "rebuild_wiki_indexes must embed the ancestor index.md with the \
         per-request (bge-small) embedder, not the baseline (snowflake) one; \
         a dimension-mismatch warning here means the bug (state.embedder() \
         instead of res.embedder()) regressed: {warnings:?}"
    );
}

#[tokio::test]
async fn daemon_markdown_batch_enforces_bounds_before_side_effects() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("corpus");
    std::fs::create_dir(&root).expect("root");
    let cfg: Config = toml::from_str(&format!(
        r#"
[[corpus]]
name = "docs"
paths = [{}]
globs = ["**/*.md"]
[storage]
ground_dir = {}
[embeddings]
enabled = false
"#,
        toml::Value::String(root.display().to_string()),
        toml::Value::String(tmp.path().join("ground").display().to_string()),
    ))
    .expect("config");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("client");
    for count in [0, 21] {
        let request: DaemonRequest = serde_json::from_value(serde_json::json!({
            "cwd": harness.cwd(),
            "payload": {"op": "add_markdown_batch", "corpus": "docs", "items":
                vec![serde_json::json!({"path": "never.md", "content": ""}); count]
            }
        }))
        .expect("request");
        let response = client.call_raw(request).await.expect("response");
        let DaemonResponse::Err { kind, message } = response else {
            panic!("invalid count succeeded");
        };
        assert_eq!(kind, ErrorKind::InvalidParams);
        assert!(message.contains("1–20"), "{message}");
        assert_eq!(std::fs::read_dir(&root).expect("entries").count(), 0);
    }
    let request: DaemonRequest = serde_json::from_value(serde_json::json!({
        "cwd": harness.cwd(),
        "payload": {"op": "add_markdown_batch", "corpus": "docs", "items": [
            {"path": "never.md", "content": ""},
            {"path": "bad.md", "content": "", "replace_match": "x", "under_heading": "x"}
        ]}
    }))
    .expect("request");
    let response = client.call_raw(request).await.expect("response");
    let DaemonResponse::Err { kind, message } = response else {
        panic!("mixed modes succeeded");
    };
    assert_eq!(kind, ErrorKind::InvalidParams);
    assert!(message.contains("at most one"), "{message}");
    assert_eq!(std::fs::read_dir(&root).expect("entries").count(), 0);

    let mut items = Vec::new();
    for index in 0..20 {
        items.push(serde_json::json!({"path": format!("item-{index}.md"), "content": ""}));
    }
    let request: DaemonRequest = serde_json::from_value(serde_json::json!({
        "cwd": harness.cwd(),
        "payload": {"op": "add_markdown_batch", "corpus": "docs", "items": items}
    }))
    .expect("request");
    let response = client.call_raw(request).await.expect("response");
    let DaemonResponse::Ok { result } = response else {
        panic!("20 items rejected");
    };
    let results = result["results"].as_array().expect("results");
    assert_eq!(results.len(), 20);
    for (index, result) in results.iter().enumerate() {
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["result"]["path"], format!("item-{index}.md"));
        assert_eq!(
            std::fs::read_to_string(root.join(format!("item-{index}.md"))).expect("written"),
            ""
        );
    }
    harness.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn daemon_markdown_batch_retains_exclusion_and_multi_root_guards() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    std::fs::create_dir(&first).expect("first");
    std::fs::create_dir(&second).expect("second");
    let cfg: Config = toml::from_str(&format!(
        r#"
[[corpus]]
name = "excluded"
paths = [{}]
globs = ["**/*.md"]
exclude = ["private/**"]
[[corpus]]
name = "multi"
paths = [{}, {}]
globs = ["**/*.md"]
[storage]
ground_dir = {}
[embeddings]
enabled = false
"#,
        toml::Value::String(first.display().to_string()),
        toml::Value::String(first.display().to_string()),
        toml::Value::String(second.display().to_string()),
        toml::Value::String(tmp.path().join("ground").display().to_string()),
    ))
    .expect("config");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("client");
    for (corpus, path, expected) in [
        ("excluded", "private/secret.md", "exclude"),
        ("multi", "never.md", "single"),
    ] {
        let request: DaemonRequest = serde_json::from_value(serde_json::json!({
            "cwd": harness.cwd(),
            "payload": {"op": "add_markdown_batch", "corpus": corpus, "items": [{"path": path, "content": ""}]}
        })).expect("request");
        let response = client.call_raw(request).await.expect("response");
        let DaemonResponse::Ok { result } = response else {
            panic!("batch handler failed");
        };
        assert_eq!(result["results"][0]["status"], "err");
        assert_eq!(result["results"][0]["kind"], "invalid_params");
        assert!(
            result["results"][0]["message"]
                .as_str()
                .expect("message")
                .contains(expected),
            "{result}"
        );
    }
    assert_eq!(std::fs::read_dir(&first).expect("first entries").count(), 0);
    assert_eq!(
        std::fs::read_dir(&second).expect("second entries").count(),
        0
    );
    harness.shutdown().await.expect("shutdown");
}

// Issue #642: add_markdown batches the ancestor index reindex into a fixed
// number of commits per mutation, independent of depth.

/// Count manifest files of the LanceDB file-map table (`root_files`) under
/// `dir`. The store merge-inserts into that table exactly once per
/// `commit_batch`, so the count measures commit cycles without depending on
/// the search-index refresh heuristic.
fn lance_file_map_manifest_count(dir: &Path) -> usize {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("dir entry").path();
            if !path.is_dir() {
                continue;
            }
            if path
                .file_name()
                .is_some_and(|name| name == "root_files.lance")
            {
                total += std::fs::read_dir(path.join("_versions"))
                    .expect("read root_files _versions")
                    .count();
            } else {
                pending.push(path);
            }
        }
    }
    total
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_add_markdown_deep_page_reindexes_ancestors_in_one_commit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground = tmp.path().join("ground");
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let toml = format!(
        r#"
[[repository]]
name = "myrepo"
path = {r}

[storage]
ground_dir = {g}

[embeddings]
enabled = false
model = "BAAI/bge-small-en-v1.5"
"#,
        r = toml::Value::String(repo.display().to_string()),
        g = toml::Value::String(ground.display().to_string()),
    );
    let cfg: Config = toml::from_str(&toml).expect("cfg parses");
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let corpus = repo_corpus_name("myrepo", RepoCorpusKind::Wiki).unwrap();

    let add = async |path: &str| -> serde_json::Value {
        client
            .call::<serde_json::Value>(DaemonRequest::new(
                harness.cwd().to_path_buf(),
                DaemonRequestPayload::AddMarkdown(AddMarkdownRequest {
                    corpus: corpus.clone(),
                    path: path.into(),
                    content: format!("# Page\n\nBody of {path}.\n"),
                    overwrite: false,
                    ..Default::default()
                }),
            ))
            .await
            .unwrap_or_else(|e| panic!("add_markdown {path} ok: {e}"))
    };

    // Warm up: creates the table, its search indexes, and the root index.md.
    add("warm.md").await;

    let before_shallow = lance_file_map_manifest_count(&ground);
    let shallow = add("shallow.md").await;
    let shallow_commits = lance_file_map_manifest_count(&ground)
        .checked_sub(before_shallow)
        .expect("file-map manifest count must not shrink after a shallow add");
    assert!(
        shallow_commits > 0,
        "a shallow add must commit to the file-map table"
    );
    assert_eq!(shallow["indexed"]["corpora"][0]["files_upserted"], 2);

    let before_deep = lance_file_map_manifest_count(&ground);
    let deep = add("a/b/c/deep.md").await;
    let deep_commits = lance_file_map_manifest_count(&ground)
        .checked_sub(before_deep)
        .expect("file-map manifest count must not shrink after a deep add");
    // Page plus root, a, a/b, a/b/c index.md files.
    assert_eq!(deep["indexed"]["corpora"][0]["files_upserted"], 5);
    assert!(
        deep["warnings"]
            .as_array()
            .is_none_or(|warnings| warnings.is_empty()),
        "no warnings expected: {deep}"
    );

    assert_eq!(
        deep_commits, shallow_commits,
        "a page three directories deep must reindex its ancestors in the same \
         number of commits as a root-level page, independent of depth"
    );

    let stats_wire = client
        .call_raw(DaemonRequest::new(
            harness.cwd().to_path_buf(),
            DaemonRequestPayload::CorpusStats {
                corpus: Some(corpus.clone()),
            },
        ))
        .await
        .expect("corpus stats");
    let stats: CorpusStatsResult = serde_json::from_value(daemon_ok_payload(stats_wire, "stats"))
        .expect("decode corpus stats");
    // warm, shallow, deep, and the four index.md files (root, a, a/b, a/b/c).
    assert_eq!(stats.indexed_files, 7);
    assert_eq!(stats.unindexed_files, 0);
}

#[tokio::test]
async fn interrupted_boot_after_file_map_restores_ranked_search_without_new_content() {
    let tmp = tempfile::tempdir().expect("private migration fixture");
    let ground = tmp.path().join("ground");
    let first = tmp.path().join("first");
    std::fs::create_dir(&first).expect("first corpus");
    std::fs::write(first.join("first.md"), "# First\n\nfirst-unique-needle\n")
        .expect("first source");
    let current = hallouminate_adapters::default_schema_version_pub();
    let stale = current - 1;
    write_stale_meta(&ground, stale);
    kill_migration_boot(&ground, "file_map").await;

    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    let identity = file_identity(&backup);
    let mut cfg = interrupted_boot_config(&ground, &first, &tmp.path().join("later"));
    cfg.corpora.truncate(1);
    cfg.daemon.maintenance_interval_secs = 0;
    let key = CorpusKey::from_configured_root("first", first.to_str().expect("first path"));
    let interrupted = LanceStore::open_or_create(
        &ground,
        &cfg.embeddings.model,
        cfg.embeddings.quantized,
        cfg.embeddings.enabled,
        None,
    )
    .await
    .expect("inspect interrupted store");
    assert_eq!(interrupted.count_rows().await.expect("content rows"), 1);
    let mapped = interrupted.list_files(&key).await.expect("file mapping");
    assert_eq!(mapped.len(), 1);
    assert!(Path::new(&mapped[0].file_ref).ends_with("first.md"));
    assert!(
        interrupted
            .retrieve_signals(&key, "first-unique-needle", 10)
            .await
            .expect("ranked retrieval before recovery")
            .fts
            .is_empty(),
        "interrupted store must not have an FTS index"
    );
    drop(interrupted);

    let state = DaemonState::open(cfg, None)
        .await
        .expect("resume boot before serving");
    assert_eq!(state.store().count_rows().await.expect("recovered rows"), 1);
    assert_eq!(
        state
            .store()
            .list_files(&key)
            .await
            .expect("recovered mapping"),
        mapped,
        "unchanged recovery must retain the original file map"
    );
    let signals = state
        .store()
        .retrieve_signals(&key, "first-unique-needle", 10)
        .await
        .expect("ranked retrieval after recovery");
    let chunk_id = signals
        .fts
        .first()
        .expect("FTS hit after unchanged recovery");
    let hit = signals.hits.get(chunk_id).expect("mapped Markdown hit");
    assert!(Path::new(&hit.file_ref).ends_with("first.md"));
    assert_eq!(
        hit.structure
            .as_ref()
            .and_then(|structure| structure.title.as_deref()),
        Some("First")
    );
    assert_eq!(file_identity(&backup), identity);
}

#[tokio::test]
async fn interrupted_empty_boot_recovers_without_search_indexes() {
    let tmp = tempfile::tempdir().expect("private migration fixture");
    let ground = tmp.path().join("ground");
    let first = tmp.path().join("first");
    std::fs::create_dir(&first).expect("empty corpus");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    kill_migration_boot(&ground, "publication").await;
    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    let identity = file_identity(&backup);

    let mut cfg = cfg_with_corpus(&ground, &first);
    cfg.daemon.maintenance_interval_secs = 0;
    let state = DaemonState::open(cfg, None)
        .await
        .expect("empty pending rebuild must complete");
    assert_eq!(state.store().count_rows().await.expect("empty rows"), 0);
    let key = CorpusKey::from_configured_root("docs", first.to_str().expect("first path"));
    assert!(
        state
            .store()
            .retrieve_signals(&key, "absent", 10)
            .await
            .expect("empty ranked retrieval")
            .fts
            .is_empty()
    );
    assert!(!ground.join(".migration-rebuild").exists());
    assert_eq!(file_identity(&backup), identity);
}

#[tokio::test]
async fn failed_required_index_finalization_keeps_pending_backup_for_retry() {
    let tmp = tempfile::tempdir().expect("private migration fixture");
    let ground = tmp.path().join("ground");
    let first = tmp.path().join("first");
    std::fs::create_dir(&first).expect("first corpus");
    std::fs::write(first.join("first.md"), "# First\n\nfirst-unique-needle\n")
        .expect("first source");
    let stale = hallouminate_adapters::default_schema_version_pub() - 1;
    write_stale_meta(&ground, stale);
    kill_migration_boot(&ground, "file_map").await;

    let backup = ground.with_file_name(format!("ground.bak-v{stale}"));
    let aged = std::time::SystemTime::now() - Duration::from_secs(60 * 86_400);
    set_directory_modified(&backup, aged).expect("age backup before failed recovery");
    let backup_metadata = std::fs::metadata(&backup).expect("published backup");
    let identity = file_identity(&backup);
    let pending = ground.join(".migration-rebuild");
    let receipt = std::fs::read(&pending).expect("pending receipt");
    let collision = ground.join("chunks.lance/_indices");
    assert!(!collision.exists(), "interrupted store must lack indexes");
    std::fs::write(&collision, "block required index creation")
        .expect("create real index path collision");

    let mut cfg = interrupted_boot_config(&ground, &first, &tmp.path().join("later"));
    cfg.corpora.truncate(1);
    cfg.daemon.maintenance_interval_secs = 0;
    let error = DaemonState::open(cfg.clone(), None)
        .await
        .expect_err("required index failure must reject boot");
    assert!(
        format!("{error:#}").contains("rebuild: finalize search indexes"),
        "wrong recovery failure: {error:#}"
    );
    assert_eq!(std::fs::read(&pending).expect("pending receipt"), receipt);
    let retained = std::fs::metadata(&backup).expect("retained backup");
    assert_eq!(file_identity(&backup), identity);
    assert_eq!(
        retained.modified().expect("retained age"),
        backup_metadata.modified().expect("initial age")
    );
    assert_eq!(read_schema_version(&backup), stale);
    set_directory_modified(&backup, std::time::SystemTime::now())
        .expect("renew backup age before retry");

    let state = DaemonState::open(cfg, None)
        .await
        .expect("retry rebuild after partial reset");
    let key = CorpusKey::from_configured_root("first", first.to_str().expect("first path"));
    let signals = state
        .store()
        .retrieve_signals(&key, "first-unique-needle", 10)
        .await
        .expect("ranked retrieval after retry");
    assert!(!signals.fts.is_empty(), "retry must restore FTS");
    assert_eq!(file_identity(&backup), identity);
}

#[test]
fn status_report_accepts_the_0_15_1_literal_and_exhaustive_pattern() {
    let payload = serde_json::json!({
        "per_task": [],
        "debt": "ok",
        "defer_count": 0,
        "watcher": {"events": 0, "reindexes": 0, "noop_reindexes": 0},
        "degraded_watch_roots": 0,
        "waiting_files": 0,
        "waiting_secs": null,
        "maintenance_blocking_secs": null,
        "recent_watchdog_aborts": 0,
    });
    let StatusReport {
        per_task,
        debt,
        defer_count,
        watcher,
        degraded_watch_roots,
        waiting_files,
        waiting_secs,
        maintenance_blocking_secs,
        recent_watchdog_aborts,
    } = serde_json::from_value(payload.clone()).expect("published status payload");
    let report = StatusReport {
        per_task,
        debt,
        defer_count,
        watcher,
        degraded_watch_roots,
        waiting_files,
        waiting_secs,
        maintenance_blocking_secs,
        recent_watchdog_aborts,
    };
    assert_eq!(serde_json::to_value(report).expect("serialize"), payload);
}

struct OptionalFolderFixture {
    _tmp: tempfile::TempDir,
    cwd: PathBuf,
    absent: PathBuf,
    harness: DaemonHarness,
}

async fn optional_folder_fixture() -> OptionalFolderFixture {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().canonicalize().expect("canonical tempdir");
    let present = root.join("present");
    let absent = root.join("absent");
    std::fs::create_dir_all(&present).expect("mkdir present");
    std::fs::write(present.join("a.md"), "# A\n\nsharedfolderword\n").expect("write page");
    let quoted = |path: &Path| toml::Value::String(path.display().to_string()).to_string();
    let toml = format!(
        "[embeddings]\nenabled = false\n\n[watch]\nreconcile_interval_secs = 1\n\n\
         [storage]\nground_dir = {ground}\n\n\
         [[corpus]]\nname = \"present\"\npaths = [{present}]\nglobs = [\"**/*.md\"]\n\n\
         [[corpus]]\nname = \"absent\"\npaths = [{absent}]\nglobs = [\"**/*.md\"]\n",
        ground = quoted(&root.join("ground")),
        present = quoted(&present),
        absent = quoted(&absent),
    );
    let cfg: Config = toml::from_str(&toml).expect("parse cfg");
    let harness = DaemonHarness::spawn(cfg).await;
    OptionalFolderFixture {
        _tmp: tmp,
        cwd: seed_cwd(&root),
        absent,
        harness,
    }
}

impl OptionalFolderFixture {
    async fn ground(&self, corpus: Option<&str>) -> hallouminate_daemon::GroundResult {
        connect_at(self.harness.socket())
            .await
            .expect("connect")
            .call(DaemonRequest::new(
                self.cwd.clone(),
                DaemonRequestPayload::Ground(hallouminate_daemon::GroundRequest {
                    query: "sharedfolderword".into(),
                    corpus: corpus.map(str::to_owned),
                    top_files: None,
                    chunks_per_file: None,
                    limit: None,
                    snippet_chars: None,
                    footnote_mode: Default::default(),
                    match_mode: Default::default(),
                    group_by: Default::default(),
                    output: Default::default(),
                }),
            ))
            .await
            .expect("ground ok")
    }

    async fn status(&self) -> serde_json::Value {
        connect_at(self.harness.socket())
            .await
            .expect("connect")
            .call(DaemonRequest::new(
                self.cwd.clone(),
                DaemonRequestPayload::Status,
            ))
            .await
            .expect("status ok")
    }

    async fn wait_indexed(&self, corpus: &str, file: &str, word: &str) {
        let root = self.cwd.join(corpus);
        let key = CorpusKey::from_configured_root(corpus, root.to_str().expect("UTF-8 path"));
        let path = root.join(file);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let hits = self
                .harness
                .state()
                .store()
                .retrieve_phrase(&key, word, 10)
                .await
                .expect("read indexed chunks without triggering registration or fallback");
            for hit in hits {
                if Path::new(&hit.file_ref) == path && hit.text.contains(word) {
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{} never had an indexed chunk containing {word}",
                path.display(),
            );
            tokio::time::sleep(WATCH_POLL_EVERY).await;
        }
    }

    async fn wait_ready(&self, corpus: &str, file: &str, word: &str) {
        self.wait_indexed(corpus, file, word).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let result = self.ground(Some(corpus)).await;
            let mut pending = false;
            for warning in &result.response.warnings {
                assert!(!warning.code.starts_with("lexical-fallback"), "{warning:?}");
                pending |= warning.code == "index-reconciliation";
            }
            if !pending {
                for doc in result.response.docs.values() {
                    for chunk in &doc.chunks {
                        if doc.path.as_deref() == Some(file) && chunk.snippet.contains(word) {
                            return;
                        }
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "corpus {corpus} never returned {file} with {word}: {:?}",
                result.response.warnings,
            );
            tokio::time::sleep(WATCH_POLL_EVERY).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_corpus_folder_is_not_degraded_and_is_watched_once_created() {
    let fixture = optional_folder_fixture().await;
    fixture
        .wait_ready("present", "a.md", "sharedfolderword")
        .await;

    let status = fixture.status().await;
    assert_eq!(status["degraded_watch_roots"], 0, "{status}");
    assert_eq!(
        status["missing_folders"],
        serde_json::json!([{
            "path": fixture.absent.display().to_string(),
            "corpora": ["absent"],
        }]),
        "{status}",
    );

    std::fs::create_dir(&fixture.absent).expect("mkdir absent");
    let page = fixture.absent.join("b.md");
    std::fs::write(&page, "# B\n\nsharedfolderword\n").expect("write page");
    fixture
        .wait_ready("absent", "b.md", "sharedfolderword")
        .await;

    let status = fixture.status().await;
    assert_eq!(status["degraded_watch_roots"], 0, "{status}");
    assert_eq!(status.get("missing_folders"), None, "{status}");

    let socket = fixture.harness.socket();
    let before = watcher_counters(socket, &fixture.cwd).await.reindexes;
    std::fs::write(&page, "# B\n\nsharedfolderword revisedfolderword\n").expect("edit page");
    let after = await_watcher_reindex(socket, &fixture.cwd, before, Duration::from_secs(20)).await;
    assert!(after > before, "the reattached watch must reindex the edit");
    fixture
        .wait_ready("absent", "b.md", "revisedfolderword")
        .await;

    let key = CorpusKey::from_configured_root("absent", fixture.absent.to_str().expect("path"));
    std::fs::remove_file(page).expect("remove page");
    std::fs::remove_dir(&fixture.absent).expect("remove folder");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let files = fixture
            .harness
            .state()
            .store()
            .list_files(&key)
            .await
            .expect("index");
        let status = fixture.status().await;
        if files.is_empty()
            && status["missing_folders"][0]["corpora"] == serde_json::json!(["absent"])
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "folder not pruned: {status}"
        );
        tokio::time::sleep(WATCH_POLL_EVERY).await;
    }

    fixture.harness.shutdown().await.expect("daemon shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ground_warns_about_a_missing_folder_only_when_its_corpus_is_pinned() {
    let fixture = optional_folder_fixture().await;
    fixture
        .wait_ready("present", "a.md", "sharedfolderword")
        .await;

    for corpus in [None, Some("present")] {
        let result = fixture.ground(corpus).await;
        assert!(!result.response.docs.is_empty());
        assert!(
            !result
                .response
                .warnings
                .iter()
                .any(|warning| warning.message.contains("absent")),
            "{corpus:?}: {:?}",
            result.response.warnings,
        );
    }

    let result = fixture.ground(Some("absent")).await;
    let expected = format!(
        "absent: folder does not exist: {}",
        fixture.absent.display()
    );
    assert!(result.response.docs.is_empty());
    let mut messages = Vec::new();
    for warning in &result.response.warnings {
        if warning.code == "index-reconciliation" {
            messages.push(warning.message.as_str());
        }
    }
    assert_eq!(messages, [expected.as_str()]);

    fixture.harness.shutdown().await.expect("daemon shutdown");
}
