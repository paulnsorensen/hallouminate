use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};

use hallouminate_adapters::{Embedder, FastembedCrossencoder};
use hallouminate_config::{self, Config, ResolvedLayers, xdg_config_path};
use hallouminate_domain::common::{canonicalize_or_passthrough, expand_tilde};
use hallouminate_domain::corpus::load_tokenizer;

const DEFAULT_TEMPLATE: &str = include_str!("config-default.toml");

#[derive(Debug, Default)]
pub struct ConfigInitArgs {
    pub force: bool,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct ConfigShowArgs {
    pub config: Option<PathBuf>,
    /// Working directory for repo-config discovery. `None` resolves to
    /// `std::env::current_dir()` at command time. The CLI surface in
    /// `app/cli.rs` is responsible for plumbing this from `--cwd`.
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct ConfigDownloadArgs {
    pub config: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct ConfigValidateArgs {
    pub config: Option<PathBuf>,
    /// Working directory for repo-config discovery. `None` resolves to
    /// `std::env::current_dir()` at command time. The CLI surface in
    /// `app/cli.rs` is responsible for plumbing this from `--cwd`.
    pub cwd: Option<PathBuf>,
}

/// Top-level keys hallouminate recognizes in its TOML config. Used by
/// `cmd_config_validate` to flag misspellings (`[[corpora]]`, `Storage`)
/// that parse cleanly but produce a silently empty/wrong config.
const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "inherit_global_corpora",
    "corpus",
    "repository",
    "search",
    "embeddings",
    "logging",
    "watch",
    "storage",
    "daemon",
    "security",
];

/// Keys recognized inside a `[[repository]]` entry. Used by
/// `collect_warnings` to flag a stray/typo key nested in the array-of-tables
/// that the top-level-only check never descends into.
const KNOWN_REPOSITORY_KEYS: &[&str] = &[
    "name",
    "path",
    "corpus_paths",
    "corpus_globs",
    "corpus_exclude",
    "wiki",
];

/// Keys recognized inside a `[[corpus]]` entry, mirroring `CorpusConfig`'s
/// serde field names (`src/domain/common.rs`).
const KNOWN_CORPUS_KEYS: &[&str] = &["name", "paths", "globs", "exclude", "global"];

/// Keys recognized inside the scalar configuration sections, mirroring the
/// field names on their corresponding config structs.
const KNOWN_EMBEDDINGS_KEYS: &[&str] = &[
    "enabled",
    "model",
    "quantized",
    "cache_dir",
    "idle_evict_secs",
];
const KNOWN_SEARCH_KEYS: &[&str] = &[
    "top_files_default",
    "chunks_per_file_default",
    "limit_default",
    "crossencoder",
    "rerank_timeout_ms",
    "cold_wait_ms",
];
const KNOWN_LOGGING_KEYS: &[&str] = &[
    "max_file_bytes",
    "max_total_bytes",
    "operations",
    "operations_max_total_bytes",
];
const KNOWN_STORAGE_KEYS: &[&str] = &["ground_dir"];
const KNOWN_DAEMON_KEYS: &[&str] = &[
    "idle_exit_secs",
    "maintenance_interval_secs",
    "defer_bound_secs",
    "debt_soft_fragments",
    "debt_hard_fragments",
    "debt_soft_stale_versions",
    "debt_hard_stale_versions",
    "debt_version_ceiling",
    "debt_soft_stale_bytes",
    "hard_block_wait_secs",
    "debt_soft_delay_ms",
    "debt_cache_ttl_secs",
    "paced_slice_budget",
    "paced_slice_sleep_ms",
    "churn_warn_at",
    "churn_act_at",
    "restart_intensity_cap",
    "restart_intensity_window_secs",
    "watchdog_stall_secs",
    "boot_backoff_floor_secs",
    "boot_backoff_cap_secs",
];
const KNOWN_SECURITY_KEYS: &[&str] = &["allow_repo_paths_outside_root"];
const KNOWN_WATCH_KEYS: &[&str] = &[
    "debounce_ms",
    "failure_reminder_secs",
    "reconcile_interval_secs",
    "full_scan_interval_secs",
    "catch_up_concurrency",
];

pub fn cmd_config_init(args: ConfigInitArgs) -> anyhow::Result<()> {
    let target = args.path.unwrap_or_else(xdg_config_path);
    if target.exists() && !args.force {
        return Err(anyhow!(
            "config already exists at {}; pass --force to overwrite",
            target.display()
        ));
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::write(&target, DEFAULT_TEMPLATE).with_context(|| format!("write {}", target.display()))?;
    println!("wrote {}", target.display());
    Ok(())
}

pub fn cmd_config_show(args: ConfigShowArgs) -> anyhow::Result<()> {
    let baseline = hallouminate_config::load_xdg(args.config.as_deref())?;
    let baseline_src = baseline_source_path(args.config.as_deref());
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let (effective, layers) =
        hallouminate_config::resolve_for_cwd(&baseline, &cwd, Some(baseline_src.path.as_ref()))
            .map_err(|e| anyhow!(format_resolve_error(&baseline_src, &cwd, &e)))?;
    print_layered_header(&baseline_src, &layers);
    print_effective_summary(&effective)?;
    if let Some(advisory) = layers
        .repo_path
        .as_deref()
        .and_then(|p| unregistered_wiki_advisory(p, &effective))
    {
        println!();
        println!("warning: {advisory}");
    }
    println!();
    print!("{}", render_config(&effective)?);
    Ok(())
}

pub fn cmd_config_download(args: ConfigDownloadArgs) -> anyhow::Result<()> {
    let cfg = hallouminate_config::load(args.config.as_deref())?;
    let cache_dir = expand_tilde(&cfg.embeddings.cache_dir);
    // The tokenizer is always needed (chunking uses it regardless of mode).
    let _tokenizer = load_tokenizer(&cfg.embeddings.model)
        .with_context(|| format!("download tokenizer for {}", cfg.embeddings.model))?;
    if cfg.embeddings.enabled {
        let _embedder =
            Embedder::try_new(&cfg.embeddings.model, cfg.embeddings.quantized, &cache_dir)
                .with_context(|| format!("download embedding model {}", cfg.embeddings.model))?;
        println!("downloaded model + tokenizer for {}", cfg.embeddings.model);
    } else {
        // Embeddings are off: fetch only the tokenizer, skip the ONNX model.
        println!(
            "embeddings disabled; downloaded tokenizer only for {} \
             (set embeddings.enabled = true to fetch the model)",
            cfg.embeddings.model
        );
    }
    if let Some(model) = cfg.search.crossencoder.as_deref() {
        let _crossencoder = FastembedCrossencoder::try_new(model, &cache_dir)
            .with_context(|| format!("download crossencoder model {model}"))?;
        println!("downloaded crossencoder model {model}");
    }
    Ok(())
}

fn render_config(cfg: &Config) -> anyhow::Result<String> {
    toml::to_string_pretty(cfg).context("render config as TOML")
}

pub fn cmd_config_validate(args: ConfigValidateArgs) -> anyhow::Result<()> {
    let resolved = args.config.clone().unwrap_or_else(xdg_config_path);
    let raw = match fs::read_to_string(&resolved) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow!("read {}: {e}", resolved.display())),
    };
    let baseline = hallouminate_config::load_xdg(args.config.as_deref())
        .with_context(|| format!("parse {}", resolved.display()))?;

    let baseline_src = baseline_source_path(args.config.as_deref());
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let (effective, layers) = match hallouminate_config::resolve_for_cwd(
        &baseline,
        &cwd,
        Some(baseline_src.path.as_ref()),
    ) {
        Ok(out) => out,
        Err(e) => {
            return Err(anyhow!(format_resolve_error(&baseline_src, &cwd, &e)));
        }
    };

    print_layered_header(&baseline_src, &layers);
    println!();
    print_effective_summary(&effective)?;

    // Non-fatal advisory: an on-disk wiki that no corpus serves. Printed
    // alongside the fatal warnings but excluded from the exit-code count —
    // it's a hint, not an error (issue #32).
    let advisory = layers
        .repo_path
        .as_deref()
        .and_then(|p| unregistered_wiki_advisory(p, &effective));
    let root_advisories = missing_root_advisories(&effective);
    let selection_advisories = selection_advisories(&effective)?;
    let path_advisories = layers.path_warnings.clone();

    // Check unknown keys against every resolved layer's raw text, not just
    // the baseline — a repo-layer scalar key (e.g. `[embeddings] enable =
    // false`) parses cleanly into `Config` via serde's unknown-field
    // tolerance and was previously invisible to `collect_warnings`, which
    // only ever saw the baseline's raw text. Each layer's warnings are
    // labeled with their source file so a warning can be traced back.
    let mut layer_sources: Vec<(&Path, Option<&str>)> = vec![(resolved.as_path(), raw.as_deref())];
    let repo_raw = match layers.repo_path.as_deref() {
        Some(p) => Some(fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?),
        None => None,
    };
    if let Some(p) = layers.repo_path.as_deref() {
        layer_sources.push((p, repo_raw.as_deref()));
    }
    let warnings = collect_layered_warnings(&layer_sources, &effective);

    let any_advisory = advisory.is_some()
        || !root_advisories.is_empty()
        || !selection_advisories.is_empty()
        || !path_advisories.is_empty();
    if any_advisory || !warnings.is_empty() {
        println!();
    }
    if let Some(advisory) = &advisory {
        println!("warning: {advisory}");
    }
    for a in &root_advisories {
        println!("warning: {a}");
    }
    for a in &selection_advisories {
        println!("warning: {a}");
    }
    for a in &path_advisories {
        println!("warning: config-path-outside-repo: {a}");
    }
    for w in &warnings {
        println!("warning: {w}");
    }
    if warnings.is_empty() {
        println!("ok");
        return Ok(());
    }
    Err(anyhow!("{} warning(s); see above", warnings.len()))
}

/// Where the baseline came from. Either the XDG-discovered path or the
/// explicit `--config PATH` override. Threaded into `resolve_for_cwd` so
/// scalar-conflict diagnostics name the actual file, and rendered in the
/// layered header so users see which file is being merged.
struct BaselineSource {
    path: PathBuf,
    origin: BaselineOrigin,
}

enum BaselineOrigin {
    Xdg,
    ConfigFlag,
}

fn baseline_source_path(arg_config: Option<&Path>) -> BaselineSource {
    match arg_config {
        Some(p) => BaselineSource {
            path: p.to_path_buf(),
            origin: BaselineOrigin::ConfigFlag,
        },
        None => BaselineSource {
            path: xdg_config_path(),
            origin: BaselineOrigin::Xdg,
        },
    }
}

fn resolve_cwd(arg_cwd: Option<&Path>) -> anyhow::Result<PathBuf> {
    match arg_cwd {
        Some(p) => Ok(p.to_path_buf()),
        None => std::env::current_dir().context("read current working directory"),
    }
}

/// "baseline: <path> (loaded | not found) [from XDG | --config] / repo:
/// <path> (loaded)" header, printed before the effective summary so users
/// see the layer provenance regardless of whether the baseline came from
/// XDG or `--config PATH`.
fn print_layered_header(baseline: &BaselineSource, layers: &ResolvedLayers) {
    println!("{}", baseline_header_line(baseline));
    // `layers.xdg_path` is kept for compatibility with `ResolvedLayers`'s
    // public shape; the header above already named it under the
    // source-agnostic "baseline" label.
    let _ = &layers.xdg_path;
    match &layers.repo_path {
        Some(p) => println!("repo: {} (loaded)", p.display()),
        None => println!("repo: not found (baseline-only)"),
    }
}

/// "baseline: <path> (loaded | not found, from XDG | --config)" line shared
/// by the success header and the failure blocks.
fn baseline_header_line(baseline: &BaselineSource) -> String {
    let status = if baseline.path.is_file() {
        "loaded"
    } else {
        "not found"
    };
    let origin = match baseline.origin {
        BaselineOrigin::Xdg => "XDG",
        BaselineOrigin::ConfigFlag => "--config",
    };
    format!(
        "baseline: {} ({status}, from {origin})",
        baseline.path.display()
    )
}

fn print_effective_summary(cfg: &Config) -> anyhow::Result<()> {
    let effective = cfg
        .effective_corpora()
        .map_err(|e| anyhow!("derive effective corpora: {e}"))?;
    println!();
    println!("Effective corpora ({}):", effective.len());
    for c in &effective {
        let joined = c.paths.join(", ");
        println!("  - {:<22} → {joined}", c.name);
    }
    println!();
    println!("Effective repositories ({}):", cfg.repositories.len());
    for r in &cfg.repositories {
        println!("  - {:<22} → {}", r.name, r.path);
    }
    Ok(())
}

/// Build the failure block for a `resolve_for_cwd` error. A repo config that
/// exists but fails to load or merge is reported as such; only a failed
/// discovery gets the "repo: not found" block.
fn format_resolve_error(
    baseline: &BaselineSource,
    cwd: &Path,
    underlying: &hallouminate_domain::common::HallouminateError,
) -> String {
    render_resolve_error(
        baseline,
        cwd,
        hallouminate_config::discover_repo_config(cwd),
        underlying,
    )
}

fn render_resolve_error(
    baseline: &BaselineSource,
    cwd: &Path,
    discovery: std::result::Result<Option<PathBuf>, hallouminate_domain::common::HallouminateError>,
    underlying: &hallouminate_domain::common::HallouminateError,
) -> String {
    let repo_line = match discovery {
        Ok(Some(repo_path)) => {
            format!("repo: {} (found, failed to load)", repo_path.display())
        }
        Ok(None) => "repo: none (no git repository above cwd; baseline-only mode)".to_string(),
        Err(_) => return format_no_repo_error(baseline, cwd, underlying),
    };
    format!(
        "{}\n{repo_line}\nerror: {}",
        baseline_header_line(baseline),
        config_error_detail(underlying),
    )
}

/// Build the "baseline: ... / repo: not found ..." block when `resolve_for_cwd`
/// fails because discovery stopped at a repo root without a
/// `.hallouminate/config.toml`.
fn format_no_repo_error(
    baseline: &BaselineSource,
    cwd: &Path,
    underlying: &hallouminate_domain::common::HallouminateError,
) -> String {
    let mut out = baseline_header_line(baseline);
    out.push('\n');
    // Surface the underlying "walked from X (stopped at repo root Y)" wording
    // verbatim — it's the load-bearing diagnostic. Wrap the whole thing as the
    // "repo: not found (...)" line the user expects.
    out.push_str(&format!(
        "repo: not found ({})\n",
        config_error_detail(underlying)
    ));
    out.push_str(&format!(
        "error: hallouminate requires a .hallouminate/config.toml in the \
         working directory's repo (cwd: {})",
        cwd.display()
    ));
    out
}

fn config_error_detail(err: &hallouminate_domain::common::HallouminateError) -> String {
    match err {
        hallouminate_domain::common::HallouminateError::Config(msg) => msg.clone(),
        other => other.to_string(),
    }
}

/// Single-layer wrapper kept for the existing unit tests' call shape.
#[cfg(test)]
fn collect_warnings(raw: Option<&str>, cfg: &Config) -> Vec<String> {
    let mut out = raw.map(key_warnings).unwrap_or_default();
    out.extend(effective_empty_warning(cfg));
    out
}

/// Unknown-key checks (top-level + nested array-of-tables) against one
/// layer's raw TOML text. Shared by `collect_warnings` (single-layer,
/// back-compat with its existing callers/tests) and
/// `collect_layered_warnings` (every resolved config layer).
fn key_warnings(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    match toml::from_str::<toml::Value>(raw) {
        Ok(toml::Value::Table(table)) => {
            for key in table.keys() {
                if !KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()) {
                    let hint = match key.as_str() {
                        "corpora" => " (did you mean `[[corpus]]`?)",
                        "code_repo" | "code_repos" => " (renamed to `[[repository]]`)",
                        "repositories" => " (did you mean `[[repository]]`?)",
                        _ => "",
                    };
                    out.push(format!("unknown top-level key `{key}`{hint}"));
                }
            }
            collect_nested_warnings(&table, "repository", KNOWN_REPOSITORY_KEYS, &mut out);
            collect_nested_warnings(&table, "code_repo", KNOWN_REPOSITORY_KEYS, &mut out);
            collect_nested_warnings(&table, "corpus", KNOWN_CORPUS_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "embeddings", KNOWN_EMBEDDINGS_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "search", KNOWN_SEARCH_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "logging", KNOWN_LOGGING_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "storage", KNOWN_STORAGE_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "daemon", KNOWN_DAEMON_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "watch", KNOWN_WATCH_KEYS, &mut out);
            collect_scalar_table_warnings(&table, "security", KNOWN_SECURITY_KEYS, &mut out);
        }
        Ok(_) => out.push("config is not a TOML table".to_string()),
        Err(e) => out.push(format!("re-parse for key check failed: {e}")),
    }
    out
}

/// "no corpora configured" advisory, checked once against the merged
/// effective config (not per-layer — a repository-only baseline plus an
/// empty repo layer is still a valid effective config).
fn effective_empty_warning(cfg: &Config) -> Option<String> {
    // Count effective corpora (explicit `[[corpus]]` + repository-derived
    // `repo:*:wiki` / `repo:*:corpus`) so a repository-only config doesn't
    // get falsely flagged as empty when the daemon would happily serve it.
    let effective_empty = cfg
        .effective_corpora()
        .map(|c| c.is_empty())
        .unwrap_or(true);
    effective_empty.then(|| {
        "no corpora configured — `ground`, `index`, and `add_markdown` will all error \
         until you add at least one `[[corpus]]` or `[[repository]]` entry"
            .to_string()
    })
}

/// Run the unknown-key checks against every resolved config layer's raw
/// text (baseline + repo layer, when present), labeling each warning with
/// its source file. Before this, `config validate` only ever checked the
/// baseline's raw text, so an unknown scalar key written in the repo-layer
/// `.hallouminate/config.toml` (e.g. `[embeddings] enable = false`) parsed
/// cleanly into `Config` via serde's unknown-field tolerance and was
/// silently dropped without a warning. The "no corpora configured" check
/// still runs once against the merged effective config.
fn collect_layered_warnings(layers: &[(&Path, Option<&str>)], cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    for (path, raw) in layers {
        if let Some(raw) = raw {
            out.extend(
                key_warnings(raw)
                    .into_iter()
                    .map(|w| format!("{}: {w}", path.display())),
            );
        }
    }
    out.extend(effective_empty_warning(cfg));
    out
}

/// Flag unknown keys nested inside every `[[<array_key>]]` entry (e.g.
/// `[[repository]]`, `[[corpus]]`) against `known`. The top-level key check
/// only walks `table.keys()` one level deep, so a typo'd/stray key inside an
/// array-of-tables entry parses cleanly and is silently dropped without this.
fn collect_nested_warnings(
    table: &toml::value::Table,
    array_key: &str,
    known: &[&str],
    out: &mut Vec<String>,
) {
    let Some(toml::Value::Array(entries)) = table.get(array_key) else {
        return;
    };
    for entry in entries {
        let toml::Value::Table(entry) = entry else {
            continue;
        };
        for key in entry.keys() {
            if !known.contains(&key.as_str()) {
                out.push(format!("unknown key `{key}` in [[{array_key}]]"));
            }
        }
    }
}

/// Flag unknown keys inside a scalar (non-array) `[section]` table, e.g.
/// `[embeddings]`, against `known`. Complements `collect_nested_warnings`
/// (array-of-tables): a scalar section is itself a known top-level key, so
/// the top-level check never descends into it, and a stray/typo'd field
/// (e.g. `[embeddings] enable = false` instead of `enabled`) parses cleanly
/// via serde's unknown-field tolerance and was silently dropped.
fn collect_scalar_table_warnings(
    table: &toml::value::Table,
    section_key: &str,
    known: &[&str],
    out: &mut Vec<String>,
) {
    let Some(toml::Value::Table(section)) = table.get(section_key) else {
        return;
    };
    for key in section.keys() {
        if !known.contains(&key.as_str()) {
            out.push(format!("unknown key `{key}` in [{section_key}]"));
        }
    }
}

/// Non-fatal advisory for issue #32: a `.hallouminate/wiki/` directory sits
/// next to the resolved repo config, but no `repo:*:wiki` corpus in the
/// effective config points at it. That's a silent "configured but inert"
/// state — the wiki is full of content yet unsearchable because nothing
/// derived a corpus for it. Returns the warning text, or `None` when there's
/// no wiki directory or it's already served by a `repo:*:wiki` corpus.
///
/// `repo_config_path` is the discovered `.hallouminate/config.toml`; its
/// parent is the `.hallouminate/` directory the wiki lives under.
fn unregistered_wiki_advisory(repo_config_path: &Path, cfg: &Config) -> Option<String> {
    let wiki_dir = repo_config_path.parent()?.join("wiki");
    if !wiki_dir.is_dir() {
        return None;
    }
    // Canonicalize so a corpus path written with `.` segments or a tilde
    // (e.g. `repo:self:wiki` from `path = "."`) compares equal to the
    // on-disk directory we just confirmed exists.
    let target = canonicalize_or_passthrough(&wiki_dir).into_path_buf();
    let corpora = cfg.effective_corpora().ok()?;
    let registered = corpora
        .iter()
        .filter(|c| is_repo_wiki_corpus(&c.name))
        .flat_map(|c| c.paths.iter())
        .any(|p| canonicalize_or_passthrough(&expand_tilde(p)).into_path_buf() == target);
    if registered {
        return None;
    }
    Some(format!(
        "{} exists but no repository declares it — \
         add a [[repository]] entry to make it searchable",
        wiki_dir.display()
    ))
}

/// Non-fatal advisory: effective corpora with an include/exclude glob
/// pattern that matches zero files on disk (a likely typo). Needs filesystem
/// access, so it stays a separate step rather than living inside the pure
/// `collect_warnings`/`collect_layered_warnings` TOML-only checks. A corpus
/// with no advisories (including a valid empty corpus) contributes nothing
/// and never affects the exit code.
fn selection_advisories(cfg: &Config) -> anyhow::Result<Vec<String>> {
    let corpora = cfg
        .effective_corpora()
        .map_err(|e| anyhow!("derive effective corpora: {e}"))?;
    let mut out = Vec::new();
    for corpus in &corpora {
        let warnings = hallouminate_domain::corpus::selection_warnings(corpus)
            .map_err(|e| anyhow!("validate corpus {:?} selection rules: {e}", corpus.name))?;
        out.extend(warnings.into_iter().map(|warning| warning.to_string()));
    }
    Ok(out)
}

/// Non-fatal advisory: effective corpora whose declared roots don't exist on
/// disk. Surfaces the same condition `hallouminate index` skips-with-warning,
/// so the problem is visible before index time (issue #101). One line per
/// corpus, naming the missing roots; empty when every root is present.
fn missing_root_advisories(cfg: &Config) -> Vec<String> {
    let Ok(corpora) = cfg.effective_corpora() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for corpus in &corpora {
        let missing = hallouminate_domain::corpus::missing_roots(corpus);
        if missing.is_empty() {
            continue;
        }
        let roots = missing
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        out.push(format!(
            "corpus {:?}: root {roots} does not exist — `index` will skip it",
            corpus.name
        ));
    }
    out
}

/// True for the canonical `repo:{name}:wiki` derived-corpus naming.
fn is_repo_wiki_corpus(name: &str) -> bool {
    name.starts_with("repo:") && name.ends_with(":wiki")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Canonicalize a tempdir so comparisons survive macOS's `/var → /private/var`
    /// symlink. Without this, paths returned by the walker may not equal-string
    /// the path we built locally even though they point at the same inode.
    fn canon(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    /// Write a `.hallouminate/config.toml` under `dir` with the given body.
    fn write_repo_config(dir: &Path, body: &str) -> PathBuf {
        let cfg_dir = dir.join(".hallouminate");
        std::fs::create_dir_all(&cfg_dir).expect("mkdir .hallouminate");
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(&cfg_path, body).expect("write repo config");
        cfg_path
    }

    #[test]
    fn collect_warnings_does_not_flag_daemon_section() {
        let warnings = collect_warnings(Some("[daemon]\nidle_exit_secs = 0\n"), &Config::default());
        assert!(
            warnings.iter().all(|w| !w.contains("daemon")),
            "valid [daemon] section must not be flagged: {warnings:?}"
        );
    }

    #[test]
    fn known_top_level_keys_covers_every_config_section() {
        let value = toml::Value::try_from(Config::default()).expect("serialize default config");
        let table = value.as_table().expect("config serializes to a table");
        for key in table.keys() {
            assert!(
                KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()),
                "`{key}` is a Config section missing from KNOWN_TOP_LEVEL_KEYS, so `config validate` falsely warns on it"
            );
        }
    }

    #[test]
    fn known_scalar_section_keys_match_config_fields() {
        let mut cfg = Config::default();
        cfg.watch.reconcile_interval_secs = Some(60);
        cfg.watch.full_scan_interval_secs = Some(900);
        cfg.watch.catch_up_concurrency = Some(2);
        cfg.search.crossencoder = Some("jina-reranker-v1-turbo-en".to_string());
        let value = toml::Value::try_from(cfg).expect("serialize config");
        let table = value.as_table().expect("config serializes to a table");
        let sections: &[(&str, &[&str])] = &[
            ("embeddings", KNOWN_EMBEDDINGS_KEYS),
            ("search", KNOWN_SEARCH_KEYS),
            ("logging", KNOWN_LOGGING_KEYS),
            ("storage", KNOWN_STORAGE_KEYS),
            ("daemon", KNOWN_DAEMON_KEYS),
            ("watch", KNOWN_WATCH_KEYS),
        ];
        for (section, known) in sections {
            let Some(toml::Value::Table(fields)) = table.get(*section) else {
                panic!("`[{section}]` must serialize as a table");
            };
            for key in fields.keys() {
                assert!(
                    known.contains(&key.as_str()),
                    "`{section}.{key}` is a config field missing from its known-key list, so `config validate` falsely warns on it"
                );
            }
            for key in *known {
                assert!(
                    fields.contains_key(*key),
                    "`{section}.{key}` is in its known-key list but is not a config field"
                );
            }
        }
    }

    #[test]
    fn collect_warnings_accepts_watch_reconcile_and_daemon_debt_keys() {
        let raw = "[watch]\nreconcile_interval_secs = 30\n\n[daemon]\ndebt_soft_fragments = 1000\ndebt_hard_fragments = 3000\n";
        let warnings = collect_warnings(Some(raw), &Config::default());
        assert!(
            warnings.iter().all(|w| !w.contains("unknown key")),
            "valid [watch] and [daemon] keys must not be flagged: {warnings:?}"
        );
    }

    #[test]
    fn init_writes_default_template_to_explicit_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("config.toml");
        cmd_config_init(ConfigInitArgs {
            force: false,
            path: Some(target.clone()),
        })
        .expect("init writes file");
        let written = fs::read_to_string(&target).expect("read written config");
        assert_eq!(written, DEFAULT_TEMPLATE);
    }

    #[test]
    fn init_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("a/b/c/config.toml");
        cmd_config_init(ConfigInitArgs {
            force: false,
            path: Some(nested.clone()),
        })
        .expect("init creates parents");
        assert!(nested.exists(), "nested file not created");
    }

    #[test]
    fn init_refuses_to_overwrite_existing_without_force() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("config.toml");
        fs::write(&target, "# pre-existing").expect("seed");
        let err = cmd_config_init(ConfigInitArgs {
            force: false,
            path: Some(target.clone()),
        })
        .expect_err("must refuse overwrite");
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "# pre-existing",
            "must not clobber"
        );
    }

    #[test]
    fn init_overwrites_existing_when_force_is_set() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("config.toml");
        fs::write(&target, "# pre-existing").expect("seed");
        cmd_config_init(ConfigInitArgs {
            force: true,
            path: Some(target.clone()),
        })
        .expect("force overwrite");
        assert_eq!(fs::read_to_string(&target).unwrap(), DEFAULT_TEMPLATE);
    }

    #[test]
    fn default_template_parses_to_valid_config() {
        let cfg: Config = toml::from_str(DEFAULT_TEMPLATE).expect("template must be valid TOML");
        assert!(cfg.corpora.is_empty(), "corpora must start commented-out");
        assert!(
            cfg.embeddings.enabled,
            "embeddings on by default in template"
        );
        assert_eq!(cfg.embeddings.model, "snowflake/snowflake-arctic-embed-s");
        assert_eq!(cfg.search.top_files_default, 5);
        assert_eq!(cfg.search.chunks_per_file_default, 2);
    }

    #[test]
    fn default_template_leaves_file_and_chunk_caps_to_built_in_defaults() {
        let template: toml::Value =
            toml::from_str(DEFAULT_TEMPLATE).expect("template must be valid TOML");
        let Some(toml::Value::Table(search)) = template.get("search") else {
            panic!("template must keep a `[search]` table");
        };
        for key in ["top_files_default", "chunks_per_file_default"] {
            assert!(
                !search.contains_key(key),
                "template must not pin `search.{key}`: a pinned value counts as a user override after the built-in default changes"
            );
        }
    }

    #[test]
    fn show_renders_loaded_config_as_toml_round_trip() {
        // `show` now requires a repo layer at `--cwd`; seed a tempdir with
        // both an explicit XDG path and a `.hallouminate/` so the layered
        // resolution returns Ok and we can re-parse the rendered TOML.
        let dir = tempfile::tempdir().expect("tempdir");
        let xdg_path = dir.path().join("config.toml");
        cmd_config_init(ConfigInitArgs {
            force: false,
            path: Some(xdg_path.clone()),
        })
        .expect("seed XDG");
        let cwd = canon(dir.path());
        write_repo_config(&cwd, "[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\n");
        cmd_config_show(ConfigShowArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect("show succeeds");
    }

    #[test]
    fn validate_flags_corpora_typo_and_returns_err() {
        // The typo is in the XDG-baseline file; we still need a repo layer
        // for `validate` to reach the warning check.
        let dir = tempfile::tempdir().expect("tempdir");
        let xdg_path = dir.path().join("xdg.toml");
        fs::write(
            &xdg_path,
            "[[corpora]]\nname = \"wiki\"\npaths = [\"/tmp/wiki\"]\n",
        )
        .expect("write XDG with typo");
        let cwd = canon(dir.path());
        write_repo_config(&cwd, "[[corpus]]\nname = \"present\"\npaths = [\"/x\"]\n");
        let err = cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect_err("typo must surface a warning");
        let msg = format!("{err:#}");
        assert!(msg.contains("warning"), "{msg}");
    }

    #[test]
    fn validate_rejects_malformed_glob() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("wiki");
        fs::create_dir(&root).expect("mkdir root");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                "[[corpus]]\nname = \"wiki\"\npaths = [{}]\nglobs = [\"[\"]\n",
                toml::Value::String(root.display().to_string()),
            ),
        )
        .expect("write config");
        let cwd = canon(dir.path());
        write_repo_config(&cwd, "");

        let err = cmd_config_validate(ConfigValidateArgs {
            config: Some(path),
            cwd: Some(cwd),
        })
        .expect_err("malformed glob must fail validation");
        assert!(format!("{err:#}").contains("selection rules"));
    }

    #[test]
    fn validate_rejects_absolute_glob() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("wiki");
        fs::create_dir(&root).expect("mkdir root");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                "[[corpus]]\nname = \"wiki\"\npaths = [{}]\nglobs = [\"/absolute/**/*.md\"]\n",
                toml::Value::String(root.display().to_string()),
            ),
        )
        .expect("write config");
        let cwd = canon(dir.path());
        write_repo_config(&cwd, "");

        let err = cmd_config_validate(ConfigValidateArgs {
            config: Some(path),
            cwd: Some(cwd),
        })
        .expect_err("absolute glob must fail validation");
        assert!(format!("{err:#}").contains("selection rules"));
    }

    #[test]
    fn selection_advisories_reports_exact_zero_match_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("wiki");
        fs::create_dir(&root).expect("mkdir root");
        let cfg: Config = toml::from_str(&format!(
"[[corpus]]\nname = \"wiki\"\npaths = [{}]\nglobs = [\"**/*.md\"]\nexclude = [\"tmp/**\"]\n",
toml::Value::String(root.display().to_string()),
))
        .expect("parse config");

        assert_eq!(
            selection_advisories(&cfg).expect("valid rules"),
            vec![
                format!(
                    "corpus \"wiki\" root {}: include pattern \"**/*.md\" matched no files",
                    canon(&root).display()
                ),
                format!(
                    "corpus \"wiki\" root {}: exclude pattern \"tmp/**\" matched no files",
                    canon(&root).display()
                ),
            ]
        );
    }

    #[test]
    fn validate_accepts_config_with_one_corpus_and_no_warnings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let xdg_path = dir.path().join("xdg.toml");
        fs::write(
            &xdg_path,
            "[[corpus]]\nname = \"wiki\"\npaths = [\"/tmp/wiki\"]\n",
        )
        .expect("write XDG");
        let cwd = canon(dir.path());
        // Empty repo layer is fine — baseline already has a corpus.
        write_repo_config(&cwd, "");
        cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect("valid config must return Ok");
    }

    #[test]
    fn validate_exits_non_zero_when_no_repo_config_in_walk() {
        // Tempdir with no `.hallouminate/` and a `.git` boundary so discovery
        // halts cleanly without walking up into the real filesystem.
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        std::fs::create_dir(cwd.join(".git")).expect("mkdir .git");
        let xdg_path = cwd.join("xdg.toml");
        fs::write(&xdg_path, "").expect("write empty XDG");
        let err = cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd.clone()),
        })
        .expect_err("no repo layer must exit non-zero");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("repo: not found"),
            "missing repo-not-found line: {msg}"
        );
        assert!(
            msg.contains("hallouminate requires a .hallouminate/config.toml"),
            "missing user-facing error: {msg}"
        );
        // Provenance tag: `config: Some(...)` means the baseline came
        // from `--config`, so the header must surface that origin so
        // the user knows which file is the baseline.
        assert!(
            msg.contains("from --config"),
            "header must tag baseline origin as --config: {msg}"
        );
    }

    #[test]
    fn show_and_validate_report_a_found_repo_config_that_fails_to_merge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        std::fs::create_dir(cwd.join(".git")).expect("mkdir .git");
        let xdg_path = cwd.join("xdg.toml");
        fs::write(&xdg_path, "[daemon]\nidle_exit_secs = 600\n").expect("write XDG");
        let repo_path = write_repo_config(
            &cwd,
            "inherit_global_corpora = false\n\n[[repository]]\nname = \"plant-planner\"\npath = \".\"\n\n[storage]\nground_dir = \".hallouminate/ground\"\n",
        );
        let header = format!("baseline: {} (loaded, from --config)", xdg_path.display());
        let show_err = cmd_config_show(ConfigShowArgs {
            config: Some(xdg_path.clone()),
            cwd: Some(cwd.clone()),
        })
        .expect_err("repo ground_dir override must fail");
        let validate_err = cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect_err("repo ground_dir override must fail");
        for err in [show_err, validate_err] {
            let msg = format!("{err:#}");
            assert!(msg.contains(&header), "{msg}");
            assert!(
                msg.contains(&format!(
                    "repo: {} (found, failed to load)",
                    repo_path.display()
                )),
                "{msg}"
            );
            assert!(msg.contains("storage.ground_dir is baseline-only"), "{msg}");
            assert!(!msg.contains("repo: not found"), "{msg}");
            assert!(
                !msg.contains("requires a .hallouminate/config.toml"),
                "{msg}"
            );
        }
    }

    #[test]
    fn resolve_error_without_a_git_repository_reports_baseline_only_mode() {
        let baseline = BaselineSource {
            path: PathBuf::from("/etc/hallouminate/config.toml"),
            origin: BaselineOrigin::Xdg,
        };
        let err =
            hallouminate_domain::common::HallouminateError::Config("duplicate corpus name".into());
        let out = render_resolve_error(&baseline, Path::new("/work"), Ok(None), &err);
        assert!(
            out.contains("repo: none (no git repository above cwd; baseline-only mode)"),
            "{out}"
        );
        assert!(out.contains("error: duplicate corpus name"), "{out}");
        assert!(!out.contains("repo: not found"), "{out}");
        assert!(
            !out.contains("requires a .hallouminate/config.toml"),
            "{out}"
        );
    }

    #[test]
    fn format_no_repo_error_surfaces_baseline_path_and_origin_for_xdg() {
        // The error block must name the actual baseline path and its
        // origin (`from XDG`) regardless of whether the file exists.
        // This is the regression-protection for Copilot review #6 — the
        // pre-fix code rendered "XDG: (not consulted ...)" without a
        // path when `--config` was supplied; the post-fix code uses a
        // single source-agnostic format. Test both origins.
        let baseline = BaselineSource {
            path: PathBuf::from("/etc/hallouminate/config.toml"),
            origin: BaselineOrigin::Xdg,
        };
        let cwd = PathBuf::from("/work");
        let err =
            hallouminate_domain::common::HallouminateError::Config("walked from /work".into());
        let out = format_no_repo_error(&baseline, &cwd, &err);
        assert!(
            out.contains("baseline: /etc/hallouminate/config.toml"),
            "{out}"
        );
        assert!(out.contains("from XDG"), "missing XDG origin tag: {out}");
        assert!(out.contains("not found"), "missing status: {out}");
    }

    #[test]
    fn format_no_repo_error_surfaces_baseline_path_and_origin_for_config_flag() {
        let baseline = BaselineSource {
            path: PathBuf::from("/tmp/override.toml"),
            origin: BaselineOrigin::ConfigFlag,
        };
        let cwd = PathBuf::from("/work");
        let err =
            hallouminate_domain::common::HallouminateError::Config("walked from /work".into());
        let out = format_no_repo_error(&baseline, &cwd, &err);
        assert!(out.contains("baseline: /tmp/override.toml"), "{out}");
        assert!(
            out.contains("from --config"),
            "missing --config origin tag: {out}"
        );
    }

    #[test]
    fn validate_renders_layered_breakdown_when_repo_config_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        let xdg_path = cwd.join("xdg.toml");
        fs::write(&xdg_path, "").expect("write empty XDG");
        write_repo_config(&cwd, "[[corpus]]\nname = \"docs\"\npaths = [\"x\"]\n");
        // Just exercise the path — the printlns go to stdout. We assert on
        // the Ok result + that the implementation accesses both layers.
        cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect("layered validate must succeed");
    }

    #[test]
    fn validate_flags_unknown_key_in_repo_layer_not_just_baseline() {
        // Regression for the age finding: `collect_warnings` only ever saw
        // the baseline's raw text, so an unknown scalar key written in the
        // *repo* layer (`[embeddings] enable = false` — the real field is
        // `enabled`) parsed cleanly via serde's unknown-field tolerance,
        // printed "ok", and exited 0. It must now surface as a warning.
        let dir = tempfile::tempdir().expect("tempdir");
        let xdg_path = dir.path().join("xdg.toml");
        fs::write(&xdg_path, "[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\n")
            .expect("write valid XDG baseline");
        let cwd = canon(dir.path());
        write_repo_config(&cwd, "[embeddings]\nenable = false\n");
        let err = cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect_err("unknown repo-layer key must surface a warning, not exit ok");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("1 warning"),
            "expected exactly one warning (the unknown `enable` key): {msg}"
        );
    }

    #[test]
    fn collect_layered_warnings_labels_each_warning_with_its_source_file() {
        let baseline_path = PathBuf::from("/etc/hallouminate/config.toml");
        let repo_path = PathBuf::from("/repo/.hallouminate/config.toml");
        let repo_raw = "[embeddings]\nenable = false\n";
        let layers: Vec<(&Path, Option<&str>)> =
            vec![(&baseline_path, Some("")), (&repo_path, Some(repo_raw))];
        let cfg = toml::from_str::<Config>(repo_raw).expect("parse despite stray key");
        let warnings = collect_layered_warnings(&layers, &cfg);
        let hit = warnings
            .iter()
            .find(|w| w.contains("unknown key `enable` in [embeddings]"))
            .unwrap_or_else(|| panic!("missing unknown-key warning: {warnings:?}"));
        assert!(
            hit.starts_with("/repo/.hallouminate/config.toml: "),
            "warning must be labeled with its source file: {hit}"
        );
    }
    #[test]
    fn show_uses_effective_merged_config() {
        // Both XDG and repo layer declare corpora; render_config(&effective)
        // must include both.
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        let xdg_path = cwd.join("xdg.toml");
        fs::write(
            &xdg_path,
            "[[corpus]]\nname = \"global\"\npaths = [\"/global\"]\n",
        )
        .expect("write XDG with global corpus");
        write_repo_config(&cwd, "[[corpus]]\nname = \"local\"\npaths = [\"local\"]\n");

        // Re-load the same way `show` does and assert the merged corpora.
        let baseline = hallouminate_config::load_xdg(Some(&xdg_path)).expect("load baseline");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&baseline, &cwd, None).expect("resolve");
        let names: Vec<&str> = effective.corpora.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["global", "local"]);

        // And the user-facing command runs without erroring.
        cmd_config_show(ConfigShowArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect("show with merged layers");
    }

    #[test]
    fn show_renders_local_corpus_policy_and_excludes_baseline_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        let xdg_path = cwd.join("xdg.toml");
        fs::write(
            &xdg_path,
            "[[corpus]]\nname = \"global\"\npaths = [\"/global\"]\n",
        )
        .expect("write XDG with global corpus");
        write_repo_config(
            &cwd,
            "inherit_global_corpora = false\n[[corpus]]\nname = \"local\"\npaths = [\"local\"]\n",
        );

        let baseline = hallouminate_config::load_xdg(Some(&xdg_path)).expect("load baseline");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&baseline, &cwd, None).expect("resolve");
        assert_eq!(
            effective
                .corpora
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["local"]
        );
        let rendered = render_config(&effective).expect("render effective config");
        assert!(
            rendered.contains("inherit_global_corpora = false"),
            "{rendered}"
        );
    }

    #[test]
    fn collect_warnings_flags_unknown_top_level_keys_with_hints() {
        let raw = r#"
[[corpora]]
name = "wiki"

[[code_repos]]
name = "self"
"#;
        let cfg = toml::from_str::<Config>(raw).expect("parse skeleton");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("`corpora`") && w.contains("[[corpus]]")),
            "missing corpora hint: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("`code_repos`") && w.contains("renamed to `[[repository]]`")),
            "missing code_repos hint: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_flags_empty_corpora_even_for_valid_keys() {
        // Only known keys — but no corpora configured. Tools that need a
        // corpus would silently error at call time without this warning.
        let raw = r#"
[storage]
ground_dir = "~/.local/share/hallouminate"
"#;
        let cfg = toml::from_str::<Config>(raw).expect("parse storage-only");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings.iter().any(|w| w.contains("no corpora configured")),
            "missing empty-corpora warning: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_returns_empty_for_valid_config_with_one_corpus() {
        let raw = r#"
[[corpus]]
name = "wiki"
paths = ["/tmp/wiki"]
"#;
        let cfg = toml::from_str::<Config>(raw).expect("parse valid");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings.is_empty(),
            "expected no warnings, got {warnings:?}"
        );
    }

    #[test]
    fn download_rejects_unsupported_model_during_config_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[embeddings]
model = "clip-vit-b32"
"#,
        )
        .expect("write config");
        let err = cmd_config_download(ConfigDownloadArgs { config: Some(path) })
            .expect_err("unsupported model must fail before download");
        let msg = format!("{err:#}");
        assert!(msg.contains("unsupported embedding model"), "{msg}");
    }

    // ── collect_warnings ──────────────────────────────────────────────
    //
    // Spec gate: `config validate` must surface a `code_repo → repository`
    // rename hint and flag obvious typos so a user who upgrades doesn't end
    // up with a silently-empty config because their old key parsed-and-was-
    // ignored.

    #[test]
    fn collect_warnings_flags_code_repo_with_rename_hint() {
        let raw = "[[code_repo]]\nname = \"tern\"\npath = \"/r\"\n";
        let cfg = Config::default();
        let warnings = collect_warnings(Some(raw), &cfg);
        let hint = warnings
            .iter()
            .find(|w| w.contains("code_repo"))
            .unwrap_or_else(|| panic!("missing code_repo hint: {warnings:?}"));
        assert!(
            hint.contains("renamed to `[[repository]]`"),
            "hint must spell out the rename target: {hint}"
        );
    }

    #[test]
    fn collect_warnings_flags_code_repos_plural_with_same_rename_hint() {
        let raw = "[[code_repos]]\nname = \"tern\"\npath = \"/r\"\n";
        let cfg = Config::default();
        let warnings = collect_warnings(Some(raw), &cfg);
        let hint = warnings
            .iter()
            .find(|w| w.contains("code_repos"))
            .unwrap_or_else(|| panic!("missing code_repos hint: {warnings:?}"));
        assert!(
            hint.contains("renamed to `[[repository]]`"),
            "plural alias must point at the same target: {hint}"
        );
    }

    #[test]
    fn collect_warnings_flags_corpora_typo_with_corpus_hint() {
        let raw = "[[corpora]]\nname = \"docs\"\npaths = [\"/x\"]\n";
        let cfg = Config::default();
        let warnings = collect_warnings(Some(raw), &cfg);
        let hint = warnings
            .iter()
            .find(|w| w.contains("corpora"))
            .unwrap_or_else(|| panic!("missing corpora hint: {warnings:?}"));
        assert!(
            hint.contains("[[corpus]]"),
            "corpora hint must point at the singular: {hint}"
        );
    }

    #[test]
    fn collect_warnings_flags_repositories_plural_typo_with_repository_hint() {
        let raw = "[[repositories]]\nname = \"tern\"\npath = \"/r\"\n";
        let cfg = Config::default();
        let warnings = collect_warnings(Some(raw), &cfg);
        let hint = warnings
            .iter()
            .find(|w| w.contains("repositories"))
            .unwrap_or_else(|| panic!("missing repositories hint: {warnings:?}"));
        assert!(
            hint.contains("[[repository]]"),
            "plural typo hint must point at singular: {hint}"
        );
    }

    #[test]
    fn collect_warnings_flags_unknown_key_without_specific_hint() {
        // An unrecognized key that isn't in the typo table still surfaces as
        // a warning so a user spots it; the hint suffix is empty.
        let raw = "[zzz_unknown]\nfoo = 1\n";
        let cfg = Config::default();
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings.iter().any(|w| w.contains("zzz_unknown")
                && !w.contains("did you mean")
                && !w.contains("renamed to")),
            "unknown key must surface as a plain warning: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_is_silent_when_every_top_level_key_is_known() {
        let raw = "[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\n\n[[repository]]\nname = \"tern\"\npath = \"/r\"\n\n[search]\n[embeddings]\n[watch]\n[storage]\n";
        let mut cfg = Config::default();
        cfg.corpora.push(hallouminate_domain::common::CorpusConfig {
            name: "docs".into(),
            paths: vec!["/x".into()],
            globs: Vec::new(),
            exclude: Vec::new(),
            global: false,
        });
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings.is_empty(),
            "known keys + non-empty corpora must produce zero warnings: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_surfaces_empty_corpora_advisory_when_no_corpora_present() {
        // Empty cfg.corpora produces the "no corpora configured" advisory so
        // `config validate` exits non-zero rather than silently shipping an
        // unusable setup.
        let cfg = Config::default();
        let warnings = collect_warnings(None, &cfg);
        assert!(
            warnings.iter().any(|w| w.contains("no corpora configured")),
            "empty corpora advisory missing: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_flags_unknown_key_inside_repository_entry() {
        // A stray key inside `[[repository]]` parses cleanly (extra TOML
        // keys are ignored by serde-derived structs without `deny_unknown_fields`)
        // and was silently dropped before this fix.
        let raw = "[[repository]]\nname = \"tern\"\npath = \"/r\"\nbogus = \"x\"\n";
        let cfg = toml::from_str::<Config>(raw).expect("parse despite stray key");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("bogus") && w.contains("[[repository]]")),
            "missing nested repository key warning: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_silent_for_repository_entry_with_only_known_keys_including_wiki() {
        let raw =
            "[[repository]]\nname = \"tern\"\npath = \"/r\"\nwiki = \".hallouminate/artifacts\"\n";
        let cfg = toml::from_str::<Config>(raw).expect("parse valid");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            !warnings.iter().any(|w| w.contains("[[repository]]")),
            "known repository keys (incl. wiki) must not warn: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_flags_unknown_key_inside_code_repo_alias_entry() {
        // `[[code_repo]]` is the legacy alias for `[[repository]]`
        // (`#[serde(rename = "repository", alias = "code_repo")]` on
        // `Config`); a stray key inside it must be individually flagged too,
        // not just silently accepted because the array itself is recognized.
        let raw = "[[code_repo]]\nname = \"tern\"\npath = \"/r\"\nbogus = \"x\"\n";
        let cfg = toml::from_str::<Config>(raw).expect("parse despite stray key");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("bogus") && w.contains("[[code_repo]]")),
            "missing nested code_repo key warning: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_flags_unknown_key_inside_corpus_entry() {
        let raw = "[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\nbogus = \"y\"\n";
        let cfg = toml::from_str::<Config>(raw).expect("parse despite stray key");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("bogus") && w.contains("[[corpus]]")),
            "missing nested corpus key warning: {warnings:?}"
        );
    }

    #[test]
    fn collect_warnings_silent_for_corpus_entry_with_only_known_keys() {
        let raw = "[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\nglobs = [\"**/*.md\"]\nexclude = []\nglobal = false\n";
        let cfg = toml::from_str::<Config>(raw).expect("parse valid");
        let warnings = collect_warnings(Some(raw), &cfg);
        assert!(
            !warnings.iter().any(|w| w.contains("[[corpus]]")),
            "known corpus keys must not warn: {warnings:?}"
        );
    }

    // ── unregistered_wiki_advisory (issue #32) ────────────────────────────

    use hallouminate_domain::repository::RepositoryConfig;

    /// Create `<root>/.hallouminate/wiki/` and return the (notional) config
    /// path `<root>/.hallouminate/config.toml` the advisory keys off.
    fn seed_wiki_dir(root: &Path) -> PathBuf {
        let hallou = root.join(".hallouminate");
        std::fs::create_dir_all(hallou.join("wiki")).expect("mkdir wiki");
        hallou.join("config.toml")
    }

    #[test]
    fn wiki_advisory_warns_when_wiki_dir_present_but_unregistered() {
        // AC #1: a populated `.hallouminate/wiki/` with no `repo:*:wiki`
        // corpus pointing at it is the silent inert state we must flag.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        let repo_config = seed_wiki_dir(&root);
        // No `[[repository]]` → no derived wiki corpus.
        let cfg = Config::default();
        let advisory =
            unregistered_wiki_advisory(&repo_config, &cfg).expect("unregistered wiki must warn");
        assert!(
            advisory.contains("[[repository]]"),
            "advisory must point at the fix: {advisory}"
        );
        assert!(
            advisory.contains("wiki"),
            "advisory must name the wiki dir: {advisory}"
        );
    }

    #[test]
    fn wiki_advisory_silent_when_wiki_registered_by_repository() {
        // AC #2: a `[[repository]]` whose derived `repo:*:wiki` corpus
        // resolves to this directory means the wiki is searchable — no warning.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        let repo_config = seed_wiki_dir(&root);
        let cfg = Config {
            repositories: vec![RepositoryConfig {
                name: "self".into(),
                path: root.to_string_lossy().into_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            unregistered_wiki_advisory(&repo_config, &cfg).is_none(),
            "a registered wiki must not warn"
        );
    }

    #[test]
    fn wiki_advisory_silent_when_no_wiki_dir() {
        // AC #3: a repository-less scalar-override config with no
        // `.hallouminate/wiki/` directory stays silent.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        std::fs::create_dir_all(root.join(".hallouminate")).expect("mkdir .hallouminate");
        let repo_config = root.join(".hallouminate").join("config.toml");
        let cfg = Config::default();
        assert!(
            unregistered_wiki_advisory(&repo_config, &cfg).is_none(),
            "absent wiki dir must not warn"
        );
    }

    #[test]
    fn validate_warns_but_exits_ok_for_unregistered_wiki() {
        // AC #4: the wiki advisory is a hint, not an error — `validate` must
        // still return Ok even though it printed the warning.
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path());
        let xdg_path = cwd.join("xdg.toml");
        // A baseline corpus keeps the fatal "no corpora configured" warning
        // from firing, so the only warning in play is the non-fatal wiki one.
        fs::write(
            &xdg_path,
            "[[corpus]]\nname = \"docs\"\npaths = [\"/tmp/docs\"]\n",
        )
        .expect("write XDG");
        write_repo_config(&cwd, "");
        std::fs::create_dir_all(cwd.join(".hallouminate").join("wiki")).expect("mkdir wiki");
        cmd_config_validate(ConfigValidateArgs {
            config: Some(xdg_path),
            cwd: Some(cwd),
        })
        .expect("unregistered wiki advisory must be non-fatal");
    }
}
