use std::path::PathBuf;

use anyhow::Context;

use hallouminate_config::{self, Config};
use hallouminate_daemon::oplog::{Client, ClientCall, OpLog, Outcome};
use hallouminate_daemon::{
    DaemonRequest, DaemonRequestPayload, GroundRequest, GroundResult, client_for,
};
use hallouminate_domain::common::{canonicalize_or_passthrough, expand_tilde};
use hallouminate_domain::ground::{
    Format, GroundGroupBy, GroundMatch, GroundOutput, GroundResponse, RenderOpts, render,
};

const DEFAULT_LIMIT: usize = 50;

#[derive(Debug, Default, Clone)]
pub struct GroundArgs {
    pub query: String,
    pub corpus: Option<String>,
    pub format: Format,
    pub snippet_chars: Option<usize>,
    pub top_files: Option<usize>,
    pub chunks_per_file: Option<usize>,
    pub limit: Option<usize>,
    pub match_mode: GroundMatch,
    pub group_by: GroundGroupBy,
    pub output: GroundOutput,
    pub config: Option<PathBuf>,
    /// Optional daemon socket override. Mirrors `HALLOUMINATE_SOCKET` so
    /// test fixtures can pin the socket per-test without env mutation.
    pub socket: Option<PathBuf>,
}

pub async fn cmd_ground(args: GroundArgs, oplog: &OpLog) -> anyhow::Result<()> {
    let mut call = ClientCall::start(
        oplog,
        Client::Cli,
        "ground",
        "ground",
        args.corpus.as_deref(),
    );
    let result = ground_and_print(args, &mut call).await;
    call.finish(super::fallback_outcome(&result));
    result
}

async fn ground_and_print(args: GroundArgs, call: &mut ClientCall) -> anyhow::Result<()> {
    let format = args.format;
    let snippet_chars = args.snippet_chars;
    // Build the *effective* (XDG-baseline ⊕ repo-layer) view locally so the
    // cosmetic path-prefix-strip can see repo-layer corpora — without this,
    // a user grounding from inside a repo whose `.hallouminate/config.toml`
    // declares the only corpus gets unstripped absolute paths in the
    // outline format. Discovery / merge errors degrade silently to `None`
    // here: prefix-strip is cosmetic, and the daemon will repeat the same
    // resolution and surface any real error on the dispatch path below.
    let path_prefix_strip = resolve_effective_prefix_strip(&args);
    let response = run_ground(args, call).await?;
    let opts = RenderOpts {
        snippet_chars,
        path_prefix_strip,
    };
    println!("{}", render(&response, format, &opts));
    Ok(())
}

/// Resolve the cosmetic path-prefix-strip against the *effective* (merged)
/// config the daemon will see. Mirrors `cmd_config_show`'s resolution shape:
/// load XDG baseline, capture the CLI's `current_dir`, run `resolve_for_cwd`.
/// Any error in that chain (no repo config, scalar conflict, discovery
/// failure) degrades to `None` rather than propagating — the strip is
/// purely visual and the real diagnostic surfaces in the daemon roundtrip.
fn resolve_effective_prefix_strip(args: &GroundArgs) -> Option<String> {
    let baseline = hallouminate_config::load_xdg(args.config.as_deref()).ok()?;
    let cwd = std::env::current_dir().ok()?;
    let (effective, _layers) = hallouminate_config::resolve_for_cwd(&baseline, &cwd, None).ok()?;
    resolve_path_prefix_strip(&effective, args.corpus.as_deref())
}

/// Returns the root prefix when exactly one corpus with one root is in scope.
/// The outline keeps absolute paths when multiple corpora or roots are in scope.
///
/// Resolves against `effective_corpora()` so a single configured
/// `[[repository]]` (which derives `repo:{name}:wiki` as its sole corpus)
/// gets the same single-corpus prefix-strip treatment as a single
/// `[[corpus]]` entry would. Returns `None` on a derive failure rather than
/// falling back to `cfg.corpora`: prefix-strip is cosmetic, and real
/// validation surfaces on the daemon roundtrip.
fn resolve_path_prefix_strip(cfg: &Config, requested_corpus: Option<&str>) -> Option<String> {
    let effective = cfg.effective_corpora().ok()?;
    let candidate = match requested_corpus {
        Some(name) => effective.iter().find(|c| c.name == name),
        None if effective.len() == 1 => effective.first(),
        _ => None,
    };
    let corpus = candidate?;
    if corpus.paths.len() != 1 {
        return None;
    }
    let expanded = expand_tilde(&corpus.paths[0]);
    let canonical = canonicalize_or_passthrough(&expanded).into_path_buf();
    Some(canonical.to_string_lossy().into_owned())
}

/// Route a ground request through the local daemon. Corpus name
/// resolution lives daemon-side now — the layered config model means a
/// repo-only corpus is only visible after `resolve_for_cwd`, which the
/// daemon runs per-request. Any "unknown corpus" caller error surfaces
/// from the daemon's dispatcher as `InvalidParams` instead of being
/// pre-checked here against the XDG-only view.
///
/// Fails loudly when the daemon is unreachable rather than silently
/// falling back to a direct store open — that fallback is what the spec
/// exists to remove.
///
/// Sends the request id of `call` and records the daemon answer on it.
pub async fn run_ground(args: GroundArgs, call: &mut ClientCall) -> anyhow::Result<GroundResponse> {
    let client = match client_for(args.socket.as_deref()).await {
        Ok(client) => client,
        Err(error) => {
            call.unanswered(Outcome::Unavailable);
            return Err(error);
        }
    };
    call.ready();
    // Capture CWD at the CLI entry so the daemon can run repo-config
    // discovery against the user's working directory rather than its own
    // (`.cheese/specs/repo-config-discovery.md`, AC #3). `PathBuf::new()`
    // was a seed placeholder; replacing it here is what makes the per-
    // request layered-config path effective end-to-end.
    let cwd = std::env::current_dir().context("capture current_dir for daemon request")?;
    let req = DaemonRequest::new(
        cwd,
        DaemonRequestPayload::Ground(GroundRequest {
            query: args.query,
            corpus: args.corpus,
            top_files: args.top_files,
            chunks_per_file: args.chunks_per_file,
            limit: args.limit.or(Some(DEFAULT_LIMIT)),
            snippet_chars: args.snippet_chars,
            footnote_mode: hallouminate_domain::footnotes::FootnoteMode::Include,
            match_mode: args.match_mode,
            group_by: args.group_by,
            output: args.output,
        }),
    );
    let result: GroundResult = client.call_logged(req, call).await?;
    Ok(result.response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallouminate_domain::common::CorpusConfig;
    use hallouminate_domain::repository::RepositoryConfig;

    #[test]
    fn path_prefix_strip_returns_sole_corpus_path() {
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "only".into(),
                paths: vec!["/abs/cheese".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_path_prefix_strip(&cfg, None),
            Some("/abs/cheese".to_string())
        );
    }

    #[test]
    fn path_prefix_strip_preserves_existing_trailing_slash() {
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "only".into(),
                paths: vec!["/abs/cheese/".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_path_prefix_strip(&cfg, None),
            Some("/abs/cheese/".to_string()),
            "keep the configured slash when canonical resolution fails"
        );
    }

    #[test]
    fn path_prefix_strip_canonicalizes_dot_components() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wiki = dir.path().join("wiki");
        std::fs::create_dir(&wiki)?;
        let configured = format!("{}/./wiki", dir.path().display());
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "only".into(),
                paths: vec![configured],
                ..Default::default()
            }],
            ..Default::default()
        };
        let expected = std::fs::canonicalize(wiki)?.to_string_lossy().into_owned();

        assert_eq!(resolve_path_prefix_strip(&cfg, None), Some(expected));
        Ok(())
    }

    #[test]
    fn outline_uses_relative_paths_for_a_canonical_root() -> anyhow::Result<()> {
        use hallouminate_domain::ground::DocFile;

        let directory = tempfile::tempdir()?;
        let document = directory.path().join("INDEX.md");
        std::fs::write(&document, "# Index\n")?;
        let canonical = std::fs::canonicalize(&document)?;
        let config = Config {
            corpora: vec![CorpusConfig {
                name: "wiki".into(),
                paths: vec![directory.path().to_string_lossy().into_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let response = GroundResponse {
            query: "index".into(),
            took_ms: 0,
            stats: Default::default(),
            docs: [(
                canonical.to_string_lossy().into_owned(),
                DocFile {
                    summary: None,
                    keywords: Vec::new(),
                    status: None,
                    last_verified: None,
                    score: 1.0,
                    z_score: None,
                    mtime: String::new(),
                    corpus: "wiki".into(),
                    path: Some("INDEX.md".into()),
                    stale: false,
                    chunks: Vec::new(),
                    coverage: None,
                },
            )]
            .into(),
            files: Vec::new(),
            code: Default::default(),
            warnings: Vec::new(),
        };
        let outline = render(
            &response,
            Format::Outline,
            &RenderOpts {
                path_prefix_strip: resolve_path_prefix_strip(&config, None),
                ..Default::default()
            },
        );
        assert!(
            outline.lines().any(|line| line == "INDEX.md  (1.000)"),
            "{outline}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn path_prefix_strip_canonicalizes_symlinked_root() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wiki = dir.path().join("wiki");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&wiki)?;
        std::os::unix::fs::symlink(&wiki, &alias)?;
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "only".into(),
                paths: vec![alias.to_string_lossy().into_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let expected = std::fs::canonicalize(wiki)?.to_string_lossy().into_owned();

        assert_eq!(resolve_path_prefix_strip(&cfg, None), Some(expected));
        Ok(())
    }

    #[test]
    fn path_prefix_strip_returns_none_for_multi_path_corpus() {
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "only".into(),
                paths: vec!["/a".into(), "/b".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(resolve_path_prefix_strip(&cfg, None), None);
    }

    #[test]
    fn path_prefix_strip_returns_none_for_multi_corpus_without_filter() {
        let cfg = Config {
            corpora: vec![
                CorpusConfig {
                    name: "a".into(),
                    paths: vec!["/a".into()],
                    ..Default::default()
                },
                CorpusConfig {
                    name: "b".into(),
                    paths: vec!["/b".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(resolve_path_prefix_strip(&cfg, None), None);
    }

    #[test]
    fn path_prefix_strip_uses_named_corpus_in_multi_corpus_config() {
        let cfg = Config {
            corpora: vec![
                CorpusConfig {
                    name: "a".into(),
                    paths: vec!["/a".into()],
                    ..Default::default()
                },
                CorpusConfig {
                    name: "b".into(),
                    paths: vec!["/b".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            resolve_path_prefix_strip(&cfg, Some("b")),
            Some("/b".to_string()),
        );
    }

    #[test]
    fn path_prefix_strip_returns_none_when_named_corpus_missing() {
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "a".into(),
                paths: vec!["/a".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(resolve_path_prefix_strip(&cfg, Some("ghost")), None);
    }

    #[test]
    fn path_prefix_strip_expands_tilde_in_corpus_path() {
        let cfg = Config {
            corpora: vec![CorpusConfig {
                name: "cheese".into(),
                paths: vec!["~/.cheese".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let prefix = resolve_path_prefix_strip(&cfg, None).expect("strip resolved");
        assert!(
            !prefix.starts_with('~'),
            "tilde must be expanded: got {prefix:?}"
        );
        assert!(std::path::Path::new(&prefix).ends_with(".cheese"));
    }

    #[test]
    fn path_prefix_strip_resolves_against_single_repository_wiki() {
        // A repository-only config derives exactly one corpus
        // (`repo:{name}:wiki`) with a single path under
        // `<repo>/.hallouminate/wiki`. The strip must use that derived path.
        let cfg = Config {
            repositories: vec![RepositoryConfig {
                name: "tern".into(),
                path: "/repos/tern".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_path_prefix_strip(&cfg, None),
            Some(
                std::path::Path::new("/repos/tern")
                    .join(".hallouminate/wiki")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }
}
