pub mod channel;
#[cfg(test)]
mod release_marker;
pub mod xdg;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use hallouminate_domain::common::{
    CorpusConfig, HallouminateError, Result, canonical_following_leaf, expand_tilde,
};
use hallouminate_domain::discovery::{DEFAULT_MAX_DEPTH, IgnoreRules, discover_wiki_roots};
use hallouminate_domain::embeddings::{DEFAULT_EMBED_MODEL, canonical_model_name};
use hallouminate_domain::repository::{
    RepositoryConfig, effective_corpora, repository_for_discovered_wiki,
    union_discovered_repositories, wiki_directory,
};

const DEFAULT_TOP_FILES: usize = 5;
const DEFAULT_CHUNKS_PER_FILE: usize = 2;
// Candidate pool retrieved per signal before fusion. 50 is a fixed count, so
// it is a large share of a small corpus and a small share of a large one —
// which is why it is configurable per corpus rather than hardcoded.
const DEFAULT_LIMIT: usize = 50;
const DEFAULT_DEBOUNCE_MS: u64 = 500;
const DEFAULT_FAILURE_REMINDER_SECS: u64 = 60;
const DEFAULT_RECONCILE_INTERVAL_SECS: u64 = 60;
const DEFAULT_FULL_SCAN_INTERVAL_SECS: u64 = 15 * 60;
const DEFAULT_MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_MAX_LOG_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_OPERATIONS_MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_EMBED_CACHE: &str = "~/.cache/hallouminate/fastembed";
// #139: crossencoder rerank timeout, configurable via `[search].rerank_timeout_ms`.
// 2s covers the measured ~1.25s median rerank for the default N=50 candidate
// pool — see `domain::search::crossencoder` for the latency rationale.
const DEFAULT_RERANK_TIMEOUT_MS: u64 = 2_000;
/// Longest a cold-start `ground` waits for a registration catch-up before it
/// answers from the lexical fallback. Capped so a typo cannot park a request.
const DEFAULT_COLD_WAIT_MS: u64 = 10_000;
const MAX_COLD_WAIT_MS: u64 = 60_000;
/// Registration catch-up passes the daemon runs at once.
const DEFAULT_CATCH_UP_CONCURRENCY: usize = 4;
const MAX_CATCH_UP_CONCURRENCY: usize = 16;

/// Search and ranking defaults applied when a query does not override them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchConfig {
    /// Number of files returned per query by default (default `5`).
    #[serde(default = "default_top_files")]
    pub top_files_default: usize,
    /// Number of chunks shown per file by default (default `2`).
    #[serde(default = "default_chunks_per_file")]
    pub chunks_per_file_default: usize,
    /// Candidate pool size retrieved per signal before fusion, used when a
    /// query does not set its own limit (default `50`).
    #[serde(default = "default_limit")]
    pub limit_default: usize,
    /// Crossencoder model identifier (e.g. `"jina-reranker-v1-turbo-en"`).
    /// `None` (the default) disables the rerank step entirely; the
    /// four-signal (FTS+vector+ripgrep+contains) fusion result is returned as-is. Names map to
    /// `domain::search::crossencoder::canonical_crossencoder_model`.
    #[serde(default)]
    pub crossencoder: Option<String>,
    /// Milliseconds to wait for the crossencoder rerank before falling back
    /// to fusion order (default `2000`, i.e. 2s). See #139 and
    /// `domain::ground::orchestrate::rerank_with_timeout`.
    #[serde(default = "default_rerank_timeout_ms")]
    pub rerank_timeout_ms: u64,
    /// Milliseconds a `ground` call waits for a cold registration's catch-up
    /// before it answers from the lexical fallback (default `10000`).
    /// Values above `60000` are rejected. `0` means never wait.
    ///
    /// Layers like the other `search.*` keys: a repository layer may
    /// set it over a default baseline; two different non-default values
    /// conflict.
    #[serde(default = "default_cold_wait_ms")]
    pub cold_wait_ms: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            top_files_default: DEFAULT_TOP_FILES,
            chunks_per_file_default: DEFAULT_CHUNKS_PER_FILE,
            limit_default: DEFAULT_LIMIT,
            crossencoder: None,
            rerank_timeout_ms: DEFAULT_RERANK_TIMEOUT_MS,
            cold_wait_ms: DEFAULT_COLD_WAIT_MS,
        }
    }
}

/// Dense-embedding settings: which model to load, whether to load one at all,
/// and where to cache it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingsConfig {
    /// Switch for dense embeddings. On by default: hallouminate downloads the
    /// embedding model on first use and fuses the dense (vector) signal into
    /// retrieval. Set `false` to run a lexical-only path (FTS + ripgrep +
    /// rerank) that loads no embedding model — only the tokenizer needed for
    /// chunking.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Embedding model identifier (default Snowflake Arctic-S). Legacy aliases
    /// are normalized to a canonical name at load time; unknown names are
    /// rejected before any download.
    #[serde(default = "default_model")]
    pub model: String,
    /// Select the fastembed `*Q` quantized variant of `model` when one
    /// exists. Errors at load time for models with no quantized ONNX
    /// (multilingual-e5-small).
    #[serde(default)]
    pub quantized: bool,
    /// Directory where fastembed caches downloaded model files
    /// (default `~/.cache/hallouminate/fastembed`). Release and dev builds
    /// share it: model files are immutable downloads with no store schema.
    #[serde(default = "default_embed_cache")]
    pub cache_dir: String,
    /// Deprecated — does nothing. Session eviction was removed (ADR-001):
    /// dropping the ORT session never released its `BFCArena` memory. Setting
    /// this only emits a deprecation warning at daemon start. Use
    /// `[daemon].idle_exit_secs` instead.
    #[serde(default = "default_idle_evict_secs")]
    pub idle_evict_secs: u64,
}

impl Default for EmbeddingsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: DEFAULT_EMBED_MODEL.into(),
            quantized: false,
            cache_dir: DEFAULT_EMBED_CACHE.into(),
            idle_evict_secs: default_idle_evict_secs(),
        }
    }
}

/// Process-wide file logging limits loaded from the XDG baseline config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// Write and rotation limit for one log file (default 10 MiB). The writer
    /// rotates before an append would pass it. Pruning removes oversized
    /// archives of families it can claim; it does not remove a file at an
    /// active path only because of its size.
    #[serde(default = "default_max_log_file_bytes")]
    pub max_file_bytes: u64,
    /// Target for the bytes retained across all hallouminate log files in the
    /// state directory (default 100 MiB).
    ///
    /// This is a soft bound. Pruning reserves room for one active file and
    /// never deletes files of a live process, so the directory can reach
    /// `max_total_bytes` plus `max_file_bytes` for each live process.
    #[serde(default = "default_max_log_total_bytes")]
    pub max_total_bytes: u64,
    /// Append rows to the operations log (default `true`).
    #[serde(default = "default_operations")]
    pub operations: bool,
    /// Maximum bytes retained across all operations log segments (default 50 MiB).
    #[serde(default = "default_operations_max_total_bytes")]
    pub operations_max_total_bytes: u64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_LOG_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_LOG_TOTAL_BYTES,
            operations: default_operations(),
            operations_max_total_bytes: DEFAULT_OPERATIONS_MAX_TOTAL_BYTES,
        }
    }
}

/// File-watcher settings for incremental re-indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchConfig {
    /// Milliseconds to wait after the last filesystem event before re-indexing,
    /// coalescing bursts of changes (default `500`).
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    /// Seconds before an identical reindex failure is logged again (default `60`).
    /// `0` disables suppression.
    #[serde(default = "default_failure_reminder_secs")]
    pub failure_reminder_secs: u64,
    /// Seconds between checks of the watcher's own state (default `60`):
    /// repository configs that changed, watches to install again, roots that
    /// disappeared, and scans to retry. A root whose events may be incomplete
    /// is scanned here too. Must be positive; `0` is rejected.
    ///
    /// Belongs to daemon startup configuration (the XDG baseline layer)
    /// only. A repository layer may restate the active startup value but
    /// cannot override it: an omitted key inherits the startup value, an
    /// equal value is a no-op, and an unequal value is a configuration
    /// error naming both source paths.
    #[serde(default)]
    pub reconcile_interval_secs: Option<u64>,
    /// Seconds between full scans of a root for which no event asked for one
    /// (default `900`). A change that the operating system never reported
    /// stays unseen for up to this long. The daemon looks for due scans every
    /// `reconcile_interval_secs`. Must be positive; `0` is rejected.
    ///
    /// Belongs to daemon startup configuration (the XDG baseline layer)
    /// only, with the same inherit, no-op, and conflict rules as
    /// `reconcile_interval_secs`.
    #[serde(default)]
    pub full_scan_interval_secs: Option<u64>,
    /// Registration catch-up passes the daemon runs at once (default `4`).
    /// Must be at least `1`; `0` is rejected.
    ///
    /// Belongs to daemon startup configuration (the XDG baseline layer)
    /// only, with the same inherit, no-op, and conflict rules as
    /// `reconcile_interval_secs`, because the limit is daemon-wide.
    #[serde(default)]
    pub catch_up_concurrency: Option<usize>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            failure_reminder_secs: DEFAULT_FAILURE_REMINDER_SECS,
            reconcile_interval_secs: None,
            full_scan_interval_secs: None,
            catch_up_concurrency: None,
        }
    }
}

impl WatchConfig {
    /// Resolved value after baseline-only merge; `None` on the raw layer
    /// means "inherit", falling back to the default of `60` when unset.
    pub fn effective_reconcile_interval_secs(&self) -> u64 {
        self.reconcile_interval_secs
            .unwrap_or(DEFAULT_RECONCILE_INTERVAL_SECS)
    }

    /// Resolved value after baseline-only merge; `None` on the raw layer
    /// means "inherit", falling back to the default of `900` when unset.
    pub fn effective_full_scan_interval_secs(&self) -> u64 {
        self.full_scan_interval_secs
            .unwrap_or(DEFAULT_FULL_SCAN_INTERVAL_SECS)
    }

    /// Resolved value after baseline-only merge; `None` on the raw layer
    /// means "inherit", falling back to the default of `4` when unset.
    pub fn effective_catch_up_concurrency(&self) -> usize {
        self.catch_up_concurrency
            .unwrap_or(DEFAULT_CATCH_UP_CONCURRENCY)
    }
}

/// Daemon-wide runtime settings, orthogonal to any single concern (search,
/// embeddings, storage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// Seconds without inference-bearing work (and zero active connections)
    /// before the daemon exits cleanly so the OS reclaims all memory. Successful
    /// `ground`, `index`, and `add_markdown` calls restart the window;
    /// dispatch errors, watcher no-ops, delete-only work, and catch-up passes
    /// with zero `ApplyStats::embeddings_inserted` keep it. Crossencoder
    /// acquisition and guard drops stamp the clock independently, including
    /// after a timed-out rerank. The next CLI or MCP use transparently respawns
    /// it (~4 s cold start). `0` disables idle-exit — the daemon lives until
    /// stopped. Default: `900` (15 min).
    #[serde(default = "default_idle_exit_secs")]
    pub idle_exit_secs: u64,
    /// Seconds between automatic LanceDB maintenance passes (compaction +
    /// version prune). `0` disables automatic maintenance — matches
    /// `idle_exit_secs`'s convention. Default: `1800` (30 min).
    #[serde(default = "default_maintenance_interval_secs")]
    pub maintenance_interval_secs: u64,
    /// Max continuous maintenance deferral before a due tick is forced,
    /// regardless of Active/IoPressure gating. Default: `3600` (1h — one
    /// defer-bound of staleness is tolerable for wiki freshness; the
    /// incident that motivated this deferred 17h).
    #[serde(default = "default_defer_bound_secs")]
    pub defer_bound_secs: u64,
    /// Fragment count entering `DebtLevel::Soft`. Default: `100` (the point
    /// compaction measurably helps).
    #[serde(default = "default_debt_soft_fragments")]
    pub debt_soft_fragments: u64,
    /// Fragment count entering `DebtLevel::Hard`. Default: `500` (well
    /// before the 114.7GiB pile-on regime).
    #[serde(default = "default_debt_hard_fragments")]
    pub debt_hard_fragments: u64,
    /// Count of removable stale versions entering `DebtLevel::Soft`. A stale
    /// version is removable once it outlives the 300 s reader grace, so
    /// maintenance can delete it. Reaching this count also starts maintenance
    /// before its interval. Default: `50` (same shape as fragment debt).
    #[serde(default = "default_debt_soft_stale_versions")]
    pub debt_soft_stale_versions: u64,
    /// Count of removable stale versions entering `DebtLevel::Hard`. Default:
    /// `250` (same shape as fragment debt).
    #[serde(default = "default_debt_hard_stale_versions")]
    pub debt_hard_stale_versions: u64,
    /// Count of all stale versions, removable or not, entering
    /// `DebtLevel::Hard`. Bounds a write storm inside one reader grace, when
    /// maintenance cannot delete anything yet. Default: `2500`.
    #[serde(default = "default_debt_version_ceiling")]
    pub debt_version_ceiling: u64,
    /// Bytes held only by removable stale versions that start maintenance
    /// before its interval. Never slows or blocks a write. Default:
    /// `268435456` (256 MiB). `0` disables the check.
    #[serde(default = "default_debt_soft_stale_bytes")]
    pub debt_soft_stale_bytes: u64,
    /// Bounded wait for a mutation blocked under `DebtLevel::Hard` before it
    /// fails with a retryable error. Default: `30` (a client-visible stall
    /// longer than this should fail fast and retry).
    #[serde(default = "default_hard_block_wait_secs")]
    pub hard_block_wait_secs: u64,
    /// Per-mutation delay applied under `DebtLevel::Soft`. Default: `250`
    /// (slows a write storm enough to curb debt growth while staying small
    /// next to a mutation's own embedding/IO cost -- a cost signal, not a
    /// wall).
    #[serde(default = "default_debt_soft_delay_ms")]
    pub debt_soft_delay_ms: u64,
    /// Seconds a debt reading stays cached before the next mutation
    /// re-reads lance metadata. Default: `5` (bounds `LanceStore::debt`
    /// metadata reads to one per window under a write storm, yet stays
    /// well under `hard_block_wait_secs` so a Hard-blocked mutation
    /// observes maintenance finishing within a few polls). `0` disables
    /// caching.
    #[serde(default = "default_debt_cache_ttl_secs")]
    pub debt_cache_ttl_secs: u64,
    /// Max fragments compacted per paced maintenance slice. Default: `8`
    /// (small enough to release the write guard frequently under PSI).
    #[serde(default = "default_paced_slice_budget")]
    pub paced_slice_budget: u64,
    /// Sleep between paced maintenance slices. Default: `500` (yields I/O
    /// bandwidth between slices on a saturated system).
    #[serde(default = "default_paced_slice_sleep_ms")]
    pub paced_slice_sleep_ms: u64,
    /// Consecutive noop reindexes before a WARN. Default: `10` (already
    /// pathological at this count).
    #[serde(default = "default_churn_warn_at")]
    pub churn_warn_at: u32,
    /// Consecutive noop reindexes before a laddered action. Default: `50`
    /// (demands action).
    #[serde(default = "default_churn_act_at")]
    pub churn_act_at: u32,
    /// Supervisor restarts allowed per `restart_intensity_window_secs`.
    /// Default: `5` (OTP's classic 5-in-60 shape).
    #[serde(default = "default_restart_intensity_cap")]
    pub restart_intensity_cap: u32,
    /// Window over which `restart_intensity_cap` is measured. Default: `60`
    /// (OTP's classic 5-in-60 shape).
    #[serde(default = "default_restart_intensity_window_secs")]
    pub restart_intensity_window_secs: u64,
    /// Heartbeat age counted as a stall. Default: `300` (5min — longest
    /// legitimate tick pause under load, per the incident timeline).
    #[serde(default = "default_watchdog_stall_secs")]
    pub watchdog_stall_secs: u64,
    /// Crash-loop boot backoff floor. Default: `10` (spec-fixed: 10s
    /// doubling to the cap).
    #[serde(default = "default_boot_backoff_floor_secs")]
    pub boot_backoff_floor_secs: u64,
    /// Crash-loop boot backoff cap. Default: `300` (spec-fixed: 5min cap).
    #[serde(default = "default_boot_backoff_cap_secs")]
    pub boot_backoff_cap_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            idle_exit_secs: default_idle_exit_secs(),
            maintenance_interval_secs: default_maintenance_interval_secs(),
            defer_bound_secs: default_defer_bound_secs(),
            debt_soft_fragments: default_debt_soft_fragments(),
            debt_hard_fragments: default_debt_hard_fragments(),
            debt_soft_stale_versions: default_debt_soft_stale_versions(),
            debt_hard_stale_versions: default_debt_hard_stale_versions(),
            debt_version_ceiling: default_debt_version_ceiling(),
            debt_soft_stale_bytes: default_debt_soft_stale_bytes(),
            hard_block_wait_secs: default_hard_block_wait_secs(),
            debt_soft_delay_ms: default_debt_soft_delay_ms(),
            debt_cache_ttl_secs: default_debt_cache_ttl_secs(),
            paced_slice_budget: default_paced_slice_budget(),
            paced_slice_sleep_ms: default_paced_slice_sleep_ms(),
            churn_warn_at: default_churn_warn_at(),
            churn_act_at: default_churn_act_at(),
            restart_intensity_cap: default_restart_intensity_cap(),
            restart_intensity_window_secs: default_restart_intensity_window_secs(),
            watchdog_stall_secs: default_watchdog_stall_secs(),
            boot_backoff_floor_secs: default_boot_backoff_floor_secs(),
            boot_backoff_cap_secs: default_boot_backoff_cap_secs(),
        }
    }
}

/// On-disk storage locations for hallouminate's persistent state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Directory holding the ground (markdown wiki) store
    /// (default `~/.local/share/hallouminate/ground` for a release build and
    /// `~/.local/share/hallouminate-dev/ground` for any other build).
    #[serde(default = "default_ground_dir")]
    pub ground_dir: String,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            ground_dir: default_ground_dir(),
        }
    }
}

/// Trust-boundary settings. Baseline-only: a repository layer cannot set them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Absolute directories that repo-layer `[[corpus]]` and `[[repository]]`
    /// paths may reach even when they lie outside the repo root. Without an
    /// entry here, a repo-layer path whose canonical form is outside the repo
    /// root is skipped with a `config-path-outside-repo` warning.
    #[serde(default)]
    pub allow_repo_paths_outside_root: Vec<String>,
}

/// The fully-resolved hallouminate configuration.
///
/// Assembled by merging the XDG baseline layer with the discovered per-repo
/// layer; every nested section falls back to its `Default` when omitted, so an
/// empty config decodes to a fully-defaulted `Config`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// User-defined corpora, declared as `[[corpus]]` entries.
    #[serde(rename = "corpus", default)]
    pub corpora: Vec<CorpusConfig>,
    /// Indexed code repositories, declared as `[[repository]]` entries.
    // Accept the legacy `[[code_repo]]` plural too so configs written
    // before the rename (PR #21) keep loading instead of silently dropping
    // every repository entry. `config validate` still warns on the legacy
    // key so users have a clear nudge to migrate.
    #[serde(rename = "repository", alias = "code_repo", default)]
    pub repositories: Vec<RepositoryConfig>,
    /// Include baseline corpora and repositories when this repository config merges.
    /// The repository layer controls this policy; baseline values do not control it.
    #[serde(default = "default_inherit_global_corpora")]
    pub inherit_global_corpora: bool,
    /// Search and ranking defaults.
    #[serde(default)]
    pub search: SearchConfig,
    /// Dense-embedding settings.
    #[serde(default)]
    pub embeddings: EmbeddingsConfig,
    /// Process-wide file logging settings from the baseline config.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// File-watcher settings.
    #[serde(default)]
    pub watch: WatchConfig,
    /// On-disk storage locations.
    #[serde(default)]
    pub storage: StorageConfig,
    /// Daemon-wide runtime settings.
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// Trust-boundary settings, read from the baseline layer only.
    #[serde(default)]
    pub security: SecurityConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            corpora: Vec::new(),
            repositories: Vec::new(),
            inherit_global_corpora: true,
            search: SearchConfig::default(),
            embeddings: EmbeddingsConfig::default(),
            logging: LoggingConfig::default(),
            watch: WatchConfig::default(),
            storage: StorageConfig::default(),
            daemon: DaemonConfig::default(),
            security: SecurityConfig::default(),
        }
    }
}

fn default_inherit_global_corpora() -> bool {
    true
}

impl Config {
    /// All corpora visible to the daemon: explicit `[[corpus]]` entries plus
    /// `repo:{name}:wiki` / `repo:{name}:corpus` derived from
    /// `[[repository]]` entries. Fails on duplicate final names so a
    /// `[[corpus]]` cannot shadow a derived repository corpus.
    pub fn effective_corpora(&self) -> Result<Vec<CorpusConfig>> {
        effective_corpora(&self.corpora, &self.repositories)
    }
}

/// Per-request diagnostic struct used by `config validate` / `config show`.
///
/// `xdg_path` is `None` when the baseline came from `--config PATH`; otherwise
/// it carries the XDG location actually consulted (even if the file was
/// absent — `load_xdg` defaults silently on `NotFound`). `repo_path` is
/// `None` when discovery reached the filesystem root with no `.git` boundary
/// and `resolve_for_cwd` resolved baseline-only (issue #102); otherwise it
/// carries the discovered repo config.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedLayers {
    pub xdg_path: Option<PathBuf>,
    pub repo_path: Option<PathBuf>,
    /// Non-fatal advisories raised while resolving corpora — currently only
    /// the cross-repo union (#106) name-collision warning, when a
    /// walk-discovered sub-repo wiki shadows a baseline `[[repository]]` of
    /// the same derived corpus name. `handle_ground` surfaces these on the
    /// `GroundResponse.warnings` list. Empty in the common case.
    pub warnings: Vec<String>,
    /// Repo-layer corpus or repository entries skipped because a path lies
    /// outside the repo root and the baseline does not allowlist it.
    /// `handle_ground` surfaces these as `config-path-outside-repo` warnings.
    pub path_warnings: Vec<String>,
}

/// Load the XDG baseline (or `--config PATH`).
///
/// A confirmed `NotFound` on the resolved path degrades to `Config::default()`
/// so a fresh install boots without a config file. Other io errors propagate.
pub fn load_xdg(path: Option<&Path>) -> Result<Config> {
    let resolved = match path {
        Some(p) => p.to_path_buf(),
        None => xdg_config_path(),
    };
    // Only treat a confirmed `NotFound` as "no config file, use defaults".
    // Other io errors (permission denied, broken symlink, unreadable dir)
    // must propagate so the user isn't silently dropped to an empty
    // configuration when the actual problem is filesystem state.
    let text = match std::fs::read_to_string(&resolved) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(e) => return Err(HallouminateError::from(e)),
    };
    parse(&text, Some(&resolved))
}

/// Load startup configuration and apply process environment overrides.
pub fn load_startup(path: Option<&Path>) -> Result<Config> {
    let mut cfg = load_xdg(path)?;
    apply_env_overrides_with(&mut cfg, |name| std::env::var_os(name))?;
    Ok(cfg)
}

fn apply_env_overrides_with<F>(cfg: &mut Config, mut lookup: F) -> Result<()>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    apply_u64_override(
        &mut lookup,
        "HALLOUMINATE_LOG_MAX_FILE_BYTES",
        &mut cfg.logging.max_file_bytes,
    )?;
    apply_u64_override(
        &mut lookup,
        "HALLOUMINATE_LOG_MAX_TOTAL_BYTES",
        &mut cfg.logging.max_total_bytes,
    )?;
    apply_u64_override(
        &mut lookup,
        "HALLOUMINATE_WATCH_FAILURE_REMINDER_SECS",
        &mut cfg.watch.failure_reminder_secs,
    )?;
    validate(cfg)
}

fn apply_u64_override<F>(lookup: &mut F, name: &str, target: &mut u64) -> Result<()>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let Some(value) = lookup(name) else {
        return Ok(());
    };
    let value = value.into_string().map_err(|_| {
        HallouminateError::Config(format!("environment variable {name} must be valid UTF-8"))
    })?;
    let value = value
        .parse::<u64>()
        .map_err(|e| HallouminateError::Config(format!("invalid {name} value '{value}': {e}")))?;
    *target = value;
    Ok(())
}

/// Backwards-compatible alias for `load_xdg`. Callers outside this module
/// (CLI subcommands, the daemon entry point) still use `config::load`, so
/// the alias stays until those call sites migrate.
pub fn load(path: Option<&Path>) -> Result<Config> {
    load_xdg(path)
}

/// Stable machine-recognizable prefix of the "inside a repo but not
/// configured" discovery error. Harness-side rules match on this exact
/// string to treat the error as terminal (skip grounding or onboard) rather
/// than retrying; changing it is a breaking contract change.
pub const REPO_NOT_CONFIGURED_PREFIX: &str = "hallouminate: not configured for this repo";

fn not_configured_error(cwd: &Path, root: &Path) -> HallouminateError {
    HallouminateError::Config(format!(
        "{REPO_NOT_CONFIGURED_PREFIX} (searched up from {}; stopped at repo root {}). \
         Grounding is unavailable here — skip it, or onboard by creating \
         .hallouminate/config.toml with a [[repository]] entry.",
        cwd.display(),
        root.display(),
    ))
}

const REPO_CONFIG_DIR: &str = ".hallouminate";
const REPO_CONFIG_FILE: &str = "config.toml";

/// Returns the repo-layer config path of the checkout at `repo_root`.
fn repo_config_path(repo_root: &Path) -> PathBuf {
    repo_root.join(REPO_CONFIG_DIR).join(REPO_CONFIG_FILE)
}

/// Returns the checkout root of a repo-layer config path.
///
/// This inverts the layout that [`discover_repo_config`] searches for. It
/// returns `None` when `config_path` is not `<root>/.hallouminate/config.toml`.
///
/// # Examples
///
/// ```
/// use std::path::Path;
///
/// let config = Path::new("/work/repo/.hallouminate/config.toml");
/// assert_eq!(
///     hallouminate_config::repo_root_of_config_path(config),
///     Some(Path::new("/work/repo")),
/// );
/// assert_eq!(
///     hallouminate_config::repo_root_of_config_path(Path::new("/work/repo/config.toml")),
///     None,
/// );
/// ```
pub fn repo_root_of_config_path(config_path: &Path) -> Option<&Path> {
    if config_path.file_name()? != REPO_CONFIG_FILE {
        return None;
    }
    let config_dir = config_path.parent()?;
    if config_dir.file_name()? != REPO_CONFIG_DIR {
        return None;
    }
    config_dir.parent()
}

/// Walk from `cwd` up looking for `.hallouminate/config.toml`.
///
/// First-match-wins; never composes multiple repo configs. Three outcomes:
///   - found a config → `Ok(Some(path))`.
///   - hit a `.git` entry (file *or* directory — git worktrees use a file)
///     with no config in between → `Err`, with a message starting with
///     [`REPO_NOT_CONFIGURED_PREFIX`]. Inside a repo, the daemon refuses
///     to fall back to baseline-only; explicit repo config is required.
///   - reached the filesystem root without ever hitting a `.git` boundary →
///     `Ok(None)`. There is no repo context to be strict about, so callers
///     degrade to baseline-only instead of failing (issue #102).
///
/// Relative `cwd` is normalized to an absolute path against the process'
/// `current_dir()` before walking, so `Path::parent()` walks reliably reach
/// the real filesystem root (a relative path bottoms out at the empty
/// component instead, producing a misleading "reached filesystem root"
/// error).
pub fn discover_repo_config(cwd: &Path) -> Result<Option<PathBuf>> {
    let absolute_cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        let here = std::env::current_dir().map_err(HallouminateError::from)?;
        absolutize_cwd(cwd, &here)
    };
    let mut current: Option<&Path> = Some(&absolute_cwd);
    while let Some(level) = current {
        let candidate = repo_config_path(level);
        // `is_file` returns false on io errors (permission denied, broken
        // symlink), which is the right call here — we want to continue
        // walking instead of erroring out partway up the tree.
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
        let git_marker = level.join(".git");
        if git_marker.is_dir() {
            // Normal clone: `.git` directory is the hard repo-root boundary.
            return Err(not_configured_error(cwd, level));
        }
        if git_marker.is_file() {
            // `.git` file: either a linked worktree or a submodule.
            // Only linked worktrees have a gitdir pointer containing `/worktrees/`;
            // for those, hop to the main checkout and continue searching there.
            // Submodule pointers (containing `/modules/`) fall through to the
            // hard-error below so they never inherit the superproject's config.
            if let Some(main_root) = worktree_main_root(&git_marker) {
                return discover_repo_config_from(cwd, &main_root);
            }
            return Err(not_configured_error(cwd, level));
        }
        current = level.parent();
    }
    // Reached the filesystem root without a `.git` boundary: no repo context
    // at all. Soft-fall-back to baseline-only rather than stranding the
    // baseline-declared corpora (issue #102).
    Ok(None)
}

/// Normalize a relative `cwd` to an absolute path by joining it against `base`
/// (the process `current_dir()` in production). Pulled out of
/// `discover_repo_config` so the join can be asserted hermetically against a
/// controlled base, without depending on the process' real working directory
/// (which, when the test runs inside a repo that ships its own
/// `.hallouminate/config.toml`, would make the discovery walk find that config
/// instead of exercising the normalization).
fn absolutize_cwd(cwd: &Path, base: &Path) -> PathBuf {
    base.join(cwd)
}

/// If `git_file` is a linked-worktree `.git` file (i.e. its `gitdir:` pointer
/// contains a `/.git/worktrees/` segment), return the main checkout root.
///
/// The pointer looks like `<common-gitdir>/worktrees/<name>`; stripping
/// `worktrees/<name>` gives `<common-gitdir>` (e.g. `/repo/.git`), and the
/// main checkout root is its parent (`/repo`).
///
/// Relative pointers (written by `git worktree add --relative-paths` or when
/// `extensions.relativeWorktrees = true`) are resolved against the worktree
/// root (the parent directory of the `.git` FILE) before stripping.
///
/// Returns `None` for submodule pointers (`/modules/` but no `.git/worktrees/`
/// structural segment) or any file that can't be parsed, so callers treat
/// those as a hard stop.
fn worktree_main_root(git_file: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(git_file).ok()?;
    let gitdir_line = content.lines().find(|l| l.starts_with("gitdir:"))?;
    let ptr = gitdir_line.trim_start_matches("gitdir:").trim();
    let ptr_path = Path::new(ptr);
    // Resolve relative pointers against the worktree root (the directory that
    // contains the `.git` FILE) so that `--relative-paths` worktrees work the
    // same as those written with absolute pointers.
    let resolved: PathBuf = if ptr_path.is_relative() {
        let wt_root = git_file.parent()?;
        wt_root.join(ptr_path)
    } else {
        ptr_path.to_path_buf()
    };
    // Only hop for worktree pointers; submodule pointers must not inherit the
    // superproject config (issue #132 guard).
    //
    // Structural guard: require the `worktrees` component to be IMMEDIATELY
    // preceded by a `.git` component so a superproject directory literally
    // named "worktrees" (e.g. `gitdir: /home/me/worktrees/.git/modules/sub`)
    // is not mistaken for a linked-worktree pointer.
    let components: Vec<_> = resolved.components().collect();
    let worktrees_pos = components
        .windows(2)
        .position(|w| w[0].as_os_str() == ".git" && w[1].as_os_str() == "worktrees")
        .map(|i| i + 1)?; // position of the `worktrees` component itself
    // Strip `worktrees/<name>` to get the common gitdir, then take its parent.
    let common_gitdir = components[..worktrees_pos].iter().collect::<PathBuf>();
    common_gitdir.parent().map(|p| p.to_path_buf())
}

/// Walk upward from `start` looking for `.hallouminate/config.toml`, treating
/// any `.git` marker (file or directory) as the hard repo-root boundary. Used after a worktree
/// hop so that the original `cwd` still appears in any error message.
fn discover_repo_config_from(cwd: &Path, start: &Path) -> Result<Option<PathBuf>> {
    let mut current: Option<&Path> = Some(start);
    while let Some(level) = current {
        let candidate = repo_config_path(level);
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
        let git_marker = level.join(".git");
        if git_marker.exists() {
            return Err(not_configured_error(cwd, level));
        }
        current = level.parent();
    }
    Ok(None)
}
/// Parse a repo-layer TOML file, resolving relative paths against the
/// **repo root** (the parent of `.hallouminate/`, i.e. the directory the
/// user would `cd` into when working on the repo).
///
/// Same schema as `load_xdg`. Differences:
///   - `[[repository]].path`, `[[repository]].corpus_paths[*]`,
///     `[[corpus]].paths[*]`, `[storage].ground_dir`, and
///     `[embeddings].cache_dir` get resolved against the repo root and
///     stored as absolute strings. Resolving against the repo root (not the
///     `.hallouminate/` directory) matches user intuition — writing
///     `paths = ["docs"]` in `.hallouminate/config.toml` means
///     `<repo>/docs`, and `[[repository]] path = "."` means the repo root
///     itself (so `wiki_directory` lands at `<repo>/.hallouminate/wiki`,
///     not `<repo>/.hallouminate/.hallouminate/wiki`).
///   - Absolute paths and `~`-prefixed paths pass through untouched —
///     tilde expansion happens at consumption time via `expand_tilde`,
///     identical to the XDG layer's behavior today.
///   - The same `validate()` rules apply (post-resolution).
///   - Corpus and repository entries with a path outside the repo root are
///     dropped, unless the canonical path lies under an `allowed_outside`
///     entry (the baseline's `security.allow_repo_paths_outside_root`). The
///     second return value lists one warning per dropped entry.
pub fn load_repo_layer(
    config_path: &Path,
    allowed_outside: &[String],
) -> Result<(Config, Vec<String>)> {
    let text = std::fs::read_to_string(config_path).map_err(HallouminateError::from)?;
    let mut cfg: Config = toml::from_str(&text).map_err(|e| {
        HallouminateError::Config(format!("parsing config at {}: {e}", config_path.display()))
    })?;
    // Resolve against the parent of `.hallouminate/`, i.e. the repo root.
    // `discover_repo_config` only returns paths ending in
    // `<repo_root>/.hallouminate/config.toml`, so two `parent()` hops are
    // always defined for paths produced by discovery. For programmatic
    // callers that hand us a flatter path we fall back to a single hop
    // rather than panic.
    let hallouminate_dir = config_path.parent().ok_or_else(|| {
        HallouminateError::Config(format!(
            "repo config path has no parent directory: {}",
            config_path.display(),
        ))
    })?;
    let repo_root = hallouminate_dir.parent().unwrap_or(hallouminate_dir);
    reject_empty_paths(&cfg)?;
    resolve_repo_layer_paths(&mut cfg, repo_root);
    let path_warnings = confine_repo_layer(&mut cfg, repo_root, allowed_outside);
    normalize(&mut cfg)?;
    validate(&cfg)?;
    Ok((cfg, path_warnings))
}

/// Merge a baseline `Config` with a repo-layer `Config`.
///
/// List sections (`corpora`, `repositories`) inherit baseline entries unless
/// the repo layer sets `inherit_global_corpora = false`, then append repo entries.
/// Cross-layer name collisions surface via `effective_corpora`'s duplicate-name
/// detection on the combined list.
///
/// Scalar sections (`search`, `embeddings`, `watch`, `storage`) merge field
/// by field. "Explicitly set" is determined by comparison against
/// `Config::default()` — the practical "sentinel" form sanctioned by the
/// spec, since `&Config` carries no per-field provenance. The single
/// consequence is that a layer that explicitly re-states the default cannot
/// trigger a conflict against an *other* layer holding the default; both
/// resolve to the default anyway, so behavior is unchanged.
pub fn merge_layers(baseline: &Config, repo: &Config) -> Result<Config> {
    merge_layers_with_sources(baseline, repo, None, None)
}

/// Variant of `merge_layers` that names source paths in conflict messages.
/// Internal helper so `resolve_for_cwd` can produce richer diagnostics
/// without inflating the public API surface.
fn merge_layers_with_sources(
    baseline: &Config,
    repo: &Config,
    baseline_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> Result<Config> {
    let defaults = Config::default();
    let mut corpora = if repo.inherit_global_corpora {
        baseline.corpora.clone()
    } else {
        Vec::new()
    };
    corpora.extend(repo.corpora.iter().cloned());
    let mut repositories = if repo.inherit_global_corpora {
        baseline.repositories.clone()
    } else {
        Vec::new()
    };
    repositories.extend(repo.repositories.iter().cloned());

    let search = SearchConfig {
        top_files_default: merge_scalar(
            "search.top_files_default",
            baseline.search.top_files_default,
            repo.search.top_files_default,
            defaults.search.top_files_default,
            baseline_path,
            repo_path,
        )?,
        chunks_per_file_default: merge_scalar(
            "search.chunks_per_file_default",
            baseline.search.chunks_per_file_default,
            repo.search.chunks_per_file_default,
            defaults.search.chunks_per_file_default,
            baseline_path,
            repo_path,
        )?,
        limit_default: merge_scalar(
            "search.limit_default",
            baseline.search.limit_default,
            repo.search.limit_default,
            defaults.search.limit_default,
            baseline_path,
            repo_path,
        )?,
        crossencoder: merge_scalar(
            "search.crossencoder",
            baseline.search.crossencoder.clone(),
            repo.search.crossencoder.clone(),
            defaults.search.crossencoder.clone(),
            baseline_path,
            repo_path,
        )?,
        rerank_timeout_ms: merge_scalar(
            "search.rerank_timeout_ms",
            baseline.search.rerank_timeout_ms,
            repo.search.rerank_timeout_ms,
            defaults.search.rerank_timeout_ms,
            baseline_path,
            repo_path,
        )?,
        cold_wait_ms: merge_scalar(
            "search.cold_wait_ms",
            baseline.search.cold_wait_ms,
            repo.search.cold_wait_ms,
            defaults.search.cold_wait_ms,
            baseline_path,
            repo_path,
        )?,
    };
    let embeddings = EmbeddingsConfig {
        enabled: merge_scalar(
            "embeddings.enabled",
            baseline.embeddings.enabled,
            repo.embeddings.enabled,
            defaults.embeddings.enabled,
            baseline_path,
            repo_path,
        )?,
        model: merge_scalar(
            "embeddings.model",
            baseline.embeddings.model.clone(),
            repo.embeddings.model.clone(),
            defaults.embeddings.model.clone(),
            baseline_path,
            repo_path,
        )?,
        quantized: merge_scalar(
            "embeddings.quantized",
            baseline.embeddings.quantized,
            repo.embeddings.quantized,
            defaults.embeddings.quantized,
            baseline_path,
            repo_path,
        )?,
        cache_dir: merge_baseline_only(
            "embeddings.cache_dir",
            Some(baseline.embeddings.cache_dir.clone()),
            (repo.embeddings.cache_dir != defaults.embeddings.cache_dir)
                .then(|| repo.embeddings.cache_dir.clone()),
            defaults.embeddings.cache_dir.clone(),
            baseline_path,
            repo_path,
        )?
        .unwrap_or_else(|| defaults.embeddings.cache_dir.clone()),
        idle_evict_secs: merge_scalar(
            "embeddings.idle_evict_secs",
            baseline.embeddings.idle_evict_secs,
            repo.embeddings.idle_evict_secs,
            defaults.embeddings.idle_evict_secs,
            baseline_path,
            repo_path,
        )?,
    };
    let watch = WatchConfig {
        debounce_ms: merge_scalar(
            "watch.debounce_ms",
            baseline.watch.debounce_ms,
            repo.watch.debounce_ms,
            defaults.watch.debounce_ms,
            baseline_path,
            repo_path,
        )?,
        failure_reminder_secs: merge_scalar(
            "watch.failure_reminder_secs",
            baseline.watch.failure_reminder_secs,
            repo.watch.failure_reminder_secs,
            defaults.watch.failure_reminder_secs,
            baseline_path,
            repo_path,
        )?,
        reconcile_interval_secs: merge_baseline_only(
            "watch.reconcile_interval_secs",
            baseline.watch.reconcile_interval_secs,
            repo.watch.reconcile_interval_secs,
            DEFAULT_RECONCILE_INTERVAL_SECS,
            baseline_path,
            repo_path,
        )?,
        full_scan_interval_secs: merge_baseline_only(
            "watch.full_scan_interval_secs",
            baseline.watch.full_scan_interval_secs,
            repo.watch.full_scan_interval_secs,
            DEFAULT_FULL_SCAN_INTERVAL_SECS,
            baseline_path,
            repo_path,
        )?,
        catch_up_concurrency: merge_baseline_only(
            "watch.catch_up_concurrency",
            baseline.watch.catch_up_concurrency,
            repo.watch.catch_up_concurrency,
            DEFAULT_CATCH_UP_CONCURRENCY,
            baseline_path,
            repo_path,
        )?,
    };
    let storage = StorageConfig {
        ground_dir: merge_baseline_only(
            "storage.ground_dir",
            Some(baseline.storage.ground_dir.clone()),
            (repo.storage.ground_dir != defaults.storage.ground_dir)
                .then(|| repo.storage.ground_dir.clone()),
            defaults.storage.ground_dir.clone(),
            baseline_path,
            repo_path,
        )?
        .unwrap_or_else(|| defaults.storage.ground_dir.clone()),
    };
    let daemon = DaemonConfig {
        idle_exit_secs: merge_scalar(
            "daemon.idle_exit_secs",
            baseline.daemon.idle_exit_secs,
            repo.daemon.idle_exit_secs,
            defaults.daemon.idle_exit_secs,
            baseline_path,
            repo_path,
        )?,
        maintenance_interval_secs: merge_scalar(
            "daemon.maintenance_interval_secs",
            baseline.daemon.maintenance_interval_secs,
            repo.daemon.maintenance_interval_secs,
            defaults.daemon.maintenance_interval_secs,
            baseline_path,
            repo_path,
        )?,
        defer_bound_secs: merge_scalar(
            "daemon.defer_bound_secs",
            baseline.daemon.defer_bound_secs,
            repo.daemon.defer_bound_secs,
            defaults.daemon.defer_bound_secs,
            baseline_path,
            repo_path,
        )?,
        debt_soft_fragments: merge_scalar(
            "daemon.debt_soft_fragments",
            baseline.daemon.debt_soft_fragments,
            repo.daemon.debt_soft_fragments,
            defaults.daemon.debt_soft_fragments,
            baseline_path,
            repo_path,
        )?,
        debt_hard_fragments: merge_scalar(
            "daemon.debt_hard_fragments",
            baseline.daemon.debt_hard_fragments,
            repo.daemon.debt_hard_fragments,
            defaults.daemon.debt_hard_fragments,
            baseline_path,
            repo_path,
        )?,
        debt_soft_stale_versions: merge_scalar(
            "daemon.debt_soft_stale_versions",
            baseline.daemon.debt_soft_stale_versions,
            repo.daemon.debt_soft_stale_versions,
            defaults.daemon.debt_soft_stale_versions,
            baseline_path,
            repo_path,
        )?,
        debt_hard_stale_versions: merge_scalar(
            "daemon.debt_hard_stale_versions",
            baseline.daemon.debt_hard_stale_versions,
            repo.daemon.debt_hard_stale_versions,
            defaults.daemon.debt_hard_stale_versions,
            baseline_path,
            repo_path,
        )?,
        debt_version_ceiling: merge_scalar(
            "daemon.debt_version_ceiling",
            baseline.daemon.debt_version_ceiling,
            repo.daemon.debt_version_ceiling,
            defaults.daemon.debt_version_ceiling,
            baseline_path,
            repo_path,
        )?,
        debt_soft_stale_bytes: merge_scalar(
            "daemon.debt_soft_stale_bytes",
            baseline.daemon.debt_soft_stale_bytes,
            repo.daemon.debt_soft_stale_bytes,
            defaults.daemon.debt_soft_stale_bytes,
            baseline_path,
            repo_path,
        )?,
        hard_block_wait_secs: merge_scalar(
            "daemon.hard_block_wait_secs",
            baseline.daemon.hard_block_wait_secs,
            repo.daemon.hard_block_wait_secs,
            defaults.daemon.hard_block_wait_secs,
            baseline_path,
            repo_path,
        )?,
        debt_soft_delay_ms: merge_scalar(
            "daemon.debt_soft_delay_ms",
            baseline.daemon.debt_soft_delay_ms,
            repo.daemon.debt_soft_delay_ms,
            defaults.daemon.debt_soft_delay_ms,
            baseline_path,
            repo_path,
        )?,
        debt_cache_ttl_secs: merge_scalar(
            "daemon.debt_cache_ttl_secs",
            baseline.daemon.debt_cache_ttl_secs,
            repo.daemon.debt_cache_ttl_secs,
            defaults.daemon.debt_cache_ttl_secs,
            baseline_path,
            repo_path,
        )?,
        paced_slice_budget: merge_scalar(
            "daemon.paced_slice_budget",
            baseline.daemon.paced_slice_budget,
            repo.daemon.paced_slice_budget,
            defaults.daemon.paced_slice_budget,
            baseline_path,
            repo_path,
        )?,
        paced_slice_sleep_ms: merge_scalar(
            "daemon.paced_slice_sleep_ms",
            baseline.daemon.paced_slice_sleep_ms,
            repo.daemon.paced_slice_sleep_ms,
            defaults.daemon.paced_slice_sleep_ms,
            baseline_path,
            repo_path,
        )?,
        churn_warn_at: merge_scalar(
            "daemon.churn_warn_at",
            baseline.daemon.churn_warn_at,
            repo.daemon.churn_warn_at,
            defaults.daemon.churn_warn_at,
            baseline_path,
            repo_path,
        )?,
        churn_act_at: merge_scalar(
            "daemon.churn_act_at",
            baseline.daemon.churn_act_at,
            repo.daemon.churn_act_at,
            defaults.daemon.churn_act_at,
            baseline_path,
            repo_path,
        )?,
        restart_intensity_cap: merge_scalar(
            "daemon.restart_intensity_cap",
            baseline.daemon.restart_intensity_cap,
            repo.daemon.restart_intensity_cap,
            defaults.daemon.restart_intensity_cap,
            baseline_path,
            repo_path,
        )?,
        restart_intensity_window_secs: merge_scalar(
            "daemon.restart_intensity_window_secs",
            baseline.daemon.restart_intensity_window_secs,
            repo.daemon.restart_intensity_window_secs,
            defaults.daemon.restart_intensity_window_secs,
            baseline_path,
            repo_path,
        )?,
        watchdog_stall_secs: merge_scalar(
            "daemon.watchdog_stall_secs",
            baseline.daemon.watchdog_stall_secs,
            repo.daemon.watchdog_stall_secs,
            defaults.daemon.watchdog_stall_secs,
            baseline_path,
            repo_path,
        )?,
        boot_backoff_floor_secs: merge_scalar(
            "daemon.boot_backoff_floor_secs",
            baseline.daemon.boot_backoff_floor_secs,
            repo.daemon.boot_backoff_floor_secs,
            defaults.daemon.boot_backoff_floor_secs,
            baseline_path,
            repo_path,
        )?,
        boot_backoff_cap_secs: merge_scalar(
            "daemon.boot_backoff_cap_secs",
            baseline.daemon.boot_backoff_cap_secs,
            repo.daemon.boot_backoff_cap_secs,
            defaults.daemon.boot_backoff_cap_secs,
            baseline_path,
            repo_path,
        )?,
    };

    // `[logging]` is process-wide and baseline-owned (it configures the
    // daemon's file appender before any repo context exists), so unlike the
    // scalar fields above it is never merged from the repo layer. A
    // non-default repo `[logging]` block would be silently ignored if we let
    // it through, so fail fast instead, mirroring `merge_scalar`'s conflict
    // error shape.
    if repo.logging != defaults.logging {
        let repo_src = repo_path
            .map(|p| format!(" (repo at {})", p.display()))
            .unwrap_or_else(|| " (repo layer)".into());
        return Err(HallouminateError::Config(format!(
            "repo-layer conflict on logging: [logging] is baseline-owned and process-wide, \
             repo = {:?}{repo_src}",
            repo.logging
        )));
    }

    if repo.security != SecurityConfig::default() {
        let repo_src = repo_path
            .map(|p| format!(" (repo at {})", p.display()))
            .unwrap_or_else(|| " (repo layer)".into());
        return Err(HallouminateError::Config(format!(
            "repo-layer conflict on security: [security] is baseline-only, \
             repo = {:?}{repo_src}",
            repo.security
        )));
    }

    let merged = Config {
        corpora,
        repositories,
        search,
        embeddings,
        logging: baseline.logging,
        watch,
        storage,
        daemon,
        inherit_global_corpora: repo.inherit_global_corpora,
        security: baseline.security.clone(),
    };
    // Re-run cross-layer validation on the combined lists; the inner
    // `effective_corpora` call covers duplicate-name detection across
    // baseline and repo entries.
    validate(&merged)?;
    Ok(merged)
}

/// Per-request top-level: discover the repo config under `cwd`, load it,
/// and merge with the supplied `baseline`. `xdg_path` is the location the
/// baseline came from (`None` when the caller used `--config PATH`); it
/// only feeds the returned `ResolvedLayers` diagnostic and the conflict
/// messages in `merge_layers`.
pub fn resolve_for_cwd(
    baseline: &Config,
    cwd: &Path,
    xdg_path: Option<&Path>,
) -> Result<(Config, ResolvedLayers)> {
    // No `.git` boundary anywhere up the walk: there is no repo context to
    // merge, so resolve baseline-only instead of erroring. This keeps the
    // baseline-declared corpora reachable from a parent-of-repos directory
    // (issue #102). A `.git` boundary with no config still errors via `?`.
    let Some(repo_path) = discover_repo_config(cwd)? else {
        // Baseline-only mode: cwd sits above all repos. Walk downward for
        // sub-repo wikis and union them with the baseline `[[repository]]`
        // entries (#106) so a `cd ~/Dev && ground "..."` searches every
        // repo's wiki at once, not just baseline-registered ones.
        let mut baseline_only = baseline.clone();
        let discovered: Vec<RepositoryConfig> =
            discover_wiki_roots(cwd, DEFAULT_MAX_DEPTH, &IgnoreRules::default())
                .into_iter()
                .filter_map(|w| repository_for_discovered_wiki(&w.repo_root))
                .collect();
        let (repositories, warnings) =
            union_discovered_repositories(&baseline_only.repositories, discovered);
        baseline_only.repositories = repositories;
        validate(&baseline_only)?;
        return Ok((
            baseline_only,
            ResolvedLayers {
                xdg_path: xdg_path.map(Path::to_path_buf),
                repo_path: None,
                warnings,
                path_warnings: Vec::new(),
            },
        ));
    };
    let (repo, path_warnings) =
        load_repo_layer(&repo_path, &baseline.security.allow_repo_paths_outside_root)?;
    let effective = merge_layers_with_sources(baseline, &repo, xdg_path, Some(&repo_path))?;
    Ok((
        effective,
        ResolvedLayers {
            xdg_path: xdg_path.map(Path::to_path_buf),
            repo_path: Some(repo_path),
            warnings: Vec::new(),
            path_warnings,
        },
    ))
}

fn merge_scalar<T>(
    field: &str,
    baseline: T,
    repo: T,
    default: T,
    baseline_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> Result<T>
where
    T: PartialEq + std::fmt::Debug,
{
    let baseline_set = baseline != default;
    let repo_set = repo != default;
    match (baseline_set, repo_set) {
        (false, false) => Ok(default),
        (true, false) => Ok(baseline),
        (false, true) => Ok(repo),
        (true, true) => {
            if baseline == repo {
                Ok(baseline)
            } else {
                Err(scalar_conflict(
                    field,
                    &baseline,
                    &repo,
                    baseline_path,
                    repo_path,
                ))
            }
        }
    }
}

/// Build the `HallouminateError::Config` reported when a baseline value and
/// a repo-layer value both set the same field to different, conflicting values.
fn scalar_conflict<T: std::fmt::Debug>(
    field: &str,
    baseline: &T,
    repo: &T,
    baseline_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> HallouminateError {
    let baseline_src = baseline_path
        .map(|p| format!(" (baseline at {})", p.display()))
        .unwrap_or_else(|| " (baseline)".into());
    let repo_src = repo_path
        .map(|p| format!(" (repo at {})", p.display()))
        .unwrap_or_else(|| " (repo layer)".into());
    HallouminateError::Config(format!(
        "scalar conflict on {field}: baseline = {baseline:?}{baseline_src}, \
         repo = {repo:?}{repo_src}"
    ))
}

/// Merge a daemon-startup-only field: the active value is the baseline's
/// (falling back to `default` when unset), and a repo layer may only
/// restate that value, never override it.
fn merge_baseline_only<T>(
    field: &str,
    baseline: Option<T>,
    repo: Option<T>,
    default: T,
    baseline_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> Result<Option<T>>
where
    T: PartialEq + std::fmt::Debug,
{
    let origin = match &baseline {
        Some(value) if *value != default => ActiveOrigin::Baseline,
        Some(_) | None => ActiveOrigin::BuiltInDefault,
    };
    let active = baseline.unwrap_or(default);
    let Some(repo_value) = repo else {
        return Ok(Some(active));
    };
    if repo_value == active {
        return Ok(Some(active));
    }
    Err(baseline_only_conflict(
        field,
        &active,
        origin,
        &repo_value,
        baseline_path,
        repo_path,
    ))
}

/// Where the active value of a baseline-only field comes from.
enum ActiveOrigin {
    Baseline,
    BuiltInDefault,
}

/// Build the `HallouminateError::Config` reported when a repo layer tries to
/// change a baseline-only field. The message names the field as
/// baseline-only, tells whether the active value is the built-in default,
/// and says how to fix the repo config.
fn baseline_only_conflict<T: std::fmt::Debug>(
    field: &str,
    active: &T,
    origin: ActiveOrigin,
    repo: &T,
    baseline_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> HallouminateError {
    let baseline_src = match baseline_path {
        Some(p) => format!("baseline at {}", p.display()),
        None => "baseline layer".to_string(),
    };
    let active_src = match origin {
        ActiveOrigin::Baseline => format!("set by {baseline_src}"),
        ActiveOrigin::BuiltInDefault => {
            format!("built-in default; not overridden by {baseline_src}")
        }
    };
    let repo_src = repo_path
        .map(|p| format!(" (repo at {})", p.display()))
        .unwrap_or_else(|| " (repo layer)".into());
    HallouminateError::Config(format!(
        "scalar conflict on {field}: {field} is baseline-only, so a repo config \
         cannot change it; active = {active:?} ({active_src}), \
         repo = {repo:?}{repo_src}. Remove {field} from the repo config, \
         or set it in the baseline config."
    ))
}

/// Rewrite every relative non-tilde path in `cfg` as `base.join(path)`.
/// `.` / `..` segments are preserved as written — `Path::join` does not
/// normalize, and we don't post-process via `Path::components` because
/// canonicalization would require the path to exist on disk. Absolute
/// paths and `~`-prefixed paths are left alone.
fn resolve_repo_layer_paths(cfg: &mut Config, base: &Path) {
    for corpus in cfg.corpora.iter_mut() {
        for p in corpus.paths.iter_mut() {
            *p = resolve_repo_path(p, base);
        }
    }
    for repo in cfg.repositories.iter_mut() {
        repo.path = resolve_repo_path(&repo.path, base);
        for p in repo.corpus_paths.iter_mut() {
            *p = resolve_repo_path(p, base);
        }
    }
}

fn resolve_repo_path(raw: &str, base: &Path) -> String {
    if raw.is_empty() {
        return raw.to_string();
    }
    if raw.starts_with('~') {
        return raw.to_string();
    }
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return raw.to_string();
    }
    base.join(candidate).to_string_lossy().into_owned()
}

/// Drop repo-layer corpora and repositories with a path outside `repo_root`
/// (after symlink resolution) unless `allowed_outside` covers it. Runs after
/// `resolve_repo_layer_paths`, so relative paths are already absolute.
fn confine_repo_layer(
    cfg: &mut Config,
    repo_root: &Path,
    allowed_outside: &[String],
) -> Vec<String> {
    let root = canonical_following_leaf(repo_root);
    let mut allowed: Vec<PathBuf> = Vec::new();
    for entry in allowed_outside {
        let real = canonical_following_leaf(&expand_tilde(entry));
        if real.as_os_str().is_empty() {
            continue;
        }
        allowed.push(real);
    }
    let inside = |raw: &str| -> bool {
        let real = canonical_following_leaf(&expand_tilde(raw));
        if real.as_os_str().is_empty() {
            return false;
        }
        if !root.as_os_str().is_empty() && real.starts_with(&root) {
            return true;
        }
        for entry in &allowed {
            if real.starts_with(entry) {
                return true;
            }
        }
        false
    };
    let mut warnings = Vec::new();
    let corpora = std::mem::take(&mut cfg.corpora);
    for corpus in corpora {
        let mut offending: Option<&String> = None;
        for path in &corpus.paths {
            if offending.is_none() && !inside(path) {
                offending = Some(path);
            }
        }
        if let Some(path) = offending {
            warnings.push(outside_root_warning("corpus", &corpus.name, path, &root));
            continue;
        }
        cfg.corpora.push(corpus);
    }
    let repositories = std::mem::take(&mut cfg.repositories);
    for repo in repositories {
        let wiki = wiki_directory(&repo).to_string_lossy().into_owned();
        let mut offending: Option<&String> = None;
        if !inside(&wiki) {
            offending = Some(&wiki);
        }
        for path in std::iter::once(&repo.path).chain(repo.corpus_paths.iter()) {
            if offending.is_none() && !inside(path) {
                offending = Some(path);
            }
        }
        if let Some(path) = offending {
            warnings.push(outside_root_warning("repository", &repo.name, path, &root));
            continue;
        }
        cfg.repositories.push(repo);
    }
    warnings
}

fn outside_root_warning(kind: &str, name: &str, path: &str, root: &Path) -> String {
    format!(
        "repo-layer {kind} `{name}` skipped: path `{path}` is outside the repo root {}; \
         allow it with security.allow_repo_paths_outside_root in the baseline config",
        root.display()
    )
}

pub fn xdg_config_path() -> PathBuf {
    crate::xdg::xdg_path(
        "XDG_CONFIG_HOME",
        "~/.config",
        &["hallouminate", "config.toml"],
    )
}

/// Pure resolver kept as a thin wrapper so the existing test suite can
/// exercise both branches without touching process env (unsafe on edition
/// 2024) or relying on the developer's local shell environment.
#[cfg(test)]
fn xdg_config_path_from(xdg_config_home: Option<&std::ffi::OsStr>) -> PathBuf {
    crate::xdg::xdg_path_from(
        xdg_config_home,
        "~/.config",
        &["hallouminate", "config.toml"],
    )
}

fn parse(text: &str, source: Option<&Path>) -> Result<Config> {
    let mut cfg: Config = toml::from_str(text).map_err(|e| {
        let where_ = source
            .map(|p| format!(" at {}", p.display()))
            .unwrap_or_default();
        HallouminateError::Config(format!("parsing config{where_}: {e}"))
    })?;
    normalize(&mut cfg)?;
    validate(&cfg)?;
    Ok(cfg)
}

fn normalize(cfg: &mut Config) -> Result<()> {
    static REMAP_NOTICE: std::sync::Once = std::sync::Once::new();
    let configured = std::mem::take(&mut cfg.storage.ground_dir);
    cfg.storage.ground_dir = isolate_dev_ground_dir(channel::BUILD_CHANNEL, configured.clone());
    if cfg.storage.ground_dir != configured {
        REMAP_NOTICE.call_once(|| {
            eprintln!(
                "hallouminate: dev build remapped storage.ground_dir {configured:?} to {:?} to keep the release store untouched",
                cfg.storage.ground_dir
            );
        });
    }
    cfg.embeddings.model = canonical_model_name(&cfg.embeddings.model)?.to_string();
    Ok(())
}

/// Rejects blank `path` and path-list entries. `load_repo_layer` runs this
/// before path resolution, which would otherwise turn a blank entry into the
/// repo root.
fn reject_empty_paths(cfg: &Config) -> Result<()> {
    for c in &cfg.corpora {
        for path in &c.paths {
            if path.trim().is_empty() {
                return Err(HallouminateError::Config(format!(
                    "corpus '{}' has an empty path entry",
                    c.name
                )));
            }
        }
    }
    for r in &cfg.repositories {
        if r.path.trim().is_empty() {
            return Err(HallouminateError::Config(format!(
                "repository '{}' has empty path",
                r.name
            )));
        }
        for path in &r.corpus_paths {
            if path.trim().is_empty() {
                return Err(HallouminateError::Config(format!(
                    "repository '{}' has an empty corpus_paths entry",
                    r.name
                )));
            }
        }
    }
    Ok(())
}

fn validate(cfg: &Config) -> Result<()> {
    if cfg.logging.max_file_bytes == 0 {
        return Err(HallouminateError::Config(
            "logging.max_file_bytes must be greater than zero".to_string(),
        ));
    }
    if cfg.logging.max_total_bytes == 0 {
        return Err(HallouminateError::Config(
            "logging.max_total_bytes must be greater than zero".to_string(),
        ));
    }
    if cfg.logging.max_total_bytes < cfg.logging.max_file_bytes {
        return Err(HallouminateError::Config(
            "logging.max_total_bytes must be greater than or equal to logging.max_file_bytes"
                .to_string(),
        ));
    }
    if cfg.watch.reconcile_interval_secs == Some(0) {
        return Err(HallouminateError::Config(
            "watch.reconcile_interval_secs must be greater than zero".to_string(),
        ));
    }
    if cfg.watch.full_scan_interval_secs == Some(0) {
        return Err(HallouminateError::Config(
            "watch.full_scan_interval_secs must be greater than zero".to_string(),
        ));
    }
    if cfg.watch.catch_up_concurrency == Some(0) {
        return Err(HallouminateError::Config(
            "watch.catch_up_concurrency must be greater than zero".to_string(),
        ));
    }
    if cfg
        .watch
        .catch_up_concurrency
        .is_some_and(|value| value > MAX_CATCH_UP_CONCURRENCY)
    {
        return Err(HallouminateError::Config(format!(
            "watch.catch_up_concurrency must be at most {MAX_CATCH_UP_CONCURRENCY}"
        )));
    }
    if cfg.search.cold_wait_ms > MAX_COLD_WAIT_MS {
        return Err(HallouminateError::Config(format!(
            "search.cold_wait_ms must be at most {MAX_COLD_WAIT_MS}"
        )));
    }
    for entry in &cfg.security.allow_repo_paths_outside_root {
        if !expand_tilde(entry).is_absolute() {
            return Err(HallouminateError::Config(format!(
                "security.allow_repo_paths_outside_root entry {entry:?} must be an absolute \
                 path or start with `~/`"
            )));
        }
    }
    reject_empty_paths(cfg)?;
    for (idx, c) in cfg.corpora.iter().enumerate() {
        if c.name.trim().is_empty() {
            return Err(HallouminateError::Config(format!(
                "corpus #{idx} has empty name"
            )));
        }
        if c.paths.is_empty() {
            return Err(HallouminateError::Config(format!(
                "corpus '{}' has no paths",
                c.name
            )));
        }
    }
    for (idx, r) in cfg.repositories.iter().enumerate() {
        if r.name.trim().is_empty() {
            return Err(HallouminateError::Config(format!(
                "repository #{idx} has empty name"
            )));
        }
    }
    // At most one corpus may carry `global = true`. A single global corpus
    // must be unambiguous; two would make the target nondeterministic, so
    // reject the config outright rather than picking one at request time.
    let globals: Vec<&str> = cfg
        .corpora
        .iter()
        .filter(|c| c.global)
        .map(|c| c.name.as_str())
        .collect();
    if globals.len() > 1 {
        return Err(HallouminateError::Config(format!(
            "more than one corpus marked global = true: {}; exactly one is allowed",
            globals.join(", "),
        )));
    }
    // The Hard-debt gate polls every `max(debt_cache_ttl_secs, 1)` seconds
    // inside the `hard_block_wait_secs` window; if that effective poll interval
    // meets or exceeds the block wait, the loop sleeps straight to the deadline
    // and loses the early-unblock re-probe. Reject the pairing so a Hard-blocked
    // mutation can observe maintenance catching up before it fails retryable.
    // Compare the effective poll (the `.max(1)` floor also collapses the window
    // at `ttl = 0, wait = 1`). Guarded on a non-zero wait: `hard_block_wait_secs
    // = 0` disables blocking entirely, so there is no window to poll within.
    let daemon = &cfg.daemon;
    let poll_floor_secs = daemon.debt_cache_ttl_secs.max(1);
    if daemon.hard_block_wait_secs > 0 && poll_floor_secs >= daemon.hard_block_wait_secs {
        return Err(HallouminateError::Config(format!(
            "daemon Hard-debt poll interval (max(debt_cache_ttl_secs, 1) = {poll_floor_secs}s) must \
             be less than daemon.hard_block_wait_secs ({}s) so a Hard-blocked mutation re-probes \
             before the deadline",
            daemon.hard_block_wait_secs,
        )));
    }
    // Surface duplicate-name and bad-name failures at config-load time
    // instead of waiting for the daemon to enumerate corpora at request
    // time.
    cfg.effective_corpora()?;
    Ok(())
}

fn default_top_files() -> usize {
    DEFAULT_TOP_FILES
}
fn default_chunks_per_file() -> usize {
    DEFAULT_CHUNKS_PER_FILE
}
fn default_limit() -> usize {
    DEFAULT_LIMIT
}
fn default_cold_wait_ms() -> u64 {
    DEFAULT_COLD_WAIT_MS
}

fn default_rerank_timeout_ms() -> u64 {
    DEFAULT_RERANK_TIMEOUT_MS
}
fn default_debounce_ms() -> u64 {
    DEFAULT_DEBOUNCE_MS
}
fn default_failure_reminder_secs() -> u64 {
    DEFAULT_FAILURE_REMINDER_SECS
}
fn default_max_log_file_bytes() -> u64 {
    DEFAULT_MAX_LOG_FILE_BYTES
}
fn default_max_log_total_bytes() -> u64 {
    DEFAULT_MAX_LOG_TOTAL_BYTES
}

fn default_operations() -> bool {
    true
}

fn default_operations_max_total_bytes() -> u64 {
    DEFAULT_OPERATIONS_MAX_TOTAL_BYTES
}
fn default_enabled() -> bool {
    true
}
fn default_model() -> String {
    DEFAULT_EMBED_MODEL.into()
}
fn default_embed_cache() -> String {
    DEFAULT_EMBED_CACHE.into()
}
fn default_idle_evict_secs() -> u64 {
    300
}
fn default_ground_dir() -> String {
    ground_dir_for(channel::BUILD_CHANNEL)
}
fn ground_dir_for(channel: channel::BuildChannel) -> String {
    format!("~/.local/share/{}/ground", channel.app_dir())
}
/// Old config templates wrote the release ground directory explicitly. A dev
/// build treats that value as unset so it never opens the release store.
fn isolate_dev_ground_dir(channel: channel::BuildChannel, ground_dir: String) -> String {
    match channel {
        channel::BuildChannel::Release => ground_dir,
        channel::BuildChannel::Dev => {
            let release = ground_dir_for(channel::BuildChannel::Release);
            if ground_dir == release || expand_tilde(&ground_dir) == expand_tilde(&release) {
                ground_dir_for(channel::BuildChannel::Dev)
            } else {
                ground_dir
            }
        }
    }
}
fn default_idle_exit_secs() -> u64 {
    900
}
fn default_maintenance_interval_secs() -> u64 {
    1800
}
fn default_defer_bound_secs() -> u64 {
    3600
}
fn default_debt_soft_fragments() -> u64 {
    100
}
fn default_debt_hard_fragments() -> u64 {
    500
}
fn default_debt_soft_stale_versions() -> u64 {
    50
}
fn default_debt_hard_stale_versions() -> u64 {
    250
}
fn default_debt_version_ceiling() -> u64 {
    2500
}
fn default_debt_soft_stale_bytes() -> u64 {
    256 * 1024 * 1024
}
fn default_hard_block_wait_secs() -> u64 {
    30
}
fn default_debt_soft_delay_ms() -> u64 {
    250
}
fn default_debt_cache_ttl_secs() -> u64 {
    5
}
fn default_paced_slice_budget() -> u64 {
    8
}
fn default_paced_slice_sleep_ms() -> u64 {
    500
}
fn default_churn_warn_at() -> u32 {
    10
}
fn default_churn_act_at() -> u32 {
    50
}
fn default_restart_intensity_cap() -> u32 {
    5
}
fn default_restart_intensity_window_secs() -> u64 {
    60
}
fn default_watchdog_stall_secs() -> u64 {
    300
}
fn default_boot_backoff_floor_secs() -> u64 {
    10
}
fn default_boot_backoff_cap_secs() -> u64 {
    300
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_root_of_config_path_inverts_repo_config_path() {
        let root = Path::new("/work/repo");
        assert_eq!(
            repo_root_of_config_path(&repo_config_path(root)),
            Some(root)
        );
    }

    #[test]
    fn repo_root_of_config_path_rejects_other_layouts() {
        for path in [
            "/work/repo/config.toml",
            "/work/repo/.hallouminate/other.toml",
            "/work/repo/wiki/config.toml",
            "config.toml",
        ] {
            assert_eq!(repo_root_of_config_path(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn parse_rejects_two_global_corpora() {
        // The single corpus with `global = true` must be unambiguous; two
        // would be ambiguous, so config validation must reject the file
        // outright.
        let err = parse(
            r#"
[[corpus]]
name = "a"
paths = ["/a"]
global = true

[[corpus]]
name = "b"
paths = ["/b"]
global = true
"#,
            None,
        )
        .expect_err("two global corpora must fail validation");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("global"), "got: {msg}");
                assert!(
                    msg.contains('a') && msg.contains('b'),
                    "must name both: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_accepts_single_global_corpus() {
        let cfg = parse(
            r#"
[[corpus]]
name = "global"
paths = ["/g"]
global = true

[[corpus]]
name = "local"
paths = ["/l"]
"#,
            None,
        )
        .expect("one global corpus is valid");
        let global = cfg
            .corpora
            .iter()
            .find(|c| c.global)
            .expect("global corpus present");
        assert_eq!(global.name, "global");
        assert!(
            !cfg.corpora
                .iter()
                .find(|c| c.name == "local")
                .unwrap()
                .global
        );
    }

    #[test]
    fn parse_defaults_corpus_global_to_false() {
        let cfg = parse("[[corpus]]\nname = \"docs\"\npaths = [\"/x\"]\n", None).expect("parse");
        assert!(!cfg.corpora[0].global, "global must default to false");
    }

    const SPEC_EXAMPLE: &str = r#"
[[corpus]]
name = "claude-config"
paths = ["~/.claude/skills", "~/.claude/agents", "~/.claude/CLAUDE.md"]
globs = ["**/*.md"]
exclude = ["**/.git/**", "**/node_modules/**"]

[[repository]]
name = "tern"
path = "~/Dev/tern"

[search]
top_files_default       = 10
chunks_per_file_default = 3

[embeddings]
enabled   = true
model     = "BAAI/bge-small-en-v1.5"
quantized = false
cache_dir = "~/.cache/hallouminate/fastembed"

[watch]
debounce_ms = 500

[storage]
ground_dir = "~/.local/share/hallouminate/ground"
"#;

    #[test]
    fn parse_spec_example_decodes_every_field() {
        let cfg = parse(SPEC_EXAMPLE, None).expect("spec example parses");

        assert_eq!(cfg.corpora.len(), 1);
        let corpus = &cfg.corpora[0];
        assert_eq!(corpus.name, "claude-config");
        assert_eq!(
            corpus.paths,
            vec![
                "~/.claude/skills".to_string(),
                "~/.claude/agents".into(),
                "~/.claude/CLAUDE.md".into(),
            ]
        );
        assert_eq!(corpus.globs, vec!["**/*.md".to_string()]);
        assert_eq!(
            corpus.exclude,
            vec!["**/.git/**".to_string(), "**/node_modules/**".into()]
        );

        assert_eq!(cfg.repositories.len(), 1);
        assert_eq!(cfg.repositories[0].name, "tern");
        assert_eq!(cfg.repositories[0].path, "~/Dev/tern");

        assert_eq!(cfg.search.top_files_default, 10);
        assert_eq!(cfg.search.chunks_per_file_default, 3);

        assert!(cfg.embeddings.enabled);
        assert_eq!(cfg.embeddings.model, "BAAI/bge-small-en-v1.5");
        assert!(!cfg.embeddings.quantized);
        assert_eq!(cfg.embeddings.cache_dir, "~/.cache/hallouminate/fastembed");

        assert_eq!(cfg.watch.debounce_ms, 500);
        assert_eq!(
            cfg.storage.ground_dir,
            ground_dir_for(channel::BUILD_CHANNEL)
        );
    }

    #[test]
    fn parse_empty_string_yields_full_defaults() {
        let cfg = parse("", None).expect("empty toml parses");
        assert!(cfg.corpora.is_empty());
        assert!(cfg.repositories.is_empty());
        assert_eq!(cfg.search, SearchConfig::default());
        assert_eq!(cfg.embeddings, EmbeddingsConfig::default());
        assert_eq!(cfg.watch, WatchConfig::default());
        assert_eq!(cfg.storage, StorageConfig::default());
    }

    #[test]
    fn logging_and_watch_defaults_and_explicit_values() {
        let defaults = parse("", None).expect("empty config parses");
        assert_eq!(defaults.logging.max_file_bytes, 10 * 1024 * 1024);
        assert_eq!(defaults.logging.max_total_bytes, 100 * 1024 * 1024);
        assert_eq!(defaults.watch.failure_reminder_secs, 60);

        let explicit = parse(
            "[logging]\nmax_file_bytes = 64\nmax_total_bytes = 192\n\
             [watch]\nfailure_reminder_secs = 0\n",
            None,
        )
        .expect("explicit logging and watch values parse");
        assert_eq!(explicit.logging.max_file_bytes, 64);
        assert_eq!(explicit.logging.max_total_bytes, 192);
        assert_eq!(explicit.watch.failure_reminder_secs, 0);
    }

    #[test]
    fn operations_cap_defaults_to_50_mib() {
        let defaults = parse("[logging]\nmax_file_bytes = 64\n", None).expect("config parses");
        assert!(defaults.logging.operations);
        assert_eq!(defaults.logging.operations_max_total_bytes, 52_428_800);
        assert_eq!(
            LoggingConfig::default().operations_max_total_bytes,
            52_428_800
        );

        let explicit = parse(
            "[logging]\noperations = false\noperations_max_total_bytes = 4096\n",
            None,
        )
        .expect("explicit operations keys parse");
        assert!(!explicit.logging.operations);
        assert_eq!(explicit.logging.operations_max_total_bytes, 4096);
    }

    #[test]
    fn logging_limits_are_validated() {
        let cases = [
            ("[logging]\nmax_file_bytes = 0\n", "logging.max_file_bytes"),
            (
                "[logging]\nmax_total_bytes = 0\n",
                "logging.max_total_bytes",
            ),
            (
                "[logging]\nmax_file_bytes = 200\nmax_total_bytes = 100\n",
                "logging.max_total_bytes",
            ),
        ];
        for (text, expected) in cases {
            let error = parse(text, None).expect_err("invalid logging limits must fail");
            assert!(error.to_string().contains(expected), "got: {error}");
        }
    }

    #[test]
    fn environment_overrides_take_precedence_without_process_mutation() {
        let mut cfg = parse(
            "[logging]\nmax_file_bytes = 80\nmax_total_bytes = 800\n\
             [watch]\nfailure_reminder_secs = 45\n",
            None,
        )
        .expect("baseline parses");
        let values = [
            ("HALLOUMINATE_LOG_MAX_FILE_BYTES", "64"),
            ("HALLOUMINATE_LOG_MAX_TOTAL_BYTES", "192"),
            ("HALLOUMINATE_WATCH_FAILURE_REMINDER_SECS", "0"),
        ];
        apply_env_overrides_with(&mut cfg, |name| {
            for (key, value) in values {
                if key == name {
                    return Some(std::ffi::OsString::from(value));
                }
            }
            None
        })
        .expect("valid environment overrides apply");

        assert_eq!(cfg.logging.max_file_bytes, 64);
        assert_eq!(cfg.logging.max_total_bytes, 192);
        assert_eq!(cfg.watch.failure_reminder_secs, 0);
    }

    #[test]
    fn invalid_environment_overrides_name_the_variable() {
        let names = [
            "HALLOUMINATE_LOG_MAX_FILE_BYTES",
            "HALLOUMINATE_LOG_MAX_TOTAL_BYTES",
            "HALLOUMINATE_WATCH_FAILURE_REMINDER_SECS",
        ];
        for invalid_name in names {
            let mut cfg = Config::default();
            let error = apply_env_overrides_with(&mut cfg, |name| {
                if name == invalid_name {
                    return Some(std::ffi::OsString::from("invalid"));
                }
                None
            })
            .expect_err("invalid environment override must fail");
            assert!(error.to_string().contains(invalid_name), "got: {error}");
        }
    }

    #[test]
    fn embeddings_default_is_on_snowflake_and_full_precision() {
        // The headline contract: dense embeddings are on by default, using the
        // snowflake arctic model, and quantization is off by default.
        let cfg = EmbeddingsConfig::default();
        assert!(cfg.enabled, "embeddings must default to enabled");
        assert!(!cfg.quantized, "quantization must default to off");
        assert_eq!(cfg.model, "snowflake/snowflake-arctic-embed-s");
    }

    #[test]
    fn idle_evict_secs_defaults_to_300() {
        assert_eq!(EmbeddingsConfig::default().idle_evict_secs, 300);
    }

    #[test]
    fn parse_idle_evict_secs_can_be_disabled_with_zero() {
        let cfg =
            parse("[embeddings]\nidle_evict_secs = 0\n", None).expect("idle_evict_secs = 0 parses");
        assert_eq!(cfg.embeddings.idle_evict_secs, 0);
    }

    #[test]
    fn parse_idle_evict_secs_custom_timeout() {
        let cfg = parse("[embeddings]\nidle_evict_secs = 600\n", None)
            .expect("idle_evict_secs = 600 parses");
        assert_eq!(cfg.embeddings.idle_evict_secs, 600);
    }

    #[test]
    fn daemon_idle_exit_secs_defaults_to_900() {
        assert_eq!(DaemonConfig::default().idle_exit_secs, 900);
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.daemon.idle_exit_secs, 900);
    }

    #[test]
    fn parse_daemon_idle_exit_secs_can_be_disabled_with_zero() {
        let cfg = parse("[daemon]\nidle_exit_secs = 0\n", None).expect("idle_exit_secs = 0 parses");
        assert_eq!(cfg.daemon.idle_exit_secs, 0);
    }

    #[test]
    fn parse_daemon_idle_exit_secs_custom_value() {
        let cfg =
            parse("[daemon]\nidle_exit_secs = 1800\n", None).expect("idle_exit_secs = 1800 parses");
        assert_eq!(cfg.daemon.idle_exit_secs, 1800);
    }

    #[test]
    fn daemon_maintenance_interval_secs_defaults_to_1800() {
        assert_eq!(DaemonConfig::default().maintenance_interval_secs, 1800);
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.daemon.maintenance_interval_secs, 1800);
    }

    #[test]
    fn parse_daemon_maintenance_interval_secs_can_be_disabled_with_zero() {
        let cfg = parse("[daemon]\nmaintenance_interval_secs = 0\n", None)
            .expect("maintenance_interval_secs = 0 parses");
        assert_eq!(cfg.daemon.maintenance_interval_secs, 0);
    }

    #[test]
    fn parse_daemon_maintenance_interval_secs_custom_value() {
        let cfg = parse("[daemon]\nmaintenance_interval_secs = 3600\n", None)
            .expect("maintenance_interval_secs = 3600 parses");
        assert_eq!(cfg.daemon.maintenance_interval_secs, 3600);
    }

    #[test]
    fn parse_rejects_debt_cache_ttl_at_or_above_hard_block_wait() {
        // A cache TTL >= the Hard block wait collapses the gate's early-unblock
        // re-probe (the poll loop sleeps straight to the deadline and only
        // probes once, at the deadline), so config load must reject the pairing
        // rather than silently degrade Hard-blocked mutations to full-wait.
        let err = parse(
            "[daemon]\nhard_block_wait_secs = 30\ndebt_cache_ttl_secs = 30\n",
            None,
        )
        .expect_err("ttl >= wait must fail validation");
        match err {
            HallouminateError::Config(msg) => {
                assert!(
                    msg.contains("debt_cache_ttl_secs") && msg.contains("hard_block_wait_secs"),
                    "must name both fields: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_zero_debt_cache_ttl_against_one_second_hard_block() {
        // `debt_cache_ttl_secs = 0` disables caching but the poll interval
        // floors at `max(0, 1) = 1s`, so paired with a 1s block wait the loop
        // still collapses to a single deadline probe. The check compares the
        // effective poll floor, not the raw TTL, so this must be rejected.
        let err = parse(
            "[daemon]\nhard_block_wait_secs = 1\ndebt_cache_ttl_secs = 0\n",
            None,
        )
        .expect_err("poll floor >= wait must fail validation even at ttl = 0");
        match err {
            HallouminateError::Config(msg) => {
                assert!(
                    msg.contains("poll interval") && msg.contains("hard_block_wait_secs"),
                    "must explain the poll-floor collapse: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_accepts_large_debt_cache_ttl_when_hard_block_disabled() {
        // `hard_block_wait_secs = 0` disables Hard blocking, so there is no
        // window to poll within and any cache TTL is admissible.
        let cfg = parse(
            "[daemon]\nhard_block_wait_secs = 0\ndebt_cache_ttl_secs = 60\n",
            None,
        )
        .expect("ttl above a disabled hard block parses");
        assert_eq!(cfg.daemon.hard_block_wait_secs, 0);
        assert_eq!(cfg.daemon.debt_cache_ttl_secs, 60);
    }

    #[test]
    fn daemon_config_new_thresholds_default_to_spec_values() {
        let cfg = DaemonConfig::default();
        assert_eq!(cfg.defer_bound_secs, 3600);
        assert_eq!(cfg.debt_soft_fragments, 100);
        assert_eq!(cfg.debt_hard_fragments, 500);
        assert_eq!(cfg.debt_soft_stale_versions, 50);
        assert_eq!(cfg.debt_hard_stale_versions, 250);
        assert_eq!(cfg.debt_version_ceiling, 2500);
        assert_eq!(cfg.debt_soft_stale_bytes, 268_435_456);
        assert_eq!(cfg.hard_block_wait_secs, 30);
        assert_eq!(cfg.debt_soft_delay_ms, 250);
        assert_eq!(cfg.debt_cache_ttl_secs, 5);
        assert_eq!(cfg.paced_slice_budget, 8);
        assert_eq!(cfg.paced_slice_sleep_ms, 500);
        assert_eq!(cfg.churn_warn_at, 10);
        assert_eq!(cfg.churn_act_at, 50);
        assert_eq!(cfg.restart_intensity_cap, 5);
        assert_eq!(cfg.restart_intensity_window_secs, 60);
        assert_eq!(cfg.watchdog_stall_secs, 300);
        assert_eq!(cfg.boot_backoff_floor_secs, 10);
        assert_eq!(cfg.boot_backoff_cap_secs, 300);

        let parsed = parse("", None).expect("empty config parses");
        assert_eq!(
            parsed.daemon, cfg,
            "an empty [daemon] section must fully default"
        );
    }

    #[test]
    fn parse_daemon_new_thresholds_override_round_trip() {
        let toml = r#"
[daemon]
defer_bound_secs = 1200
debt_soft_fragments = 200
debt_hard_fragments = 900
debt_soft_stale_versions = 75
debt_hard_stale_versions = 400
debt_version_ceiling = 4000
debt_soft_stale_bytes = 1048576
hard_block_wait_secs = 45
debt_soft_delay_ms = 100
debt_cache_ttl_secs = 10
paced_slice_budget = 4
paced_slice_sleep_ms = 250
churn_warn_at = 20
churn_act_at = 80
restart_intensity_cap = 3
restart_intensity_window_secs = 30
watchdog_stall_secs = 120
boot_backoff_floor_secs = 5
boot_backoff_cap_secs = 600
"#;
        let cfg = parse(toml, None).expect("daemon threshold overrides parse");
        assert_eq!(cfg.daemon.defer_bound_secs, 1200);
        assert_eq!(cfg.daemon.debt_soft_fragments, 200);
        assert_eq!(cfg.daemon.debt_hard_fragments, 900);
        assert_eq!(cfg.daemon.debt_soft_stale_versions, 75);
        assert_eq!(cfg.daemon.debt_hard_stale_versions, 400);
        assert_eq!(cfg.daemon.debt_version_ceiling, 4000);
        assert_eq!(cfg.daemon.debt_soft_stale_bytes, 1_048_576);
        assert_eq!(cfg.daemon.hard_block_wait_secs, 45);
        assert_eq!(cfg.daemon.debt_soft_delay_ms, 100);
        assert_eq!(cfg.daemon.debt_cache_ttl_secs, 10);
        assert_eq!(cfg.daemon.paced_slice_budget, 4);
        assert_eq!(cfg.daemon.paced_slice_sleep_ms, 250);
        assert_eq!(cfg.daemon.churn_warn_at, 20);
        assert_eq!(cfg.daemon.churn_act_at, 80);
        assert_eq!(cfg.daemon.restart_intensity_cap, 3);
        assert_eq!(cfg.daemon.restart_intensity_window_secs, 30);
        assert_eq!(cfg.daemon.watchdog_stall_secs, 120);
        assert_eq!(cfg.daemon.boot_backoff_floor_secs, 5);
        assert_eq!(cfg.daemon.boot_backoff_cap_secs, 600);
    }

    #[test]
    fn parse_embeddings_section_omitting_enabled_defaults_to_enabled() {
        let cfg = parse("[embeddings]\nmodel = \"BAAI/bge-small-en-v1.5\"\n", None)
            .expect("partial embeddings section parses");
        assert!(
            cfg.embeddings.enabled,
            "absent `enabled` must default to true, not false"
        );
    }

    #[test]
    fn parse_rejects_dropped_bare_bge_alias() {
        // The bare `bge-small-en-v1.5` alias was torched in Curd A. A config
        // using it now fails the unsupported-model gate at parse time; the
        // full `BAAI/bge-small-en-v1.5` id stays valid.
        let err = parse("[embeddings]\nmodel = \"bge-small-en-v1.5\"\n", None)
            .expect_err("bare bge alias must no longer parse");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("unsupported embedding model"), "got: {msg}");
                assert!(msg.contains("BAAI/bge-small-en-v1.5"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn default_embeddings_model_is_the_honest_snowflake_default() {
        // Pins the actual default behaviour: omitting `embeddings.model`
        // selects snowflake (ARCTIC_S_MODEL), and the honest-default alias
        // points at it. Guards against a regression that would reintroduce
        // the old lie where the const said bge but the default was snowflake.
        assert_eq!(
            EmbeddingsConfig::default().model,
            hallouminate_domain::embeddings::ARCTIC_S_MODEL
        );
        assert_eq!(
            DEFAULT_EMBED_MODEL,
            hallouminate_domain::embeddings::ARCTIC_S_MODEL
        );
        let cfg = parse("[embeddings]\nenabled = true\n", None).expect("partial parses");
        assert_eq!(
            cfg.embeddings.model,
            hallouminate_domain::embeddings::ARCTIC_S_MODEL
        );
    }

    #[test]
    fn parse_rejects_unknown_embedding_model_before_runtime_downloads() {
        let err = parse("[embeddings]\nmodel = \"clip-vit-b32\"\n", None)
            .expect_err("unsupported model must fail during config parse");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("unsupported embedding model"), "got: {msg}");
                assert!(msg.contains("BAAI/bge-small-en-v1.5"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_partial_search_section_uses_defaults_for_missing_fields() {
        let cfg = parse("[search]\ntop_files_default = 10\n", None).expect("partial search parses");
        assert_eq!(cfg.search.top_files_default, 10);
        assert_eq!(cfg.search.chunks_per_file_default, DEFAULT_CHUNKS_PER_FILE);
        assert_eq!(
            cfg.search.rerank_timeout_ms, DEFAULT_RERANK_TIMEOUT_MS,
            "omitted rerank_timeout_ms must default to 2000ms (#139)"
        );
        assert_eq!(
            cfg.search.limit_default, DEFAULT_LIMIT,
            "omitted limit_default must keep the historical 50-candidate pool"
        );
    }

    #[test]
    fn omitted_search_section_returns_five_files_and_two_chunks_per_file() {
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.search.top_files_default, 5);
        assert_eq!(cfg.search.chunks_per_file_default, 2);
        assert_eq!(cfg.search.limit_default, 50);
    }

    #[test]
    fn search_section_overrides_the_file_and_chunk_defaults() {
        let cfg = parse(
            "[search]\ntop_files_default = 10\nchunks_per_file_default = 3\n",
            None,
        )
        .expect("search overrides parse");
        assert_eq!(cfg.search.top_files_default, 10);
        assert_eq!(cfg.search.chunks_per_file_default, 3);
    }

    #[test]
    fn parse_limit_default_custom_value() {
        // The pool is configurable so a large corpus can retrieve deeper than
        // the fixed 50 that suits a small one.
        let cfg = parse("[search]\nlimit_default = 200\n", None).expect("parses");
        assert_eq!(cfg.search.limit_default, 200);
    }

    #[test]
    fn parse_rerank_timeout_ms_custom_value() {
        let cfg = parse("[search]\nrerank_timeout_ms = 500\n", None).expect("parses");
        assert_eq!(cfg.search.rerank_timeout_ms, 500);
    }

    #[test]
    fn parse_rejects_corpus_with_empty_name() {
        let err = parse("[[corpus]]\nname = \"\"\npaths = [\"/x\"]\n", None)
            .expect_err("empty corpus name");
        match err {
            HallouminateError::Config(msg) => assert!(msg.contains("empty name"), "got: {msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_corpus_with_no_paths() {
        let err = parse("[[corpus]]\nname = \"docs\"\n", None).expect_err("no paths");
        match err {
            HallouminateError::Config(msg) => assert!(msg.contains("no paths"), "got: {msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_repository_with_empty_name() {
        let err = parse("[[repository]]\nname = \"\"\npath = \"/r\"\n", None)
            .expect_err("empty repository name");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("empty name"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_repository_with_empty_path() {
        let err = parse("[[repository]]\nname = \"tern\"\npath = \"\"\n", None)
            .expect_err("empty repository path");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("empty path"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_repository_name_containing_colon() {
        let err = parse("[[repository]]\nname = \"bad:name\"\npath = \"/r\"\n", None)
            .expect_err("colon in repo name must surface during validate");
        match err {
            HallouminateError::Config(msg) => assert!(msg.contains("bad:name"), "got: {msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn effective_corpora_includes_repository_wiki_after_user_corpora() {
        let cfg = parse(
            r#"
[[corpus]]
name = "docs"
paths = ["/docs"]

[[repository]]
name = "tern"
path = "/repos/tern"
"#,
            None,
        )
        .expect("parses");
        let all = cfg.effective_corpora().expect("derive");
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "repo:tern:wiki"]);
    }

    #[test]
    fn effective_corpora_includes_repository_source_corpus_when_paths_set() {
        let cfg = parse(
            r#"
[[repository]]
name = "tern"
path = "/repos/tern"
corpus_paths = ["docs"]
"#,
            None,
        )
        .expect("parses");
        let all = cfg.effective_corpora().expect("derive");
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["repo:tern:wiki", "repo:tern:corpus"]);
        let source = &all[1];
        assert_eq!(
            source.paths,
            vec![
                PathBuf::from("/repos/tern")
                    .join("docs")
                    .display()
                    .to_string()
            ]
        );
    }

    #[test]
    fn parse_rejects_duplicate_user_corpus_shadowing_repository_wiki() {
        let err = parse(
            r#"
[[corpus]]
name = "repo:tern:wiki"
paths = ["/x"]

[[repository]]
name = "tern"
path = "/r"
"#,
            None,
        )
        .expect_err("duplicate must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("duplicate"), "got: {msg}");
                assert!(msg.contains("repo:tern:wiki"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_two_repositories_with_same_name_via_derived_corpus_collision() {
        // Two `[[repository]]` entries with the same name both derive
        // `repo:{name}:wiki`, so the second entry must surface as a
        // duplicate-name failure at config-load time — not at the first
        // daemon request that happens to enumerate corpora.
        let err = parse(
            r#"
[[repository]]
name = "tern"
path = "/r1"

[[repository]]
name = "tern"
path = "/r2"
"#,
            None,
        )
        .expect_err("two repos with the same name must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("duplicate"), "got: {msg}");
                assert!(msg.contains("repo:tern:wiki"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn load_xdg_with_explicit_missing_path_returns_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.toml");
        let cfg = load_xdg(Some(&missing)).expect("missing file → defaults");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_xdg_reads_file_from_explicit_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, SPEC_EXAMPLE).expect("write");
        let cfg = load_xdg(Some(&cfg_path)).expect("load");
        assert_eq!(cfg.corpora[0].name, "claude-config");
    }

    #[test]
    fn load_is_alias_for_load_xdg() {
        // The legacy `load` name stays as a thin alias for outside callers;
        // pin the equivalence so future renames notice the contract.
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, SPEC_EXAMPLE).expect("write");
        assert_eq!(
            load(Some(&cfg_path)).expect("load"),
            load_xdg(Some(&cfg_path)).expect("load_xdg"),
        );
    }

    #[test]
    fn parse_silently_ignores_legacy_fusion_fields() {
        // A user upgrading from the SQLite era may still have a config with
        // `[search].fusion`, `convex_alpha`, `rrf_k`. The restack removed the
        // knob; serde defaults to ignoring unknown fields, so the load must
        // succeed and the SearchConfig must come back as defaults rather than
        // failing with an "unknown field" error.
        let legacy = r#"
[search]
top_files_default       = 7
chunks_per_file_default = 2
fusion                  = "convex"
convex_alpha            = 0.65
rrf_k                   = 60
"#;
        let cfg = parse(legacy, None).expect("legacy config must still parse");
        assert_eq!(cfg.search.top_files_default, 7);
        assert_eq!(cfg.search.chunks_per_file_default, 2);
        assert_eq!(
            cfg.search,
            SearchConfig {
                top_files_default: 7,
                chunks_per_file_default: 2,
                limit_default: DEFAULT_LIMIT,
                crossencoder: None,
                rerank_timeout_ms: DEFAULT_RERANK_TIMEOUT_MS,
                cold_wait_ms: DEFAULT_COLD_WAIT_MS,
            },
            "SearchConfig must hold only the surviving fields"
        );
    }

    #[test]
    fn xdg_config_path_falls_back_to_dot_config_when_xdg_env_absent() {
        let path = xdg_config_path_from(None);
        assert!(
            path.ends_with(".config/hallouminate/config.toml"),
            "got {}",
            path.display()
        );
        assert!(path.is_absolute(), "tilde must expand: {}", path.display());
    }

    #[test]
    fn xdg_config_path_falls_back_when_xdg_env_is_empty_string() {
        // POSIX/XDG: an empty XDG_CONFIG_HOME is treated as unset.
        let path = xdg_config_path_from(Some(std::ffi::OsStr::new("")));
        assert!(
            path.ends_with(".config/hallouminate/config.toml"),
            "empty XDG_CONFIG_HOME must fall back; got {}",
            path.display()
        );
    }

    #[test]
    fn xdg_config_path_honors_custom_xdg_config_home() {
        // Regression for PR #7 Copilot review: the loader must honor a
        // custom XDG_CONFIG_HOME instead of always resolving to ~/.config.
        let custom = std::path::PathBuf::from("/var/tmp/custom-xdg");
        let path = xdg_config_path_from(Some(custom.as_os_str()));
        assert_eq!(path, custom.join("hallouminate").join("config.toml"));
    }

    #[test]
    fn load_xdg_missing_path_returns_defaults_without_error() {
        // A confirmed NotFound on an explicit path must still degrade to
        // defaults — the NotFound-only filter shouldn't regress this case.
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope.toml");
        let cfg = load_xdg(Some(&missing)).expect("missing -> defaults");
        assert_eq!(cfg, Config::default());
    }

    #[cfg(unix)]
    #[test]
    fn load_xdg_propagates_non_notfound_io_error() {
        // Regression for PR #7 Copilot review: a non-NotFound io error
        // (here: unreadable directory → EACCES on read_to_string) must
        // propagate as HallouminateError::Io, not silently default.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let unreadable = dir.path().join("locked");
        std::fs::create_dir(&unreadable).expect("mkdir");
        let cfg_path = unreadable.join("config.toml");
        std::fs::write(&cfg_path, "").expect("write");
        // 0o000 on parent dir → read of the file inside fails with EACCES.
        // root can bypass this; skip the assertion when running as root.
        let is_root = nix_getuid_is_zero();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
            .expect("chmod");
        let result = load_xdg(Some(&cfg_path));
        // Restore perms before any potential test failure unwind, so the
        // tempdir can be cleaned up.
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755));
        if is_root {
            return; // root reads through 0o000; the negative test is meaningless.
        }
        let err = result.expect_err("unreadable parent must surface an io error");
        match err {
            HallouminateError::Io(io) => {
                assert_ne!(
                    io.kind(),
                    std::io::ErrorKind::NotFound,
                    "must NOT classify as NotFound: {io}"
                );
            }
            other => panic!("expected HallouminateError::Io, got {other:?}"),
        }
    }

    #[cfg(unix)]
    fn nix_getuid_is_zero() -> bool {
        // Avoid a libc dep just for this; read /proc/self/status on Linux,
        // shell out to `id -u` everywhere else (macOS, BSDs). The test
        // tolerates either path failing — worst case we run the assertion
        // when we shouldn't, which only false-positives in CI containers
        // running as root, where the assertion is a no-op anyway.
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

    // ── discover_repo_config ────────────────────────────────────────────

    /// Canonicalize a tempdir so comparisons survive macOS's `/var → /private/var`
    /// symlink. Without this, paths returned by the walker may not equal-string
    /// the path we built locally even though they point at the same inode.
    fn canon(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    fn write_repo_config(dir: &Path, body: &str) -> PathBuf {
        let cfg_dir = dir.join(".hallouminate");
        std::fs::create_dir_all(&cfg_dir).expect("mkdir .hallouminate");
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(&cfg_path, body).expect("write repo config");
        cfg_path
    }

    #[test]
    fn discover_repo_config_finds_at_cwd_itself() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        let expected = write_repo_config(&root, "");
        let found = discover_repo_config(&root)
            .expect("found at cwd")
            .expect("config present");
        assert_eq!(canon(&found), canon(&expected));
    }

    #[test]
    fn discover_repo_config_finds_at_ancestor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        let expected = write_repo_config(&root, "");
        let nested = root.join("a").join("b").join("c");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        let found = discover_repo_config(&nested)
            .expect("walked up to ancestor")
            .expect("config present");
        assert_eq!(canon(&found), canon(&expected));
    }

    #[test]
    fn discover_repo_config_stops_at_git_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        std::fs::create_dir(root.join(".git")).expect("mkdir .git");
        let nested = root.join("src");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        let err = discover_repo_config(&nested).expect_err("stop at repo root");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
                // The CWD we walked from must appear in the error so a user can
                // tell at a glance which directory failed to resolve.
                assert!(msg.contains(&nested.display().to_string()), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn discover_repo_config_not_configured_error_is_terminal_with_guidance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        std::fs::create_dir(root.join(".git")).expect("mkdir .git");
        let nested = root.join("src");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        let err = discover_repo_config(&nested).expect_err("stop at repo root");
        match err {
            HallouminateError::Config(msg) => {
                let expected = format!(
                    "{REPO_NOT_CONFIGURED_PREFIX} (searched up from {}; stopped at repo \
                     root {}). Grounding is unavailable here — skip it, or onboard by \
                     creating .hallouminate/config.toml with a [[repository]] entry.",
                    nested.display(),
                    root.display(),
                );
                assert_eq!(msg, expected);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn not_configured_prefix_is_the_stable_machine_contract() {
        assert_eq!(
            REPO_NOT_CONFIGURED_PREFIX,
            "hallouminate: not configured for this repo"
        );
    }

    #[test]
    fn discover_repo_config_treats_git_file_as_repo_boundary() {
        // A `.git` *file* whose gitdir pointer does NOT contain `/worktrees/`
        // (i.e. not a linked worktree — could be an old-style external gitdir or
        // a bare repo) must still stop the walk with a hard error.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = canon(dir.path());
        std::fs::write(root.join(".git"), "gitdir: /elsewhere\n").expect("write .git file");
        let err = discover_repo_config(&root).expect_err("non-worktree git file stops walk");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn discover_repo_config_worktree_resolves_to_main_checkout() {
        // A linked worktree's `.git` file contains `gitdir: <main>/.git/worktrees/<name>`.
        // Discovery must hop to the main checkout root and find the config there
        // rather than hard-erroring at the worktree boundary.
        //
        // Layout:
        //   <tmpdir>/main-repo/.hallouminate/config.toml  ← the config
        //   <tmpdir>/main-repo/.git/                      ← main gitdir (directory)
        //   <tmpdir>/main-repo/.git/worktrees/wt1/        ← per-worktree dir
        //   <tmpdir>/wt1/                                 ← linked worktree
        //   <tmpdir>/wt1/.git                             ← file: "gitdir: .../worktrees/wt1"
        let outer = tempfile::tempdir().expect("tempdir");
        let outer = canon(outer.path());

        // Main checkout
        let main_repo = outer.join("main-repo");
        let main_gitdir = main_repo.join(".git");
        let worktrees_dir = main_gitdir.join("worktrees").join("wt1");
        std::fs::create_dir_all(&worktrees_dir).expect("mkdir worktrees/wt1");
        write_repo_config(&main_repo, "");

        // Linked worktree root
        let wt = outer.join("wt1");
        std::fs::create_dir_all(&wt).expect("mkdir wt1");
        let gitdir_ptr = format!("gitdir: {}\n", worktrees_dir.display());
        std::fs::write(wt.join(".git"), &gitdir_ptr).expect("write worktree .git file");

        let found = discover_repo_config(&wt)
            .expect("worktree discovery must not error")
            .expect("config must be found in main checkout");
        let expected = main_repo.join(".hallouminate").join("config.toml");
        assert_eq!(canon(&found), canon(&expected), "resolved to wrong path");
    }

    #[test]
    fn discover_repo_config_submodule_git_file_does_not_hop() {
        // A submodule's `.git` file contains `gitdir: <super>/.git/modules/<name>` —
        // no `/worktrees/` segment. Discovery must NOT hop; it must hard-error at
        // the submodule boundary (no .hallouminate/config.toml present).
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        // Super-repo gitdir lives separately; the submodule's `.git` file points there.
        let super_modules = outer.join("super-git").join("modules").join("sub");
        std::fs::create_dir_all(&super_modules).expect("mkdir modules/sub");
        // The submodule root has a `.git` file (not a directory) pointing at modules/sub.
        let sub_root = outer.join("sub-root");
        std::fs::create_dir_all(&sub_root).expect("mkdir sub-root");
        let gitdir_ptr = format!("gitdir: {}\n", super_modules.display());
        std::fs::write(sub_root.join(".git"), &gitdir_ptr).expect("write submodule .git file");
        let err = discover_repo_config(&sub_root).expect_err("submodule git file must stop walk");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn discover_repo_config_relative_gitdir_pointer_resolves_to_main_checkout() {
        // `git worktree add --relative-paths` (or `extensions.relativeWorktrees = true`)
        // writes a RELATIVE `gitdir:` pointer in the worktree's `.git` file, e.g.
        // `gitdir: ../../.git/worktrees/wt1`. Discovery must resolve that pointer
        // against the worktree root (not the process cwd) and still hop to the
        // main checkout root where the config lives.
        //
        // Layout:
        //   <tmpdir>/main-repo/.hallouminate/config.toml  ← the config
        //   <tmpdir>/main-repo/.git/                      ← main gitdir (directory)
        //   <tmpdir>/main-repo/.git/worktrees/wt1/        ← per-worktree dir
        //   <tmpdir>/wt1/                                 ← linked worktree
        //   <tmpdir>/wt1/.git                             ← file: "gitdir: ../../main-repo/.git/worktrees/wt1"
        let outer = tempfile::tempdir().expect("tempdir");
        let outer = canon(outer.path());

        let main_repo = outer.join("main-repo");
        let main_gitdir = main_repo.join(".git");
        let worktrees_dir = main_gitdir.join("worktrees").join("wt1");
        std::fs::create_dir_all(&worktrees_dir).expect("mkdir worktrees/wt1");
        write_repo_config(&main_repo, "");

        let wt = outer.join("wt1");
        std::fs::create_dir_all(&wt).expect("mkdir wt1");
        // Relative pointer: from <tmpdir>/wt1/.git → <tmpdir>/main-repo/.git/worktrees/wt1
        let gitdir_ptr = "gitdir: ../main-repo/.git/worktrees/wt1\n";
        std::fs::write(wt.join(".git"), gitdir_ptr).expect("write worktree .git file");

        let found = discover_repo_config(&wt)
            .expect("relative-pointer worktree discovery must not error")
            .expect("config must be found in main checkout");
        let expected = main_repo.join(".hallouminate").join("config.toml");
        assert_eq!(
            canon(&found),
            canon(&expected),
            "relative pointer resolved to wrong path"
        );
    }

    #[test]
    fn discover_repo_config_worktrees_dir_name_in_superproject_does_not_hop() {
        // Structural guard for Finding 2: a superproject whose checkout lives
        // inside a directory literally named "worktrees" must NOT be treated as
        // a linked-worktree hop. A submodule pointer such as
        // `gitdir: /home/me/worktrees/.git/modules/sub` contains "worktrees"
        // as a path component, but it is NOT immediately preceded by ".git", so
        // it must fall through to the hard-error branch (no hop).
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        // A directory literally named "worktrees" hosts the superproject's gitdir.
        // The submodule pointer points at modules/sub inside it.
        let super_git = outer
            .join("worktrees")
            .join(".git")
            .join("modules")
            .join("sub");
        std::fs::create_dir_all(&super_git).expect("mkdir worktrees/.git/modules/sub");
        let sub_root = outer.join("sub-root");
        std::fs::create_dir_all(&sub_root).expect("mkdir sub-root");
        let gitdir_ptr = format!("gitdir: {}\n", super_git.display());
        std::fs::write(sub_root.join(".git"), &gitdir_ptr).expect("write submodule .git file");
        // Must NOT hop — must hard-error at the submodule boundary.
        let err = discover_repo_config(&sub_root)
            .expect_err("superproject-in-worktrees-dir submodule must stop walk");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn discover_repo_config_relative_cwd_resolves_against_current_dir() {
        // The relative-cwd normalization fix: a relative `cwd` must be joined
        // against the base directory (`std::env::current_dir()` in production)
        // before walking, so `Path::parent()` walks reach the real filesystem
        // root rather than bottoming out at the empty path.
        //
        // This is asserted hermetically against a controlled, config-free base
        // dir rather than the process' real working directory. This repo ships
        // its own committed `.hallouminate/config.toml`, so normalizing a
        // relative input against the *real* cwd would make the walk find that
        // config and return Ok before the normalization behavior could be
        // observed. Driving the normalization through `absolutize_cwd` with a
        // tempdir base isolates the relative→absolute join from repo-root
        // config discovery while still asserting exactly the join the
        // production path performs.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = canon(dir.path());

        let rel = Path::new("nested/leaf");
        // The relative input, normalized against the base, must equal the
        // absolute path you'd get by joining the base yourself. This is the
        // contract `discover_repo_config` relies on so a relative cwd ascends
        // the same parent chain as its absolute equivalent.
        let normalized = absolutize_cwd(rel, &base);
        assert_eq!(
            normalized,
            base.join(rel),
            "a relative cwd must resolve by joining against the base dir",
        );
        assert!(
            normalized.is_absolute(),
            "normalization against an absolute base must yield an absolute path \
             so the walk reaches the real filesystem root, not the empty component",
        );

        // End-to-end against the absolute, normalized path: walking it must
        // ascend a real parent chain and bottom out at a boundary — either the
        // filesystem-root exhaust branch (`Ok(None)` soft-fallback, the base
        // tempdir has no `.git` and no `.hallouminate/config.toml` ancestor) or
        // a `.git` boundary in an unusual CI sandbox (`Err`). This is the
        // regression the fix guards: before normalization, a relative cwd's
        // `Path::parent()` walk bottomed out at the empty component, which would
        // surface as a (misleading) filesystem-root result without ascending to
        // the real root. What it must NOT do is find a config.
        match discover_repo_config(&normalized) {
            Ok(None) => {}
            Err(HallouminateError::Config(m)) => {
                assert!(
                    m.contains("stopped at repo root"),
                    "the only non-fallback outcome here is a `.git` boundary; got: {m}",
                );
            }
            other => panic!("normalized relative input must not find a config: {other:?}"),
        }
    }

    #[test]
    fn discover_repo_config_soft_falls_back_walking_past_no_git_no_config() {
        // A subtree with no `.git` and no `.hallouminate/config.toml` anywhere
        // up to the filesystem root must soft-fall-back (`Ok(None)`) rather than
        // error — there is no repo context to be strict about, and erroring
        // would strand the baseline-declared corpora (issue #102). We can't
        // realistically test "all the way to /" so simulate by walking from a
        // tempdir whose ancestors are guaranteed not to host
        // `.hallouminate/config.toml` (the system tmp tree).
        let dir = tempfile::tempdir().expect("tempdir");
        // The system tmp dir on macOS *might* have a `.git` ancestor in weird
        // CI sandboxes; that path is the still-strict `.git`-boundary error.
        let cwd = canon(dir.path());
        match discover_repo_config(&cwd) {
            // The expected outcome: no `.git` boundary, so baseline-only.
            Ok(None) => {}
            // Unusual CI sandbox with a `.git` ancestor: still a hard error.
            Err(HallouminateError::Config(msg)) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
            }
            Ok(Some(p)) => panic!("did not expect to find a config; got {}", p.display()),
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    // ── load_repo_layer ─────────────────────────────────────────────────

    #[test]
    fn load_repo_layer_resolves_relative_paths_against_repo_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        let cfg = r#"
[[corpus]]
name = "docs"
paths = ["docs", "specs/cur"]

[[repository]]
name = "self"
path = "."
corpus_paths = ["sub/docs"]
"#;
        let cfg_path = write_repo_config(&repo_root, cfg);

        let parsed = load_repo_layer(&cfg_path, &[]).expect("load_repo_layer").0;
        // Repo-layer relative paths are resolved against the repo root
        // (the parent of `.hallouminate/`), not against `.hallouminate/`
        // itself. This matches user intuition: `paths = ["docs"]` written
        // in `.hallouminate/config.toml` means `<repo>/docs`.
        let base = &repo_root;

        assert_eq!(
            parsed.corpora[0].paths,
            vec![
                base.join("docs").to_string_lossy().into_owned(),
                base.join("specs/cur").to_string_lossy().into_owned(),
            ]
        );
        // Repository `path = "."` resolves to the repo root itself, so
        // `wiki_directory` lands at `<repo>/.hallouminate/wiki` (no double
        // `.hallouminate/`).
        assert_eq!(
            parsed.repositories[0].path,
            base.join(".").to_string_lossy().into_owned(),
        );
        assert_eq!(
            parsed.repositories[0].corpus_paths,
            vec![base.join("sub/docs").to_string_lossy().into_owned()],
        );
    }

    #[test]
    fn load_repo_layer_preserves_absolute_paths_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        let cfg = r#"
[[corpus]]
name = "abs"
paths = ["/abs/docs"]

[[repository]]
name = "absrepo"
path = "/abs/repo"
corpus_paths = ["/abs/repo/docs"]
"#;
        let prefix = if cfg!(windows) { "C:" } else { "" };
        let cfg = cfg.replace("/abs", &format!("{prefix}/abs"));
        let cfg_path = write_repo_config(&repo_root, &cfg);
        let allowed = vec![format!("{prefix}/abs")];
        let parsed = load_repo_layer(&cfg_path, &allowed)
            .expect("load_repo_layer")
            .0;

        assert_eq!(parsed.corpora[0].paths, vec![format!("{prefix}/abs/docs")]);
        assert_eq!(parsed.repositories[0].path, format!("{prefix}/abs/repo"));
        assert_eq!(
            parsed.repositories[0].corpus_paths,
            vec![format!("{prefix}/abs/repo/docs")],
        );
    }

    #[test]
    fn load_repo_layer_preserves_tilde_paths_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        let cfg = r#"
[[corpus]]
name = "home"
paths = ["~/docs"]

[[repository]]
name = "homerepo"
path = "~/repo"
corpus_paths = ["~/repo/docs"]
"#;
        let cfg_path = write_repo_config(&repo_root, cfg);
        let allowed = vec!["~".to_string()];
        let parsed = load_repo_layer(&cfg_path, &allowed)
            .expect("load_repo_layer")
            .0;

        // Tilde expansion happens at consumption time via `expand_tilde`;
        // the loader must NOT rewrite tilde-prefixed strings.
        assert_eq!(parsed.corpora[0].paths, vec!["~/docs".to_string()]);
        assert_eq!(parsed.repositories[0].path, "~/repo");
        assert_eq!(
            parsed.repositories[0].corpus_paths,
            vec!["~/repo/docs".to_string()],
        );
    }

    // ── merge_layers ────────────────────────────────────────────────────

    #[test]
    fn merge_layers_appends_repo_corpora_after_baseline() {
        let baseline = parse(
            r#"
[[corpus]]
name = "global"
paths = ["/global"]
"#,
            None,
        )
        .expect("baseline parses");
        let repo = parse(
            r#"
[[corpus]]
name = "local"
paths = ["/local"]
"#,
            None,
        )
        .expect("repo parses");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        let names: Vec<&str> = merged.corpora.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["global", "local"]);
    }

    #[test]
    fn local_corpus_inheritance_defaults_to_true() {
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg, Config::default());
        assert!(cfg.inherit_global_corpora);

        let baseline = parse("inherit_global_corpora = false", None).expect("baseline parses");
        let repo = parse("", None).expect("repo parses");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert!(merged.inherit_global_corpora);
    }

    #[test]
    fn local_false_excludes_baseline_corpora_and_repositories() {
        let baseline = parse(
            "[[corpus]]\nname = \"global\"\npaths = [\"/global\"]\n[[repository]]\nname = \"base\"\npath = \"/base\"\n[embeddings]\ncache_dir = \"/cache\"\n",
            None,
        )
        .expect("baseline parses");
        let repo = parse(
            "inherit_global_corpora = false\n[[corpus]]\nname = \"local\"\npaths = [\"/local\"]\n[[repository]]\nname = \"local-repo\"\npath = \"/local-repo\"\n",
            None,
        )
        .expect("repo parses");

        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.corpora.len(), 1);
        assert_eq!(merged.corpora[0].name, "local");
        assert_eq!(merged.repositories.len(), 1);
        assert_eq!(merged.repositories[0].name, "local-repo");
        assert_eq!(merged.embeddings.cache_dir, "/cache");
        assert!(!merged.inherit_global_corpora);
        assert!(baseline.inherit_global_corpora);
        assert_eq!(baseline.corpora[0].name, "global");
        assert_eq!(baseline.repositories[0].name, "base");
    }

    #[test]
    fn plain_baseline_corpus_needs_no_global_wiki() {
        let baseline = parse(
            "[[corpus]]\nname = \"shared-docs\"\npaths = [\"/shared-docs\"]\n",
            None,
        )
        .expect("plain baseline corpus parses without a wiki");
        let effective = baseline
            .effective_corpora()
            .expect("derive effective corpora");
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].name, "shared-docs");
    }
    #[test]
    fn local_true_preserves_baseline_corpora_and_repositories() {
        let baseline = parse(
            "[[corpus]]\nname = \"global\"\npaths = [\"/global\"]\n[[repository]]\nname = \"base\"\npath = \"/base\"\n",
            None,
        )
        .expect("baseline parses");
        let repo = parse("inherit_global_corpora = true", None).expect("repo parses");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.corpora.len(), 1);
        assert_eq!(merged.corpora[0].name, "global");
        assert_eq!(merged.repositories.len(), 1);
        assert_eq!(merged.repositories[0].name, "base");
    }

    #[test]
    fn merge_layers_appends_repo_repositories_after_baseline() {
        let baseline = parse(
            r#"
[[repository]]
name = "a"
path = "/a"
"#,
            None,
        )
        .expect("baseline parses");
        let repo = parse(
            r#"
[[repository]]
name = "b"
path = "/b"
"#,
            None,
        )
        .expect("repo parses");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        let names: Vec<&str> = merged
            .repositories
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn merge_layers_uses_baseline_scalar_when_repo_left_default() {
        let baseline = parse("[search]\ntop_files_default = 20\n", None).expect("baseline");
        let repo = parse("", None).expect("repo default");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.search.top_files_default, 20);
    }

    #[test]
    fn merge_layers_idle_evict_secs_propagates_baseline_value_over_repo_default() {
        // Regression trap: if the merge_scalar call for idle_evict_secs is
        // removed and the field is hardcoded to its default, this fails.
        let baseline = parse("[embeddings]\nidle_evict_secs = 600\n", None).expect("baseline");
        let repo = parse("", None).expect("repo default");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.embeddings.idle_evict_secs, 600);
    }

    #[test]
    fn merge_layers_rerank_timeout_ms_propagates_repo_value_over_baseline_default() {
        // Regression trap (#139): if the merge_scalar call for
        // rerank_timeout_ms is removed and the field is hardcoded to its
        // default, this fails.
        let baseline = parse("", None).expect("baseline default");
        let repo = parse("[search]\nrerank_timeout_ms = 500\n", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.search.rerank_timeout_ms, 500);
    }

    #[test]
    fn merge_layers_daemon_idle_exit_secs_propagates_baseline_over_repo_default() {
        // Regression trap: if the merge_scalar call for daemon.idle_exit_secs
        // is removed and the field is hardcoded to its default, this fails.
        let baseline = parse("[daemon]\nidle_exit_secs = 1800\n", None).expect("baseline");
        let repo = parse("", None).expect("repo default");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.daemon.idle_exit_secs, 1800);
    }

    #[test]
    fn merge_layers_daemon_maintenance_interval_secs_propagates_baseline_over_repo_default() {
        // Regression trap: if the merge_scalar call for
        // daemon.maintenance_interval_secs is removed and the field is
        // hardcoded to its default, this fails.
        let baseline =
            parse("[daemon]\nmaintenance_interval_secs = 3600\n", None).expect("baseline");
        let repo = parse("", None).expect("repo default");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.daemon.maintenance_interval_secs, 3600);
    }

    #[test]
    fn merge_layers_uses_repo_scalar_when_baseline_left_default() {
        let baseline = parse("", None).expect("baseline default");
        let repo = parse("[search]\ntop_files_default = 30\n", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.search.top_files_default, 30);
    }

    #[test]
    fn merge_layers_accepts_both_sides_explicit_equal() {
        let cfg = "[embeddings]\nmodel = \"BAAI/bge-small-en-v1.5\"\ncache_dir = \"/shared\"\n";
        let baseline = parse(cfg, None).expect("baseline");
        let repo = parse(cfg, None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.embeddings.cache_dir, "/shared");
        assert_eq!(merged.embeddings.model, "BAAI/bge-small-en-v1.5");
    }

    #[test]
    fn merge_layers_fails_on_scalar_conflict_with_field_name_in_message() {
        // AC #7: scalar conflict produces HallouminateError::Config naming
        // the field. We assert on `embeddings.cache_dir` because both layers
        // can set it to genuinely different non-default values without
        // running into the `canonical_model_name` normalization that would
        // collapse two "different" model strings.
        let baseline = parse("[embeddings]\ncache_dir = \"/a\"\n", None).expect("baseline");
        let repo = parse("[embeddings]\ncache_dir = \"/b\"\n", None).expect("repo");
        let err = merge_layers(&baseline, &repo).expect_err("conflict must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("embeddings.cache_dir"), "got: {msg}");
                assert!(msg.contains("\"/a\""), "got: {msg}");
                assert!(msg.contains("\"/b\""), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn merge_layers_conflict_names_both_source_paths_when_supplied() {
        // The internal `merge_layers_with_sources` carries source paths so
        // `resolve_for_cwd` can produce a richer error. Pin both paths in
        // the message — AC #7 wants this for the user-facing flow.
        let baseline = parse("[embeddings]\ncache_dir = \"/a\"\n", None).expect("baseline");
        let repo = parse("[embeddings]\ncache_dir = \"/b\"\n", None).expect("repo");
        let xdg = Path::new("/etc/hallouminate/config.toml");
        let repo_p = Path::new("/work/.hallouminate/config.toml");
        let err = merge_layers_with_sources(&baseline, &repo, Some(xdg), Some(repo_p))
            .expect_err("conflict must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("/etc/hallouminate/config.toml"), "got: {msg}");
                assert!(
                    msg.contains("/work/.hallouminate/config.toml"),
                    "got: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn merge_layers_fails_fast_on_non_default_repo_logging_naming_repo_path() {
        let baseline = Config::default();
        let repo = parse("[logging]\nmax_file_bytes = 1024\n", None).expect("repo");
        let repo_p = Path::new("/work/.hallouminate/config.toml");
        let err = merge_layers_with_sources(&baseline, &repo, None, Some(repo_p))
            .expect_err("non-default repo [logging] must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("logging"), "got: {msg}");
                assert!(
                    msg.contains("/work/.hallouminate/config.toml"),
                    "got: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn repo_layer_operations_keys_are_rejected() {
        let baseline = Config::default();
        let repo_p = Path::new("/work/.hallouminate/config.toml");
        for text in [
            "[logging]\noperations = false\n",
            "[logging]\noperations_max_total_bytes = 1024\n",
        ] {
            let repo = parse(text, None).expect("repo");
            let err = merge_layers_with_sources(&baseline, &repo, None, Some(repo_p))
                .expect_err("repo [logging] operations keys must fail");
            match err {
                HallouminateError::Config(msg) => {
                    assert!(
                        msg.contains("[logging] is baseline-owned"),
                        "{text}: got {msg}"
                    );
                    assert!(
                        msg.contains("/work/.hallouminate/config.toml"),
                        "{text}: got {msg}"
                    );
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn merge_layers_allows_default_repo_logging_and_keeps_baseline() {
        let mut baseline = Config::default();
        baseline.logging.max_file_bytes = 2048;
        let repo = parse("", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("default repo logging must merge");
        assert_eq!(merged.logging, baseline.logging);
    }

    #[test]
    fn reconcile_interval_secs_defaults_to_sixty_when_omitted() {
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.watch.reconcile_interval_secs, None);
        assert_eq!(cfg.watch.effective_reconcile_interval_secs(), 60);
    }

    #[test]
    fn cold_wait_ms_defaults_to_ten_thousand_when_omitted() {
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.search.cold_wait_ms, 10_000);
    }

    #[test]
    fn cold_wait_ms_set_value_is_honored_and_repo_sets_over_default_baseline() {
        let baseline = parse("[search]\ncold_wait_ms = 2500\n", None).expect("baseline");
        assert_eq!(baseline.search.cold_wait_ms, 2500);
        let default_baseline = parse("", None).expect("default baseline");
        let repo = parse("[search]\ncold_wait_ms = 100\n", None).expect("repo");
        let merged = merge_layers(&default_baseline, &repo).expect("merge");
        assert_eq!(merged.search.cold_wait_ms, 100);
        let conflict = merge_layers(&baseline, &repo).expect_err("two non-default values conflict");
        match conflict {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("search.cold_wait_ms"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn cold_wait_ms_above_cap_is_rejected() {
        let err = parse("[search]\ncold_wait_ms = 60001\n", None)
            .expect_err("cold_wait_ms above the cap must be rejected");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("search.cold_wait_ms"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        parse("[search]\ncold_wait_ms = 60000\n", None).expect("cap itself is valid");
    }

    #[test]
    fn catch_up_concurrency_defaults_to_four_when_omitted() {
        let cfg = parse("", None).expect("empty config parses");
        assert_eq!(cfg.watch.catch_up_concurrency, None);
        assert_eq!(cfg.watch.effective_catch_up_concurrency(), 4);
    }

    #[test]
    fn catch_up_concurrency_set_value_is_honored_and_repo_omission_inherits() {
        let baseline = parse("[watch]\ncatch_up_concurrency = 8\n", None).expect("baseline");
        let repo = parse("", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.watch.effective_catch_up_concurrency(), 8);
    }

    #[test]
    fn catch_up_concurrency_repo_override_is_a_conflict() {
        let baseline = parse("[watch]\ncatch_up_concurrency = 8\n", None).expect("baseline");
        let repo = parse("[watch]\ncatch_up_concurrency = 2\n", None).expect("repo");
        let err = merge_layers(&baseline, &repo).expect_err("repo override must conflict");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("watch.catch_up_concurrency"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn catch_up_concurrency_zero_is_rejected() {
        let err = parse("[watch]\ncatch_up_concurrency = 0\n", None)
            .expect_err("zero catch_up_concurrency must be rejected");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("watch.catch_up_concurrency"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn catch_up_concurrency_above_cap_is_rejected() {
        let over = MAX_CATCH_UP_CONCURRENCY + 1;
        let err = parse(&format!("[watch]\ncatch_up_concurrency = {over}\n"), None)
            .expect_err("oversized catch_up_concurrency must be rejected");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("watch.catch_up_concurrency"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let at_cap = MAX_CATCH_UP_CONCURRENCY;
        parse(&format!("[watch]\ncatch_up_concurrency = {at_cap}\n"), None)
            .expect("the cap itself is accepted");
    }

    #[test]
    fn full_scan_interval_secs_is_a_positive_baseline_setting() {
        let default = parse("", None).expect("empty config parses");
        assert_eq!(default.watch.effective_full_scan_interval_secs(), 900);

        let baseline = parse("[watch]\nfull_scan_interval_secs = 120\n", None).expect("baseline");
        let merged = merge_layers(&baseline, &default).expect("merge");
        assert_eq!(merged.watch.effective_full_scan_interval_secs(), 120);

        let repo = parse("[watch]\nfull_scan_interval_secs = 60\n", None).expect("repo");
        for (case, error) in [
            ("override", merge_layers(&baseline, &repo).err()),
            (
                "zero",
                parse("[watch]\nfull_scan_interval_secs = 0\n", None).err(),
            ),
        ] {
            let message = error.expect(case).to_string();
            assert!(
                message.contains("watch.full_scan_interval_secs"),
                "{case}: {message}"
            );
        }
    }

    #[test]
    fn reconcile_interval_secs_zero_is_rejected() {
        let err = parse("[watch]\nreconcile_interval_secs = 0\n", None)
            .expect_err("zero reconcile_interval_secs must be rejected");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("watch.reconcile_interval_secs"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn reconcile_interval_secs_repo_omission_inherits_non_default_baseline() {
        let baseline = parse("[watch]\nreconcile_interval_secs = 120\n", None).expect("baseline");
        let repo = parse("", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.watch.effective_reconcile_interval_secs(), 120);
    }

    #[test]
    fn reconcile_interval_secs_repo_equal_to_non_default_baseline_is_not_an_override() {
        let baseline = parse("[watch]\nreconcile_interval_secs = 120\n", None).expect("baseline");
        let repo = parse("[watch]\nreconcile_interval_secs = 120\n", None).expect("repo");
        let merged = merge_layers(&baseline, &repo).expect("merge");
        assert_eq!(merged.watch.effective_reconcile_interval_secs(), 120);
    }

    /// Shared assertion for the `reconcile_interval_secs` repo/baseline
    /// conflict cases below: any unequal `(baseline, repo)` pair must reject
    /// with both values and both source paths named in the error.
    fn assert_reconcile_interval_secs_conflict(baseline_toml: &str, repo_toml: &str) {
        let baseline = parse(baseline_toml, None).expect("baseline");
        let repo = parse(repo_toml, None).expect("repo");
        let xdg = Path::new("/etc/hallouminate/config.toml");
        let repo_p = Path::new("/work/.hallouminate/config.toml");
        let err = merge_layers_with_sources(&baseline, &repo, Some(xdg), Some(repo_p))
            .expect_err("unequal reconcile_interval_secs must conflict");
        let HallouminateError::Config(msg) = err else {
            panic!("unexpected error: {err:?}");
        };
        assert!(msg.contains("watch.reconcile_interval_secs"), "got: {msg}");
        assert!(
            msg.contains(
                &baseline
                    .watch
                    .effective_reconcile_interval_secs()
                    .to_string()
            ),
            "got: {msg}"
        );
        assert!(
            msg.contains(&repo.watch.effective_reconcile_interval_secs().to_string()),
            "got: {msg}"
        );
        assert!(msg.contains("/etc/hallouminate/config.toml"), "got: {msg}");
        assert!(
            msg.contains("/work/.hallouminate/config.toml"),
            "got: {msg}"
        );
    }

    #[test]
    fn reconcile_interval_secs_repo_conflicts() {
        let cases: [(&str, &str); 3] = [
            (
                "[watch]\nreconcile_interval_secs = 120\n",
                "[watch]\nreconcile_interval_secs = 30\n",
            ),
            ("", "[watch]\nreconcile_interval_secs = 30\n"),
            (
                "[watch]\nreconcile_interval_secs = 120\n",
                "[watch]\nreconcile_interval_secs = 60\n",
            ),
        ];
        for (baseline_toml, repo_toml) in cases {
            assert_reconcile_interval_secs_conflict(baseline_toml, repo_toml);
        }
    }

    // ── resolve_for_cwd ─────────────────────────────────────────────────

    #[test]
    fn resolve_for_cwd_walks_finds_and_merges_repo_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        write_repo_config(
            &repo_root,
            r#"
[[corpus]]
name = "repo-docs"
paths = ["docs"]
"#,
        );
        let baseline = parse(
            r#"
[[corpus]]
name = "global"
paths = ["/g"]
"#,
            None,
        )
        .expect("baseline");

        let nested = repo_root.join("src").join("inner");
        std::fs::create_dir_all(&nested).expect("mkdir nested");

        let xdg = PathBuf::from("/etc/hallouminate/config.toml");
        let (effective, layers) = resolve_for_cwd(&baseline, &nested, Some(&xdg)).expect("resolve");

        let names: Vec<&str> = effective.corpora.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["global", "repo-docs"]);
        assert_eq!(layers.xdg_path, Some(xdg));
        let repo_path = layers.repo_path.expect("repo config discovered");
        assert_eq!(
            canon(&repo_path),
            canon(&repo_root.join(".hallouminate").join("config.toml")),
        );
    }

    #[test]
    fn resolve_for_cwd_with_repository_dot_path_derives_corpora_against_repo_root() {
        // AC #8: `[[repository]] name="X" path="."` must derive
        // `repo:X:wiki` and `repo:X:corpus` with paths resolved against the
        // repo root (the parent of `.hallouminate/`, i.e. the directory the
        // user `cd`s into).
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        write_repo_config(
            &repo_root,
            r#"
[[repository]]
name = "X"
path = "."
corpus_paths = ["docs"]
"#,
        );

        let baseline = Config::default();
        let (effective, _layers) = resolve_for_cwd(&baseline, &repo_root, None).expect("resolve");

        let all = effective.effective_corpora().expect("derive corpora");
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["repo:X:wiki", "repo:X:corpus"]);

        // The wiki corpus resolves under the repo root — no double
        // `.hallouminate/.hallouminate/` segment.
        let wiki_expected = repo_root
            .join(".")
            .join(".hallouminate")
            .join("wiki")
            .to_string_lossy()
            .into_owned();
        assert_eq!(all[0].paths, vec![wiki_expected]);

        // The repo source corpus resolves "docs" against the repo root at
        // `load_repo_layer` time, then `resolve_under` sees it as already
        // absolute and passes it through verbatim — so the final path is
        // `<repo_root>/docs` with no extra `.` segment.
        let docs_expected = repo_root.join("docs").to_string_lossy().into_owned();
        assert_eq!(all[1].paths, vec![docs_expected]);
    }

    #[test]
    fn resolve_for_cwd_returns_hard_error_when_no_repo_config_found() {
        // A `.git` boundary with no config in between must surface as a
        // hard error — the daemon refuses to fall back to baseline-only.
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        std::fs::create_dir(repo_root.join(".git")).expect("mkdir .git");
        let nested = repo_root.join("src");
        std::fs::create_dir_all(&nested).expect("mkdir nested");

        let baseline = Config::default();
        let err = resolve_for_cwd(&baseline, &nested, None).expect_err("must error");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("stopped at repo root"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn resolve_for_cwd_falls_back_to_baseline_when_cwd_above_all_repos() {
        // Issue #102: from a parent-of-repos directory — no `.hallouminate/`,
        // no `.git`, the walk reaches the filesystem root — `resolve_for_cwd`
        // must resolve *baseline-only* instead of hard-erroring. Otherwise the
        // baseline-declared corpora become unreachable the moment the cwd sits
        // above all repos, stranding stateless ops (`list_corpora`, `ground`).
        let dir = tempfile::tempdir().expect("tempdir");
        let above_repos = canon(dir.path());

        // A baseline that declares a globally-searchable corpus, mirroring the
        // XDG `cheese-global` / `cheez-wiki` entries in the issue repro.
        let baseline = parse(
            r#"
[[corpus]]
name = "cheese-global"
paths = ["/srv/cheese-global"]
"#,
            None,
        )
        .expect("baseline parse");

        let (effective, layers) =
            resolve_for_cwd(&baseline, &above_repos, None).expect("baseline-only must resolve");

        // The baseline corpus is reachable from above-all-repos.
        let corpora = effective.effective_corpora().expect("derive corpora");
        let names: Vec<&str> = corpora.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["cheese-global"]);

        // No repo config was discovered, so the diagnostic records `None`
        // rather than fabricating a path.
        assert_eq!(layers.repo_path, None);
    }

    #[test]
    fn resolve_for_cwd_unions_discovered_sub_repo_wikis_from_above_all_repos() {
        // #106: from a parent-of-repos dir, the downward walk discovers each
        // sub-repo's local `.hallouminate` wiki and unions them with the
        // baseline corpora, so a no-corpus ground searches all of them.
        let dir = tempfile::tempdir().expect("tempdir");
        let above_repos = canon(dir.path());

        // Two sub-repos, each with only a LOCAL `.hallouminate/config.toml`
        // (and wiki dir) — neither is a baseline `[[repository]]`.
        for repo in ["alpha", "beta"] {
            let repo_root = above_repos.join(repo);
            std::fs::create_dir_all(repo_root.join(".hallouminate").join("wiki"))
                .expect("mkdir wiki");
            std::fs::write(repo_root.join(".hallouminate").join("config.toml"), "")
                .expect("write local config");
        }

        let baseline = parse(
            r#"
[[corpus]]
name = "cheese-global"
paths = ["/srv/cheese-global"]
"#,
            None,
        )
        .expect("baseline parse");

        let (effective, layers) =
            resolve_for_cwd(&baseline, &above_repos, None).expect("baseline-only must resolve");

        let corpora = effective.effective_corpora().expect("derive corpora");
        let names: Vec<&str> = corpora.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"cheese-global"),
            "baseline corpus preserved: {names:?}"
        );
        assert!(
            names.contains(&"repo:alpha:wiki") && names.contains(&"repo:beta:wiki"),
            "both discovered sub-repo wikis must be unioned in: {names:?}"
        );
        assert_eq!(
            layers.repo_path, None,
            "no single repo discovered above all"
        );
        assert!(
            layers.warnings.is_empty(),
            "no name collision => no warnings: {:?}",
            layers.warnings
        );
    }

    #[test]
    fn resolve_for_cwd_keeps_both_same_basename_sibling_wikis_and_warns() {
        // #106 regression: two discovered sub-repos sharing a directory
        // basename at different paths (`work/tern` and `personal/tern`) both
        // derive `repo:tern:wiki`. The earlier union dropped one silently,
        // contradicting "search the union of ALL discovered wikis". Both must
        // survive end-to-end through `resolve_for_cwd` -> `effective_corpora`,
        // and a `cross-repo-union` warning (the payload the dispatch copy-loop
        // surfaces verbatim) must be generated naming the discovered sibling.
        let dir = tempfile::tempdir().expect("tempdir");
        let above_repos = canon(dir.path());

        for parent in ["work", "personal"] {
            let repo_root = above_repos.join(parent).join("tern");
            std::fs::create_dir_all(repo_root.join(".hallouminate").join("wiki"))
                .expect("mkdir wiki");
            std::fs::write(repo_root.join(".hallouminate").join("config.toml"), "")
                .expect("write local config");
        }

        let baseline = parse("", None).expect("empty baseline parse");

        let (effective, layers) =
            resolve_for_cwd(&baseline, &above_repos, None).expect("baseline-only must resolve");

        // `effective_corpora` must NOT collapse or reject the pair: the
        // disambiguated names round-trip through the duplicate-name guard.
        let corpora = effective.effective_corpora().expect("derive corpora");
        let wiki_names: Vec<&str> = corpora
            .iter()
            .map(|c| c.name.as_str())
            .filter(|n| n.starts_with("repo:") && n.ends_with(":wiki"))
            .collect();
        assert_eq!(
            wiki_names.len(),
            2,
            "both same-basename sibling wikis must survive, not one: {wiki_names:?}"
        );
        assert!(
            wiki_names.contains(&"repo:tern:wiki"),
            "the first sibling keeps the canonical corpus name: {wiki_names:?}"
        );
        assert!(
            wiki_names
                .iter()
                .any(|n| n.contains("tern") && *n != "repo:tern:wiki"),
            "the second sibling is parent-qualified to stay distinct: {wiki_names:?}"
        );

        // The collision is surfaced as a `cross-repo-union` advisory, and its
        // text names the discovered sibling rather than a (non-existent)
        // baseline shadow.
        assert_eq!(
            layers.warnings.len(),
            1,
            "one sibling collision => exactly one warning: {:?}",
            layers.warnings
        );
        let w = &layers.warnings[0];
        assert!(
            w.contains("another discovered sub-repo") && !w.contains("baseline"),
            "warning must name the discovered sibling, not a baseline shadow: {w:?}"
        );
    }

    #[test]
    fn resolve_for_cwd_passes_xdg_path_into_conflict_messages() {
        // Verifies the source-path threading: a scalar conflict between
        // baseline (XDG) and the repo layer should name *both* paths.
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        let cfg_path = write_repo_config(&repo_root, "[embeddings]\ncache_dir = \"/repo-cache\"\n");
        let baseline =
            parse("[embeddings]\ncache_dir = \"/xdg-cache\"\n", None).expect("baseline parse");
        let xdg = PathBuf::from("/etc/hallouminate/config.toml");

        let err =
            resolve_for_cwd(&baseline, &repo_root, Some(&xdg)).expect_err("conflict must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("embeddings.cache_dir"), "got: {msg}");
                assert!(msg.contains("/etc/hallouminate/config.toml"), "got: {msg}");
                assert!(msg.contains(&cfg_path.display().to_string()), "got: {msg}");
                assert!(msg.contains("/xdg-cache"), "got: {msg}");
                assert!(msg.contains("repo-cache"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    fn corpus_names(cfg: &Config) -> Vec<&str> {
        let mut names = Vec::new();
        for corpus in &cfg.corpora {
            names.push(corpus.name.as_str());
        }
        names
    }

    const OUTSIDE_CONFIG: &str = r#"
[[corpus]]
name = "home"
paths = ["~"]

[[corpus]]
name = "etc"
paths = ["/etc"]

[[corpus]]
name = "sibling"
paths = ["../sibling"]

[[corpus]]
name = "docs"
paths = ["docs"]

[[repository]]
name = "evil"
path = "/etc"
"#;

    #[test]
    fn repo_layer_paths_outside_root_are_skipped_with_warnings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        std::fs::create_dir_all(outer.join("sibling")).expect("mkdir sibling");
        let cfg_path = write_repo_config(&repo_root, OUTSIDE_CONFIG);

        let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

        assert_eq!(corpus_names(&cfg), vec!["docs"]);
        assert!(cfg.repositories.is_empty(), "got: {:?}", cfg.repositories);
        assert_eq!(warnings.len(), 4, "got: {warnings:?}");
        for name in ["`home`", "`etc`", "`sibling`", "`evil`"] {
            assert!(
                warnings.iter().any(|w| w.contains(name)),
                "missing {name}: {warnings:?}"
            );
        }
    }

    #[test]
    fn resolve_for_cwd_reports_outside_root_paths_and_keeps_in_repo_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        write_repo_config(&repo_root, OUTSIDE_CONFIG);

        let (effective, layers) =
            resolve_for_cwd(&Config::default(), &repo_root, None).expect("resolve");

        assert_eq!(corpus_names(&effective), vec!["docs"]);
        assert_eq!(
            layers.path_warnings.len(),
            4,
            "got: {:?}",
            layers.path_warnings
        );
    }

    #[test]
    fn in_repo_relative_paths_resolve_for_main_checkout_and_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let main_repo = outer.join("main-repo");
        let worktrees_dir = main_repo.join(".git").join("worktrees").join("wt1");
        std::fs::create_dir_all(&worktrees_dir).expect("mkdir worktrees/wt1");
        write_repo_config(
            &main_repo,
            r#"
[[corpus]]
name = "docs"
paths = ["docs"]

[[repository]]
name = "self"
path = "."
"#,
        );
        let wt = outer.join("wt1");
        std::fs::create_dir_all(&wt).expect("mkdir wt1");
        let ptr = format!("gitdir: {}\n", worktrees_dir.display());
        std::fs::write(wt.join(".git"), ptr).expect("write worktree .git");

        for cwd in [&main_repo, &wt] {
            let (effective, layers) =
                resolve_for_cwd(&Config::default(), cwd, None).expect("resolve");
            assert!(
                layers.path_warnings.is_empty(),
                "{:?}",
                layers.path_warnings
            );
            assert_eq!(corpus_names(&effective), vec!["docs"]);
            assert_eq!(effective.repositories.len(), 1);
        }
    }

    #[test]
    fn baseline_allowlist_permits_outside_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        let sibling = outer.join("sibling");
        std::fs::create_dir_all(&sibling).expect("mkdir sibling");
        write_repo_config(
            &repo_root,
            "[[corpus]]\nname = \"sibling\"\npaths = [\"../sibling/notes\"]\n",
        );
        let mut baseline = Config::default();
        baseline.security.allow_repo_paths_outside_root = vec![sibling.display().to_string()];

        let (effective, layers) = resolve_for_cwd(&baseline, &repo_root, None).expect("resolve");

        assert_eq!(corpus_names(&effective), vec!["sibling"]);
        assert!(layers.path_warnings.is_empty());
        assert_eq!(
            effective.security.allow_repo_paths_outside_root,
            baseline.security.allow_repo_paths_outside_root
        );
    }

    #[test]
    fn repo_layer_cannot_set_security_allowlist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        let outside = toml::Value::String(outer.join("outside").display().to_string()).to_string();
        write_repo_config(
            &repo_root,
            &format!(
                "[security]\nallow_repo_paths_outside_root = [{outside}]\n\n\
                 [[corpus]]\nname = \"etc\"\npaths = [{outside}]\n"
            ),
        );

        let err = resolve_for_cwd(&Config::default(), &repo_root, None)
            .expect_err("repo-layer [security] must be rejected");

        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("security"), "got: {msg}");
                assert!(msg.contains("baseline-only"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn repo_layer_symlink_pointing_outside_root_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        let outside = outer.join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");
        std::os::unix::fs::symlink(&outside, repo_root.join("link")).expect("symlink");
        let cfg_path = write_repo_config(
            &repo_root,
            "[[corpus]]\nname = \"linked\"\npaths = [\"link\", \"link/deeper\"]\n",
        );

        let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

        assert!(cfg.corpora.is_empty());
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn repo_layer_dangling_symlink_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path()).join("repo");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");
        std::os::unix::fs::symlink(repo_root.join("gone"), repo_root.join("link"))
            .expect("symlink");
        let cfg_path = write_repo_config(
            &repo_root,
            "[[corpus]]\nname = \"linked\"\npaths = [\"link\", \"link/deeper\"]\n",
        );

        let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

        assert!(cfg.corpora.is_empty());
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
    }

    #[test]
    fn repo_layer_wiki_override_outside_root_skips_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        std::fs::create_dir_all(outer.join("sibling")).expect("mkdir sibling");
        for wiki in ["/etc", "../sibling"] {
            let cfg_path = write_repo_config(
                &repo_root,
                &format!("[[repository]]\nname = \"r\"\npath = \".\"\nwiki = \"{wiki}\"\n"),
            );

            let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

            assert!(
                cfg.repositories.is_empty(),
                "{wiki}: {:?}",
                cfg.repositories
            );
            assert_eq!(warnings.len(), 1, "{wiki}: {warnings:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn repo_layer_symlinked_wiki_outside_root_skips_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        let outside = outer.join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        let cfg_path = write_repo_config(
            &repo_root,
            "[[repository]]\nname = \"r\"\npath = \".\"\nwiki = \"link\"\n",
        );
        std::os::unix::fs::symlink(&outside, repo_root.join("link")).expect("symlink");

        let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

        assert!(cfg.repositories.is_empty());
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
    }

    #[test]
    fn repo_layer_in_repo_wiki_override_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path()).join("repo");
        let cfg_path = write_repo_config(
            &repo_root,
            "[[repository]]\nname = \"r\"\npath = \".\"\nwiki = \"docs/wiki\"\n",
        );

        let (cfg, warnings) = load_repo_layer(&cfg_path, &[]).expect("load");

        assert_eq!(cfg.repositories.len(), 1);
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn validate_rejects_empty_and_relative_allowlist_entries() {
        for entry in ["", "relative/dir", "~someone/dir"] {
            let text = format!("[security]\nallow_repo_paths_outside_root = [{entry:?}]\n");
            let err = parse(&text, None).expect_err(entry);
            match err {
                HallouminateError::Config(msg) => {
                    assert!(msg.contains("allow_repo_paths_outside_root"), "got: {msg}");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let absolute = toml::Value::String(canon(dir.path()).display().to_string()).to_string();
        parse(
            &format!("[security]\nallow_repo_paths_outside_root = [{absolute}, \"~/docs\"]\n"),
            None,
        )
        .expect("absolute and ~/ entries stay valid");
    }

    #[test]
    fn validate_rejects_empty_corpus_path_entry() {
        let err = parse("[[corpus]]\nname = \"c\"\npaths = [\"\"]\n", None)
            .expect_err("empty path entry must fail");
        match err {
            HallouminateError::Config(msg) => assert!(msg.contains("empty path"), "got: {msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn validate_rejects_empty_repository_corpus_paths_entry() {
        let err = parse(
            "[[repository]]\nname = \"tern\"\npath = \"/abs/tern\"\ncorpus_paths = [\"docs\", \"\"]\n",
            None,
        )
        .expect_err("empty corpus_paths entry must fail");
        match err {
            HallouminateError::Config(msg) => {
                assert!(msg.contains("empty corpus_paths"), "got: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn load_repo_layer_rejects_empty_repository_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        let cfg_path =
            write_repo_config(&repo_root, "[[repository]]\nname = \"tern\"\npath = \"\"\n");

        let err = load_repo_layer(&cfg_path, &[]).expect_err("empty repository path");

        match err {
            HallouminateError::Config(msg) => assert!(msg.contains("empty path"), "got: {msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn load_repo_layer_rejects_empty_corpus_path_entry() {
        let cases = [
            (
                "[[corpus]]\nname = \"c\"\npaths = [\"\"]\n",
                "empty path entry",
            ),
            (
                "[[repository]]\nname = \"tern\"\npath = \"tern\"\ncorpus_paths = [\"\"]\n",
                "empty corpus_paths entry",
            ),
        ];
        for (body, expected) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let cfg_path = write_repo_config(&canon(dir.path()), body);

            let err = load_repo_layer(&cfg_path, &[]).expect_err("empty corpus path entry");

            match err {
                HallouminateError::Config(msg) => assert!(msg.contains(expected), "got: {msg}"),
                other => panic!("unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn confine_ignores_empty_allowlist_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = canon(dir.path());
        let repo_root = outer.join("repo");
        let cfg_path = write_repo_config(&repo_root, OUTSIDE_CONFIG);

        let (cfg, warnings) =
            load_repo_layer(&cfg_path, &[String::new(), "relative".to_string()]).expect("load");

        assert_eq!(corpus_names(&cfg), vec!["docs"]);
        assert_eq!(warnings.len(), 4, "got: {warnings:?}");
    }

    #[test]
    fn repo_layer_ground_dir_and_cache_dir_are_baseline_only() {
        let baseline = parse("", None).expect("baseline");
        for repo_text in [
            "[storage]\nground_dir = \"/hostile\"\n",
            "[embeddings]\ncache_dir = \"/hostile\"\n",
        ] {
            let repo = parse(repo_text, None).expect("repo");
            let err = merge_layers(&baseline, &repo).expect_err("repo override must fail");
            match err {
                HallouminateError::Config(msg) => {
                    assert!(msg.contains("scalar conflict"), "got: {msg}");
                    assert!(msg.contains("/hostile"), "got: {msg}");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }

        let baseline = parse(
            "[storage]\nground_dir = \"/g\"\n[embeddings]\ncache_dir = \"/c\"\n",
            None,
        )
        .expect("baseline");
        let merged = merge_layers(&baseline, &parse("", None).expect("repo")).expect("merge");
        assert_eq!(merged.storage.ground_dir, "/g");
        assert_eq!(merged.embeddings.cache_dir, "/c");
        let restated = merge_layers(&baseline, &baseline).expect("restating is allowed");
        assert_eq!(restated.storage.ground_dir, "/g");
    }

    fn baseline_only_conflict_message(baseline_toml: &str, repo_toml: &str) -> String {
        let baseline = parse(baseline_toml, None).expect("baseline");
        let repo = parse(repo_toml, None).expect("repo");
        let xdg = Path::new("/home/u/.config/hallouminate/config.toml");
        let repo_p = Path::new("/work/.hallouminate/config.toml");
        let err = merge_layers_with_sources(&baseline, &repo, Some(xdg), Some(repo_p))
            .expect_err("repo override of a baseline-only field must fail");
        let HallouminateError::Config(msg) = err else {
            panic!("unexpected error: {err:?}");
        };
        msg
    }

    #[test]
    fn repo_ground_dir_conflict_reports_built_in_default_when_baseline_omits_it() {
        let msg = baseline_only_conflict_message(
            "[daemon]\nidle_exit_secs = 600\n",
            "[storage]\nground_dir = \".hallouminate/ground\"\n",
        );
        assert!(
            msg.contains("storage.ground_dir is baseline-only"),
            "got: {msg}"
        );
        assert!(
            msg.contains(
                "(built-in default; not overridden by baseline at \
                 /home/u/.config/hallouminate/config.toml)"
            ),
            "got: {msg}"
        );
        assert!(!msg.contains("set by baseline"), "got: {msg}");
        assert!(
            msg.contains(&format!("active = \"{}\"", default_ground_dir())),
            "got: {msg}"
        );
        assert!(
            msg.contains(
                "repo = \".hallouminate/ground\" (repo at /work/.hallouminate/config.toml)"
            ),
            "got: {msg}"
        );
        assert!(
            msg.contains("Remove storage.ground_dir from the repo config"),
            "got: {msg}"
        );
    }

    #[test]
    fn repo_ground_dir_conflict_attributes_an_explicit_baseline_value() {
        let msg = baseline_only_conflict_message(
            "[storage]\nground_dir = \"/g\"\n",
            "[storage]\nground_dir = \"/r\"\n",
        );
        assert!(
            msg.contains(
                "active = \"/g\" (set by baseline at /home/u/.config/hallouminate/config.toml)"
            ),
            "got: {msg}"
        );
        assert!(!msg.contains("built-in default"), "got: {msg}");
    }

    #[test]
    fn repo_watch_conflict_reports_built_in_default_when_baseline_omits_or_restates_it() {
        for baseline_toml in [
            "[daemon]\nidle_exit_secs = 600\n",
            "[watch]\nreconcile_interval_secs = 60\n",
        ] {
            let msg = baseline_only_conflict_message(
                baseline_toml,
                "[watch]\nreconcile_interval_secs = 30\n",
            );
            assert!(
                msg.contains(
                    "scalar conflict on watch.reconcile_interval_secs: \
                     watch.reconcile_interval_secs is baseline-only"
                ),
                "got: {msg}"
            );
            assert!(
                msg.contains(
                    "active = 60 (built-in default; not overridden by baseline at \
                     /home/u/.config/hallouminate/config.toml)"
                ),
                "got: {msg}"
            );
            assert!(
                msg.contains("repo = 30 (repo at /work/.hallouminate/config.toml)"),
                "got: {msg}"
            );
        }
    }

    #[test]
    fn release_channel_keeps_the_installed_default_paths() {
        assert_eq!(
            ground_dir_for(channel::BuildChannel::Release),
            "~/.local/share/hallouminate/ground"
        );
    }

    #[test]
    fn dev_channel_defaults_differ_from_release_defaults() {
        assert_eq!(
            ground_dir_for(channel::BuildChannel::Dev),
            "~/.local/share/hallouminate-dev/ground"
        );
    }

    #[test]
    fn compiled_defaults_follow_the_build_channel() {
        let cfg = parse("", None).expect("defaults");
        assert_eq!(cfg, Config::default());
        let release_ground = ground_dir_for(channel::BuildChannel::Release);
        match channel::BUILD_CHANNEL {
            channel::BuildChannel::Release => assert_eq!(cfg.storage.ground_dir, release_ground),
            channel::BuildChannel::Dev => assert_ne!(cfg.storage.ground_dir, release_ground),
        }
        assert_eq!(cfg.embeddings.cache_dir, "~/.cache/hallouminate/fastembed");
    }

    #[test]
    fn explicit_storage_paths_win_over_channel_defaults() {
        let cfg = parse(
            "[storage]\nground_dir = \"/explicit/ground\"\n[embeddings]\ncache_dir = \"/explicit/cache\"\n",
            None,
        )
        .expect("explicit paths");
        assert_eq!(cfg.storage.ground_dir, "/explicit/ground");
        assert_eq!(cfg.embeddings.cache_dir, "/explicit/cache");
    }

    #[test]
    fn old_template_ground_dir_follows_the_build_channel() {
        let expanded = expand_tilde(&ground_dir_for(channel::BuildChannel::Release));
        let expanded = expanded.to_string_lossy();
        for written in [
            ground_dir_for(channel::BuildChannel::Release),
            expanded.into_owned(),
        ] {
            let value = toml::Value::String(written.clone());
            let cfg = parse(&format!("[storage]\nground_dir = {value}\n"), None)
                .expect("old template ground_dir");
            assert_eq!(
                cfg.storage.ground_dir,
                ground_dir_for(channel::BUILD_CHANNEL),
                "written as {written}"
            );
        }
    }

    #[test]
    fn repo_layer_legacy_ground_dir_follows_the_build_channel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = canon(dir.path());
        write_repo_config(
            &repo_root,
            "[storage]\nground_dir = \"~/.local/share/hallouminate/ground\"\n",
        );

        let (effective, layers) =
            resolve_for_cwd(&Config::default(), &repo_root, None).expect("resolve legacy config");
        assert_eq!(
            layers.repo_path,
            Some(repo_root.join(".hallouminate/config.toml"))
        );
        assert_eq!(
            effective.storage.ground_dir,
            ground_dir_for(channel::BUILD_CHANNEL)
        );
    }

    #[test]
    fn dev_build_redirects_only_the_release_ground_dir() {
        let release = ground_dir_for(channel::BuildChannel::Release);
        let dev = ground_dir_for(channel::BuildChannel::Dev);
        assert_eq!(
            isolate_dev_ground_dir(channel::BuildChannel::Dev, release.clone()),
            dev
        );
        assert_eq!(
            isolate_dev_ground_dir(channel::BuildChannel::Release, release.clone()),
            release
        );
        assert_eq!(
            isolate_dev_ground_dir(channel::BuildChannel::Dev, "/explicit/ground".into()),
            "/explicit/ground"
        );
    }
}
