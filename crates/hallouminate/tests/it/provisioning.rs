//! Integration tests for Ground discovery and non-Ground read behavior in the
//! worktree index provisioning spec (`.hallouminate/wiki/worktree-index-provisioning-adr.md` § ADR-004):
//! Ground over an unseen root registers it with the live WatchRegistry; the
//! watcher pump catches it up in the background. Non-ground reads do not
//! register roots or enqueue catch-up work.
//!
//! The "unseen root" fixture is a request-resolved repo-layer corpus: a
//! directory with its own tracked-style `.hallouminate/config.toml`
//! (`[[repository]] name = "proj" path = "."`), exactly how a git worktree's
//! checked-out repo layer resolves `repo:proj:wiki` at that worktree's own
//! root. Boot-time `catch_up_index` only walks `state.baseline().effective_corpora()`
//! (a static config with no `[[repository]]`/`[[corpus]]` declared here), so
//! this corpus's `CorpusKey` is absent from the boot-time registry and Ground's
//! runtime registration routes it to the live pump.
//!
//! AC-2 (lock-before-write ordering) is covered by
//! `state::tests::catch_up_scan_in_flight_blocks_same_corpus_guard` in the
//! daemon crate; AC-4..AC-6 (vector reuse) are covered by daemon catch-up
//! and adapter tests. AC-3 (a failed pass is retried once the root is
//! readable again) is covered by
//! `a_failed_catch_up_pass_indexes_once_the_root_is_readable_and_reconciled`
//! below.

use std::path::Path;
use std::time::Duration;

use hallouminate_config::Config;
use hallouminate_daemon::{
    CorpusStatsResult, DaemonRequest, DaemonRequestPayload, GroundRequest, GroundResult,
    ListFilesRequest, ListFilesResult, ReadMarkdownRequest, connect_at,
};

use crate::common::daemon::DaemonHarness;

/// Baseline config with no `[[repository]]`/`[[corpus]]` entries, matching
/// production's rule that a repo-layer-declared repository must never also
/// be declared in the baseline (they'd collide on the derived corpus name).
/// Boot-time `catch_up_index` therefore covers nothing here, isolating
/// behavior under test to the live watcher pump.
fn cfg_baseline(ground_dir: &Path) -> Config {
    let toml = format!(
        r#"
[embeddings]
enabled = false

[storage]
ground_dir = {ground}
"#,
        ground = toml::Value::String(ground_dir.display().to_string()),
    );
    toml::from_str(&toml).expect("baseline toml parses")
}

/// Seeds a repo-layer root: a directory carrying its own
/// `.hallouminate/config.toml` declaring itself as `[[repository]]`, the
/// same shape a git worktree checks out for every worktree of the repo
/// (the file is git-tracked, so it exists identically at every worktree's
/// own root -- same corpus name, different canonical root per #288).
fn seed_repo_layer_root(repo_root: &Path, repo_name: &str) -> std::path::PathBuf {
    let hallou_dir = repo_root.join(".hallouminate");
    let wiki_dir = hallou_dir.join("wiki");
    std::fs::create_dir_all(&wiki_dir).expect("mkdir wiki");
    let toml = format!("[[repository]]\nname = \"{repo_name}\"\npath = \".\"\n");
    std::fs::write(hallou_dir.join("config.toml"), toml).expect("write repo-layer config");
    std::fs::write(wiki_dir.join("a.md"), "# A\n\nbody\n").expect("write a.md");
    wiki_dir
}

async fn corpus_stats(client: &hallouminate_daemon::DaemonClient, cwd: &Path) -> CorpusStatsResult {
    client
        .call(DaemonRequest::new(
            cwd.to_path_buf(),
            DaemonRequestPayload::CorpusStats { corpus: None },
        ))
        .await
        .expect("corpus_stats call")
}

async fn poll_indexed_files_above_zero(
    client: &hallouminate_daemon::DaemonClient,
    cwd: &Path,
) -> CorpusStatsResult {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let stats = corpus_stats(client, cwd).await;
        if stats.indexed_files > 0 {
            return stats;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "catch-up pass never indexed the corpus within 10s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn ground(client: &hallouminate_daemon::DaemonClient, cwd: &Path) -> GroundResult {
    client
        .call(DaemonRequest::new(
            cwd.to_path_buf(),
            DaemonRequestPayload::Ground(GroundRequest {
                query: "body".to_string(),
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
        ))
        .await
        .expect("ground call")
}

// ── AC-1: ground over an unseen root schedules a non-blocking pass ────────

#[tokio::test]
async fn ground_over_an_unseen_root_catches_it_up_in_the_background() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground_dir = tmp.path().join("ground");
    let repo_root = tmp.path().join("worktree");
    std::fs::create_dir_all(&repo_root).expect("mkdir worktree");
    seed_repo_layer_root(&repo_root, "proj");

    let mut cfg = cfg_baseline(&ground_dir);
    cfg.search.cold_wait_ms = 50;
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");
    let held = harness
        .state()
        .acquire_write_lane()
        .await
        .expect("hold write lane");

    let result = tokio::time::timeout(Duration::from_secs(30), ground(&client, &repo_root))
        .await
        .expect("ground must return while the background catch-up cannot write");
    assert!(
        result.response.warnings.iter().any(|warning| {
            warning.code == "index-reconciliation" && warning.message.starts_with("repo:proj:wiki:")
        }),
        "ground must register the wiki before returning: {:?}",
        result.response.warnings,
    );

    drop(held);
    let stats = poll_indexed_files_above_zero(&client, &repo_root).await;
    assert_eq!(
        stats.indexed_files, 1,
        "the background catch-up pass must index the unseen root's file"
    );

    harness.shutdown().await.expect("daemon shutdown");
}

// ── AC-3: a failed pass is retried once the root is readable again ───────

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
#[tokio::test]
async fn a_failed_catch_up_pass_indexes_once_the_root_is_readable_and_reconciled() {
    use std::os::unix::fs::PermissionsExt;
    if nix_getuid_is_zero() {
        return; // root reads through 0o000; the negative assertion is meaningless.
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground_dir = tmp.path().join("ground");
    let repo_root = tmp.path().join("worktree");
    std::fs::create_dir_all(&repo_root).expect("mkdir worktree");
    let wiki_dir = seed_repo_layer_root(&repo_root, "proj");

    let mut cfg = cfg_baseline(&ground_dir);
    // A short reconcile interval so the timer-driven retry (the only path
    // that re-admits a failed registration; a second `ground()` is a no-op
    // because `register_runtime_corpora` short-circuits on
    // `is_registered_unchanged`) fires within this test's timeout.
    cfg.watch.reconcile_interval_secs = Some(1);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    std::fs::set_permissions(&wiki_dir, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    struct RestorePerms(std::path::PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = RestorePerms(wiki_dir.clone());

    let _first_ground: GroundResult = ground(&client, &repo_root).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // `CorpusStats` walks the root itself, so while the directory is 0o000 it
    // either reports zero indexed files or fails on the same permission
    // error that made the catch-up pass fail. Both prove nothing was indexed.
    match client
        .call::<CorpusStatsResult>(DaemonRequest::new(
            repo_root.clone(),
            DaemonRequestPayload::CorpusStats { corpus: None },
        ))
        .await
    {
        Ok(stats) => assert_eq!(
            stats.indexed_files, 0,
            "the failed pass must not have indexed anything before the retry"
        ),
        Err(err) => {
            let msg = format!("{err:?}");
            assert!(
                msg.contains("Permission denied"),
                "corpus_stats failed for a reason other than the unreadable root: {msg}"
            );
        }
    }

    std::fs::set_permissions(&wiki_dir, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let stats = poll_indexed_files_above_zero(&client, &repo_root).await;
    assert_eq!(
        stats.indexed_files, 1,
        "the timer-driven retry must index the now-readable root's file"
    );

    harness.shutdown().await.expect("daemon shutdown");
}

// ── AC-7/AC-12: only ground, corpus_stats and list_tree enqueue catch-up ──

#[tokio::test]
async fn corpus_stats_enqueues_catch_up_after_read_only_calls() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ground_dir = tmp.path().join("ground");
    let repo_root = tmp.path().join("worktree");
    std::fs::create_dir_all(&repo_root).expect("mkdir worktree");
    seed_repo_layer_root(&repo_root, "proj");

    let cfg = cfg_baseline(&ground_dir);
    let harness = DaemonHarness::spawn(cfg).await;
    let client = connect_at(harness.socket()).await.expect("connect");

    let _list: ListFilesResult = client
        .call(DaemonRequest::new(
            repo_root.to_path_buf(),
            DaemonRequestPayload::ListFiles(ListFilesRequest { corpus: None }),
        ))
        .await
        .expect("list_files call");
    let _read: serde_json::Value = client
        .call(DaemonRequest::new(
            repo_root.to_path_buf(),
            DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: None,
                path: "a.md".to_string(),
            }),
        ))
        .await
        .expect("read_markdown call");

    // The registry-level proof that list_files and read_markdown create no
    // registration lives in the daemon's dispatch tests, which can read the
    // registry. Over the wire the only observable is that a trigger call
    // (`corpus_stats`) eventually indexes the file.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let stats = corpus_stats(&client, &repo_root).await;
        if stats.indexed_files == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "corpus_stats must enqueue catch-up that indexes the seeded file"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    harness.shutdown().await.expect("daemon shutdown");
}
