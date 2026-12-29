use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use hallouminate_daemon::oplog::{Client, ClientCall, OpLog, Outcome};

use crate::input_error::InputError;

mod config;
mod ground;
mod hook;
mod index;
mod init_repo;
mod wiki;

pub use config::{
    ConfigDownloadArgs, ConfigInitArgs, ConfigShowArgs, ConfigValidateArgs, cmd_config_download,
    cmd_config_init, cmd_config_show, cmd_config_validate,
};
pub use ground::{GroundArgs, cmd_ground, run_ground};
pub use hallouminate_daemon::{CorpusReport, IndexReport};
pub use hook::{HookArgs, cmd_hook_install, cmd_hook_uninstall};
pub use index::{
    AD_HOC_CORPUS_NAME, IndexArgs, cmd_index, run_index, run_index_background, select_corpora,
};
pub use init_repo::{InitRepoArgs, cmd_init_repo};
pub use wiki::{WikiStatusArgs, cmd_wiki_status};

/// CLI surface for output format selection. Mirrors `domain::ground::Format`
/// but kept in the app layer to keep `ValueEnum` (a clap dep) out of the
/// domain module.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    #[default]
    Outline,
    Json,
    JsonPretty,
}

/// CLI surface for `ground` retrieval mode. Mirrors
/// `domain::ground::GroundMatch` for the same reason as [`FormatArg`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum MatchArg {
    /// Hybrid BM25, vector, and literal retrieval.
    #[default]
    Ranked,
    /// Case-insensitive literal substring match of the whole query.
    Phrase,
}

/// CLI surface for `ground` grouping. Mirrors
/// `domain::ground::GroundGroupBy` for the same reason as [`FormatArg`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GroupByArg {
    /// One entry per matched chunk.
    #[default]
    Chunk,
    /// One entry per PDF page, with its matched chunk count.
    Page,
}

/// CLI surface for the `ground` response shape. Mirrors
/// `domain::ground::GroundOutput` for the same reason as [`FormatArg`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputArg {
    /// Ranked chunks with snippets.
    #[default]
    Hits,
    /// Matched chunk and page counts per file, with no snippets.
    Counts,
    /// One line per matched file in rank order, with no snippets.
    Paths,
}

#[derive(Debug, Parser)]
#[command(version = version_with_channel(), about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

fn version_with_channel() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{} ({})",
            env!("CARGO_PKG_VERSION"),
            hallouminate_config::channel::build_label()
        )
    })
}

impl Cli {
    pub(crate) fn logging_config_path(&self) -> Option<&std::path::Path> {
        let Command::Daemon(args) = &self.command else {
            return None;
        };
        match &args.action {
            None => args.config.as_deref(),
            Some(DaemonAction::Run) => args.config.as_deref(),
            Some(DaemonAction::Stop) => None,
            Some(DaemonAction::Restart) => None,
            Some(DaemonAction::Status) => None,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Index(IndexCli),
    Ground(GroundCli),
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Seed a repository as a hallouminate tenant: writes
    /// `.hallouminate/config.toml` declaring the `[[repository]]` plus a
    /// `.hallouminate/wiki/` skeleton. Identical on every harness.
    InitRepo(InitRepoCli),
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Boot the MCP server on stdio. Exposes `ground`, `index`,
    /// `list_corpora`, `list_files`, `list_tree`, `add_markdown`,
    /// `read_markdown`, `delete_markdown`, and `backlinks` tools to
    /// MCP-aware clients (Claude Desktop, Claude Code, etc.). The process
    /// runs until stdin closes.
    Serve,
    /// Inspect the repository's hallouminate wiki. `wiki status` lists wiki and
    /// corpus files with uncommitted git changes (worktree modifications not yet
    /// staged, plus untracked files). Read-only; runs only inside a git repo.
    Wiki {
        #[command(subcommand)]
        action: WikiAction,
    },
    /// Manage the local daemon: single owner of the LanceDB ground directory,
    /// repository registry, and per-corpus mutation locks. CLI and MCP
    /// clients talk to it over a Unix domain socket. Bare `daemon` runs it in
    /// the foreground until killed; `stop`/`restart`/`status` are lifecycle
    /// controls. Only one instance per socket can run.
    Daemon(DaemonCli),
}

#[derive(Debug, Args)]
pub struct InitRepoCli {
    /// `[[repository]]` name; the wiki becomes the `repo:<name>:wiki` corpus.
    pub name: String,
    /// Repo root to seed (created if absent; defaults to the current directory).
    #[arg(long, value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Overwrite an existing `.hallouminate/config.toml`. Never clobbers an
    /// existing wiki.
    #[arg(long)]
    pub force: bool,
}

impl From<InitRepoCli> for InitRepoArgs {
    fn from(cli: InitRepoCli) -> Self {
        Self {
            name: cli.name,
            path: cli.path,
            force: cli.force,
        }
    }
}

#[derive(Debug, Args)]
pub struct DaemonCli {
    #[command(subcommand)]
    pub action: Option<DaemonAction>,
    /// Config path override for the foreground run. Only consulted by the
    /// bare `daemon` / `daemon run` form; the lifecycle subcommands talk to
    /// an already-running daemon over the control socket.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
}

/// Daemon lifecycle action. Bare `daemon` (no subcommand) is `Run`, so
/// `ensure_daemon_running`'s `exe daemon` spawn and existing scripts keep
/// working unchanged.
#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum DaemonAction {
    /// Run the daemon in the foreground (the default).
    Run,
    /// Ask a running daemon to shut down gracefully.
    Stop,
    /// Stop a running daemon (if any) and start a fresh one.
    Restart,
    /// Report whether a daemon is reachable.
    Status,
}

impl From<DaemonCli> for hallouminate_daemon::DaemonArgs {
    fn from(cli: DaemonCli) -> Self {
        Self { config: cli.config }
    }
}

#[derive(Debug, Args)]
pub struct IndexCli {
    #[arg(long)]
    pub corpus: Option<String>,
    /// Unsupported in the daemon-backed v1 — always errors with
    /// "paths_from is not supported via the daemon yet". Kept hidden so old
    /// scripts surface the message instead of a clap-level "unknown flag".
    #[arg(long, value_name = "FILE", hide = true)]
    pub paths_from: Option<PathBuf>,
    /// Accepted for backward compatibility with pre-layered-config scripts;
    /// no longer consulted locally. The daemon owns config resolution
    /// (XDG baseline at startup + repo-layer discovery per request), so to
    /// change what corpora are visible, restart the daemon
    /// (`hallouminate daemon --config ...`) or edit `.hallouminate/config.toml`
    /// in the working directory's repo.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Override the daemon socket path. Mirrors the `HALLOUMINATE_SOCKET`
    /// env var the daemon itself reads; lets test fixtures pin per-test
    /// sockets without env mutation.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Abort the run if any selected corpus root is missing, instead of the
    /// default skip-with-warning (the missing corpus is skipped and the rest
    /// still index).
    #[arg(long)]
    pub strict: bool,
    /// Queue the catch-up on the daemon and exit once it acknowledges,
    /// without waiting for indexing to finish. Cannot combine with `--strict`.
    #[arg(long)]
    pub background: bool,
}

impl From<IndexCli> for IndexArgs {
    fn from(cli: IndexCli) -> Self {
        Self {
            corpus: cli.corpus,
            paths_from: cli.paths_from,
            config: cli.config,
            socket: cli.socket,
            strict: cli.strict,
            background: cli.background,
        }
    }
}

#[derive(Debug, Args)]
pub struct GroundCli {
    pub query: String,
    #[arg(long)]
    pub corpus: Option<String>,
    /// Output format. Default `outline` is the token-efficient ripgrep-style
    /// view. `json` and `json-pretty` emit the full structured response.
    /// Conflicts with `--full`.
    #[arg(long, value_enum, default_value_t = FormatArg::Outline, conflicts_with = "full")]
    pub format: FormatArg,
    /// Shorthand for `--format json-pretty`. The human-readable full view.
    #[arg(long, conflicts_with = "format")]
    pub full: bool,
    /// Trim each chunk's snippet to N chars (ending with `…` if truncated).
    /// Applies to every format — orthogonal to `--format` / `--full`.
    #[arg(long, value_name = "N")]
    pub snippet_chars: Option<usize>,
    #[arg(long, value_name = "N")]
    pub top_files: Option<usize>,
    #[arg(long, value_name = "N")]
    pub chunks_per_file: Option<usize>,
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Retrieval mode. `phrase` returns every chunk that contains QUERY as a
    /// case-insensitive literal substring, ranked by occurrence count. Each
    /// whitespace run counts as one space, so line breaks do not block a match.
    #[arg(long = "match", value_enum, default_value_t = MatchArg::Ranked)]
    pub match_mode: MatchArg,
    /// Unit returned within each file. `page` returns one entry per PDF page
    /// with its matched chunk count; `--chunks-per-file` then caps pages.
    #[arg(long, value_enum, default_value_t = GroupByArg::Chunk)]
    pub group_by: GroupByArg,
    /// Response shape. `counts` needs `--match phrase` and returns matched
    /// chunk and page counts for each matched file, with no snippets and no
    /// `--top-files`, `--chunks-per-file`, or `--limit` caps. It lists at most
    /// 2,000 files and warns when more match.
    #[arg(long, value_enum, default_value_t = OutputArg::Hits)]
    pub output: OutputArg,
    /// Accepted for backward compatibility; same caveat as `hallouminate
    /// index --config`. The daemon owns config resolution (XDG baseline
    /// at startup + repo-layer discovery per request), so this flag is
    /// only consulted locally for the cosmetic outline path-prefix-strip
    /// and not for the actual search.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Override the daemon socket path. Mirrors `HALLOUMINATE_SOCKET`; lets
    /// test fixtures pin per-test sockets without env mutation.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

impl From<GroundCli> for GroundArgs {
    fn from(cli: GroundCli) -> Self {
        use hallouminate_domain::ground::{Format, GroundGroupBy, GroundMatch, GroundOutput};
        let format = if cli.full {
            Format::JsonPretty
        } else {
            match cli.format {
                FormatArg::Outline => Format::Outline,
                FormatArg::Json => Format::Json,
                FormatArg::JsonPretty => Format::JsonPretty,
            }
        };
        let match_mode = match cli.match_mode {
            MatchArg::Ranked => GroundMatch::Ranked,
            MatchArg::Phrase => GroundMatch::Phrase,
        };
        let group_by = match cli.group_by {
            GroupByArg::Chunk => GroundGroupBy::Chunk,
            GroupByArg::Page => GroundGroupBy::Page,
        };
        let output = match cli.output {
            OutputArg::Hits => GroundOutput::Hits,
            OutputArg::Counts => GroundOutput::Counts,
            OutputArg::Paths => GroundOutput::Paths,
        };
        Self {
            query: cli.query,
            corpus: cli.corpus,
            format,
            snippet_chars: cli.snippet_chars,
            top_files: cli.top_files,
            chunks_per_file: cli.chunks_per_file,
            limit: cli.limit,
            match_mode,
            group_by,
            output,
            config: cli.config,
            socket: cli.socket,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum HookAction {
    Install {
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
    Uninstall {
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WikiAction {
    /// List wiki and corpus files with uncommitted git changes (worktree
    /// modifications not yet staged, plus untracked files). Staged-only changes
    /// are excluded. Roots are read from the repo's `.hallouminate/config.toml`.
    Status {
        /// Baseline config override (`--config PATH`).
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Working directory for repo-config discovery and git detection
        /// (defaults to current dir).
        #[arg(long, value_name = "PATH")]
        cwd: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the grouped text view.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    Init {
        #[arg(long)]
        force: bool,
        #[arg(long, value_name = "PATH")]
        path: Option<PathBuf>,
    },
    Show {
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Working directory for repo-config discovery (defaults to current dir).
        #[arg(long, value_name = "PATH")]
        cwd: Option<PathBuf>,
    },
    Download {
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Parse the config, print a summary, and flag unknown top-level keys
    /// (e.g. `[[corpora]]` typo for `[[corpus]]`).
    Validate {
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Working directory for repo-config discovery (defaults to current dir).
        #[arg(long, value_name = "PATH")]
        cwd: Option<PathBuf>,
    },
}

pub async fn dispatch(cli: Cli, startup: hallouminate_config::Config) -> anyhow::Result<()> {
    let oplog = OpLog::from_config(&startup.logging);
    match cli.command {
        Command::Index(args) => cmd_index(args.into(), &oplog).await,
        Command::Ground(args) => cmd_ground(args.into(), &oplog).await,
        Command::Hook { action } => match action {
            HookAction::Install { repo } => cmd_hook_install(HookArgs { repo }),
            HookAction::Uninstall { repo } => cmd_hook_uninstall(HookArgs { repo }),
        },
        Command::InitRepo(args) => cmd_init_repo(args.into()),
        Command::Wiki { action } => match action {
            WikiAction::Status { config, cwd, json } => {
                cmd_wiki_status(WikiStatusArgs { config, cwd, json })
            }
        },
        Command::Config { action } => match action {
            ConfigAction::Init { force, path } => cmd_config_init(ConfigInitArgs { force, path }),
            ConfigAction::Show { config, cwd } => cmd_config_show(ConfigShowArgs { config, cwd }),
            ConfigAction::Download { config } => cmd_config_download(ConfigDownloadArgs { config }),
            ConfigAction::Validate { config, cwd } => {
                cmd_config_validate(ConfigValidateArgs { config, cwd })
            }
        },
        Command::Serve => {
            hallouminate_daemon::ensure_daemon_running().await?;
            crate::mcp::serve_stdio(oplog).await
        }
        Command::Daemon(args) => {
            let action = args.action.clone().unwrap_or(DaemonAction::Run);
            match action {
                DaemonAction::Run => hallouminate_daemon::run_daemon(startup, args.into()).await,
                DaemonAction::Stop => {
                    let mut call = ClientCall::start(&oplog, Client::Cli, "stop", "shutdown", None);
                    let result = hallouminate_daemon::stop_logged(&mut call).await;
                    if let Ok(()) = result {
                        println!("daemon stopped");
                    }
                    call.finish(fallback_outcome(&result));
                    result
                }
                DaemonAction::Restart => {
                    let mut call =
                        ClientCall::start(&oplog, Client::Cli, "restart", "shutdown", None);
                    let result = hallouminate_daemon::restart_logged(&mut call).await;
                    if let Ok(()) = result {
                        println!("daemon restarted");
                    }
                    call.finish(fallback_outcome(&result));
                    result
                }
                DaemonAction::Status => {
                    let mut call = ClientCall::start(&oplog, Client::Cli, "status", "status", None);
                    let result = hallouminate_daemon::status_logged(&mut call).await;
                    match &result {
                        Ok(hallouminate_daemon::DaemonStatus::Running(report)) => {
                            print!("{}", render_status_report(report));
                        }
                        Ok(hallouminate_daemon::DaemonStatus::NotRunning) => {
                            println!("not running")
                        }
                        Err(_) => {}
                    }
                    call.finish(fallback_outcome(&result));
                    result.map(|_| ())
                }
            }
        }
    }
}

/// The `client_call` outcome of a CLI command for a caller result that is not
/// `ok`: `invalid_params` for a caller error, `internal` for any other failure.
fn fallback_outcome<T>(result: &anyhow::Result<T>) -> Outcome {
    let Err(error) = result else {
        return Outcome::Ok;
    };
    match error.downcast_ref::<InputError>() {
        Some(_) => Outcome::InvalidParams,
        None => Outcome::Internal,
    }
}

/// Render a daemon [`StatusReport`](hallouminate_daemon::StatusReport) for
/// `daemon status`: one line per fact, every wire field represented. Names
/// match the wire's snake_case so log greps and the JSON payload agree.
fn render_status_report(report: &hallouminate_daemon::StatusReport) -> String {
    use hallouminate_daemon::{DebtLevel, TaskName};
    use std::fmt::Write as _;

    fn task_name(task: TaskName) -> &'static str {
        match task {
            TaskName::Maintenance => "maintenance",
            TaskName::CatchUp => "catch_up",
            TaskName::WatcherPump => "watcher_pump",
            TaskName::IdleExit => "idle_exit",
            TaskName::Signal => "signal",
        }
    }

    let mut out = String::from("running\n");
    if report.per_task.is_empty() {
        out.push_str("tasks: none reported\n");
    } else {
        out.push_str("tasks:\n");
        for entry in &report.per_task {
            let _ = writeln!(
                out,
                "  {}: restarts={}",
                task_name(entry.task),
                entry.restarts,
            );
        }
    }
    let debt = match report.debt {
        DebtLevel::Ok => "ok",
        DebtLevel::Soft => "soft",
        DebtLevel::Hard => "hard",
    };
    let _ = writeln!(out, "debt: {debt}");
    let _ = writeln!(out, "deferred maintenance passes: {}", report.defer_count);
    let _ = writeln!(
        out,
        "watcher: events={} reindexes={} noop_reindexes={}",
        report.watcher.events, report.watcher.reindexes, report.watcher.noop_reindexes,
    );
    if report.degraded_watch_roots > 0 {
        let _ = writeln!(
            out,
            "watcher: {} registration(s) degraded \u{2014} periodic reconciliation only",
            report.degraded_watch_roots,
        );
    }
    let _ = write!(out, "files waiting: {}", report.waiting_files);
    if let Some(secs) = report.waiting_secs {
        let _ = write!(out, " ({secs}s since the queue was empty)");
    }
    out.push('\n');
    if let Some(secs) = report.maintenance_blocking_secs {
        let _ = writeln!(out, "maintenance: blocking writes for {secs}s");
    }
    if report.recent_watchdog_aborts > 0 {
        let _ = writeln!(
            out,
            "watchdog: stopped a frozen daemon {} time(s) in the hour before this start",
            report.recent_watchdog_aborts,
        );
    }
    if !report.missing_folders.is_empty() {
        out.push_str("missing folders (optional; watched once created):\n");
        for folder in report.missing_folders.iter().take(MISSING_FOLDER_LINES) {
            let _ = writeln!(out, "  {} ({})", folder.path, folder.corpora.join(", "));
        }
        let hidden = report
            .missing_folders
            .len()
            .saturating_sub(MISSING_FOLDER_LINES);
        if hidden > 0 {
            let _ = writeln!(out, "  ... and {hidden} more");
        }
    }
    out
}

/// Most missing folders that `daemon status` lists by path.
const MISSING_FOLDER_LINES: usize = 10;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_output_names_the_build_channel() {
        let error = Cli::try_parse_from(["hallouminate", "--version"])
            .expect_err("--version exits through clap");
        let expected = format!(
            "hallouminate {} ({})\n",
            env!("CARGO_PKG_VERSION"),
            hallouminate_config::channel::build_label()
        );
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn parses_index_subcommand() {
        let cli = Cli::try_parse_from(["hallouminate", "index"]).expect("parse index");
        assert!(matches!(cli.command, Command::Index(_)));
    }

    #[test]
    fn parses_index_with_corpus_and_paths_from() {
        let cli = Cli::try_parse_from([
            "hallouminate",
            "index",
            "--corpus",
            "docs",
            "--paths-from",
            "/tmp/p.txt",
        ])
        .expect("parse");
        match cli.command {
            Command::Index(args) => {
                assert_eq!(args.corpus.as_deref(), Some("docs"));
                assert_eq!(args.paths_from, Some(PathBuf::from("/tmp/p.txt")));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_subcommand_with_query_and_outline_default() {
        let cli =
            Cli::try_parse_from(["hallouminate", "ground", "spice melange"]).expect("parse ground");
        match cli.command {
            Command::Ground(args) => {
                assert_eq!(args.query, "spice melange");
                assert!(!args.full);
                assert_eq!(args.format, FormatArg::Outline);
                assert_eq!(args.corpus, None);
                assert_eq!(args.snippet_chars, None);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_with_format_json_flag() {
        let cli = Cli::try_parse_from(["hallouminate", "ground", "q", "--format", "json"])
            .expect("parse");
        match cli.command {
            Command::Ground(args) => {
                assert_eq!(args.format, FormatArg::Json);
                assert!(!args.full);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_with_full_flag() {
        let cli = Cli::try_parse_from(["hallouminate", "ground", "q", "--full"]).expect("parse");
        match cli.command {
            Command::Ground(args) => {
                assert!(args.full);
                // GroundArgs conversion maps --full → Format::JsonPretty.
                let ga: GroundArgs = args.into();
                assert_eq!(ga.format, hallouminate_domain::ground::Format::JsonPretty);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_with_snippet_chars() {
        let cli = Cli::try_parse_from(["hallouminate", "ground", "q", "--snippet-chars", "80"])
            .expect("parse");
        match cli.command {
            Command::Ground(args) => assert_eq!(args.snippet_chars, Some(80)),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_with_overrides() {
        let cli = Cli::try_parse_from([
            "hallouminate",
            "ground",
            "tokio",
            "--corpus",
            "docs",
            "--format",
            "json-pretty",
            "--top-files",
            "5",
            "--chunks-per-file",
            "2",
            "--limit",
            "20",
            "--match",
            "phrase",
            "--group-by",
            "page",
            "--output",
            "counts",
        ])
        .expect("parse ground with flags");
        match cli.command {
            Command::Ground(args) => {
                assert_eq!(args.match_mode, MatchArg::Phrase);
                assert_eq!(args.group_by, GroupByArg::Page);
                assert_eq!(args.output, OutputArg::Counts);
                assert_eq!(args.query, "tokio");
                assert_eq!(args.corpus.as_deref(), Some("docs"));
                assert_eq!(args.format, FormatArg::JsonPretty);
                assert_eq!(args.top_files, Some(5));
                assert_eq!(args.chunks_per_file, Some(2));
                assert_eq!(args.limit, Some(20));
                let mapped = GroundArgs::from(args);
                assert_eq!(
                    mapped.match_mode,
                    hallouminate_domain::ground::GroundMatch::Phrase
                );
                assert_eq!(
                    mapped.group_by,
                    hallouminate_domain::ground::GroundGroupBy::Page
                );
                assert_eq!(
                    mapped.output,
                    hallouminate_domain::ground::GroundOutput::Counts
                );
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_ground_paths_output() {
        let cli = Cli::try_parse_from(["hallouminate", "ground", "tokio", "--output", "paths"])
            .expect("parse ground with paths output");
        let Command::Ground(args) = cli.command else {
            panic!("wrong variant");
        };
        assert_eq!(args.output, OutputArg::Paths);
        let mapped = GroundArgs::from(args);
        assert_eq!(
            mapped.output,
            hallouminate_domain::ground::GroundOutput::Paths
        );
    }

    #[test]
    fn rejects_ground_without_query() {
        let err = Cli::try_parse_from(["hallouminate", "ground"]).expect_err("query required");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rejects_full_and_format_together() {
        // The two flags are mutually exclusive — clap should error before
        // dispatch instead of letting the user wonder which one won.
        let err =
            Cli::try_parse_from(["hallouminate", "ground", "q", "--full", "--format", "json"])
                .expect_err("conflicting flags must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn rejects_removed_pretty_flag() {
        // Pre-1.0 break: --pretty was the old name for what's now --full.
        // clap must surface a clean unknown-arg error instead of silently
        // ignoring the flag and emitting compact JSON.
        let err = Cli::try_parse_from(["hallouminate", "ground", "q", "--pretty"])
            .expect_err("--pretty must be rejected as unknown");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn parses_daemon_subcommand_without_args() {
        let cli = Cli::try_parse_from(["hallouminate", "daemon"]).expect("parse daemon");
        match cli.command {
            Command::Daemon(args) => {
                assert!(args.config.is_none(), "--config defaults to None");
                let inner: hallouminate_daemon::DaemonArgs = args.into();
                assert!(inner.config.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_daemon_subcommand_with_config_flag() {
        let cli = Cli::try_parse_from(["hallouminate", "daemon", "--config", "/tmp/cfg.toml"])
            .expect("parse daemon --config");
        match cli.command {
            Command::Daemon(args) => {
                assert_eq!(args.config, Some(PathBuf::from("/tmp/cfg.toml")));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parses_hook_install_and_uninstall() {
        let install =
            Cli::try_parse_from(["hallouminate", "hook", "install"]).expect("parse hook install");
        match install.command {
            Command::Hook {
                action: HookAction::Install { repo },
            } => assert_eq!(repo, None),
            other => panic!("wrong variant: {other:?}"),
        }
        let uninstall = Cli::try_parse_from(["hallouminate", "hook", "uninstall"])
            .expect("parse hook uninstall");
        match uninstall.command {
            Command::Hook {
                action: HookAction::Uninstall { repo },
            } => assert_eq!(repo, None),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_hook_install_with_repo_path() {
        let cli = Cli::try_parse_from(["hallouminate", "hook", "install", "--repo", "/tmp/r"])
            .expect("parse hook install --repo");
        match cli.command {
            Command::Hook {
                action: HookAction::Install { repo },
            } => assert_eq!(repo, Some(PathBuf::from("/tmp/r"))),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_config_init_and_show() {
        let init =
            Cli::try_parse_from(["hallouminate", "config", "init"]).expect("parse config init");
        match init.command {
            Command::Config {
                action: ConfigAction::Init { force, path },
            } => {
                assert!(!force);
                assert_eq!(path, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let show =
            Cli::try_parse_from(["hallouminate", "config", "show"]).expect("parse config show");
        match show.command {
            Command::Config {
                action: ConfigAction::Show { config, cwd: _ },
            } => assert_eq!(config, None),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_config_init_with_force_and_path() {
        let cli = Cli::try_parse_from([
            "hallouminate",
            "config",
            "init",
            "--force",
            "--path",
            "/tmp/cfg.toml",
        ])
        .expect("parse");
        match cli.command {
            Command::Config {
                action: ConfigAction::Init { force, path },
            } => {
                assert!(force);
                assert_eq!(path, Some(PathBuf::from("/tmp/cfg.toml")));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_config_show_with_explicit_config_path() {
        let cli =
            Cli::try_parse_from(["hallouminate", "config", "show", "--config", "/tmp/c.toml"])
                .expect("parse");
        match cli.command {
            Command::Config {
                action: ConfigAction::Show { config, cwd: _ },
            } => assert_eq!(config, Some(PathBuf::from("/tmp/c.toml"))),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_config_download_with_explicit_config_path() {
        let cli = Cli::try_parse_from([
            "hallouminate",
            "config",
            "download",
            "--config",
            "/tmp/c.toml",
        ])
        .expect("parse");
        match cli.command {
            Command::Config {
                action: ConfigAction::Download { config },
            } => assert_eq!(config, Some(PathBuf::from("/tmp/c.toml"))),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rejects_missing_subcommand() {
        let err = Cli::try_parse_from(["hallouminate"]).expect_err("requires subcommand");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn rejects_unknown_hook_action() {
        let err = Cli::try_parse_from(["hallouminate", "hook", "frobnicate"])
            .expect_err("unknown hook action");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn parses_init_repo_with_name_only() {
        let cli = Cli::try_parse_from(["hallouminate", "init-repo", "demo"]).expect("parse");
        match cli.command {
            Command::InitRepo(args) => {
                assert_eq!(args.name, "demo");
                assert_eq!(args.path, None);
                assert!(!args.force);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_init_repo_with_path_and_force() {
        let cli = Cli::try_parse_from([
            "hallouminate",
            "init-repo",
            "demo",
            "--path",
            "/tmp/repo",
            "--force",
        ])
        .expect("parse");
        match cli.command {
            Command::InitRepo(args) => {
                assert_eq!(args.name, "demo");
                assert_eq!(args.path, Some(PathBuf::from("/tmp/repo")));
                assert!(args.force);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn rejects_init_repo_without_name() {
        let err = Cli::try_parse_from(["hallouminate", "init-repo"]).expect_err("name required");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn logging_config_path_uses_only_foreground_daemon_override() {
        let daemon =
            Cli::try_parse_from(["hallouminate", "daemon", "--config", "/tmp/logging.toml"])
                .expect("parse foreground daemon config");
        assert_eq!(
            daemon.logging_config_path(),
            Some(std::path::Path::new("/tmp/logging.toml"))
        );

        let index = Cli::try_parse_from(["hallouminate", "index", "--config", "/tmp/ignored.toml"])
            .expect("parse index config");
        assert_eq!(index.logging_config_path(), None);
    }

    #[test]
    fn logging_config_path_ignores_daemon_lifecycle_subcommands() {
        let explicit_run = Cli::try_parse_from([
            "hallouminate",
            "daemon",
            "--config",
            "/tmp/logging.toml",
            "run",
        ])
        .expect("parse explicit daemon run config");
        assert_eq!(
            explicit_run.logging_config_path(),
            Some(std::path::Path::new("/tmp/logging.toml"))
        );

        for lifecycle_arg in ["stop", "restart", "status"] {
            let cli = Cli::try_parse_from([
                "hallouminate",
                "daemon",
                "--config",
                "/tmp/logging.toml",
                lifecycle_arg,
            ])
            .unwrap_or_else(|e| panic!("parse daemon {lifecycle_arg} config: {e}"));
            assert_eq!(
                cli.logging_config_path(),
                None,
                "daemon {lifecycle_arg} must not consult the foreground --config override"
            );
        }
    }

    #[test]
    fn daemon_status_render_covers_every_report_field() {
        // WHY: a field silently dropped by the renderer would pass
        // type-check but hide a fact that `daemon status` must report.
        use hallouminate_daemon::{DebtLevel, StatusReport, TaskName, TaskStatus, WatcherCounters};
        let report = StatusReport {
            per_task: vec![
                TaskStatus {
                    task: TaskName::Maintenance,
                    restarts: 0,
                },
                TaskStatus {
                    task: TaskName::WatcherPump,
                    restarts: 3,
                },
            ],
            debt: DebtLevel::Soft,
            defer_count: 4,
            watcher: WatcherCounters {
                events: 12,
                reindexes: 5,
                noop_reindexes: 2,
            },
            degraded_watch_roots: 0,
            waiting_files: 7,
            waiting_secs: Some(320),
            maintenance_blocking_secs: Some(41),
            recent_watchdog_aborts: 2,
            missing_folders: Vec::new(),
        };
        let rendered = render_status_report(&report);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "running",
                "tasks:",
                "  maintenance: restarts=0",
                "  watcher_pump: restarts=3",
                "debt: soft",
                "deferred maintenance passes: 4",
                "watcher: events=12 reindexes=5 noop_reindexes=2",
                "files waiting: 7 (320s since the queue was empty)",
                "maintenance: blocking writes for 41s",
                "watchdog: stopped a frozen daemon 2 time(s) in the hour before this start",
            ],
        );
    }

    #[test]
    fn daemon_status_render_reports_degraded_watch_roots_when_present() {
        // WHY: a degraded native watcher must not look healthy on
        // `daemon status` -- the acceptance criterion is one explicit line
        // naming the fallback to periodic reconciliation, absent when the
        // count is zero (covered by the empty-report test below).
        use hallouminate_daemon::{DebtLevel, StatusReport, WatcherCounters};
        let report = StatusReport {
            per_task: Vec::new(),
            debt: DebtLevel::Ok,
            defer_count: 0,
            watcher: WatcherCounters::default(),
            degraded_watch_roots: 2,
            waiting_files: 0,
            waiting_secs: None,
            maintenance_blocking_secs: None,
            recent_watchdog_aborts: 0,
            missing_folders: Vec::new(),
        };
        let rendered = render_status_report(&report);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "running",
                "tasks: none reported",
                "debt: ok",
                "deferred maintenance passes: 0",
                "watcher: events=0 reindexes=0 noop_reindexes=0",
                "watcher: 2 registration(s) degraded — periodic reconciliation only",
                "files waiting: 0",
            ],
        );
    }

    #[test]
    fn daemon_status_render_lists_missing_folders_up_to_a_limit() {
        use hallouminate_daemon::{DebtLevel, MissingFolder, StatusReport, WatcherCounters};
        let mut missing_folders = Vec::new();
        for index in 0..12 {
            missing_folders.push(MissingFolder {
                path: format!("/gone/{index:02}"),
                corpora: vec!["one".to_string(), "two".to_string()],
            });
        }
        let report = StatusReport {
            per_task: Vec::new(),
            debt: DebtLevel::Ok,
            defer_count: 0,
            watcher: WatcherCounters::default(),
            degraded_watch_roots: 0,
            waiting_files: 0,
            waiting_secs: None,
            maintenance_blocking_secs: None,
            recent_watchdog_aborts: 0,
            missing_folders,
        };
        let rendered = render_status_report(&report);
        let lines: Vec<&str> = rendered.lines().skip(6).collect();
        assert_eq!(lines.len(), 12, "{rendered}");
        assert_eq!(
            lines[0],
            "missing folders (optional; watched once created):"
        );
        assert_eq!(lines[1], "  /gone/00 (one, two)");
        assert_eq!(lines[10], "  /gone/09 (one, two)");
        assert_eq!(lines[11], "  ... and 2 more");
    }

    #[test]
    fn daemon_status_render_handles_an_idle_report() {
        use hallouminate_daemon::{DebtLevel, StatusReport, WatcherCounters};
        let report = StatusReport {
            per_task: Vec::new(),
            debt: DebtLevel::Ok,
            defer_count: 0,
            watcher: WatcherCounters::default(),
            degraded_watch_roots: 0,
            waiting_files: 0,
            waiting_secs: None,
            maintenance_blocking_secs: None,
            recent_watchdog_aborts: 0,
            missing_folders: Vec::new(),
        };
        let rendered = render_status_report(&report);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "running",
                "tasks: none reported",
                "debt: ok",
                "deferred maintenance passes: 0",
                "watcher: events=0 reindexes=0 noop_reindexes=0",
                "files waiting: 0",
            ],
        );
    }
}
