# Changelog

All notable changes to this project are documented here. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

GitHub release notes for this project ship only install/download links, not
change descriptions, so entries below are condensed from merged PR titles
for each release window.

## [Unreleased](https://github.com/paulnsorensen/hallouminate/compare/v0.15.1...HEAD)

### Added

- Search: a Markdown page is now found by the `title`, `description` and `tags` in its YAML frontmatter, as in Open Knowledge Format pages; the frontmatter title and the first H1 both count as the page title. A page that is already indexed gets this when it changes

### Changed

- Daemon: when all 64 connections are busy, `daemon stop`, `status` and `restart` now work, and other requests get an immediate retryable error instead of waiting in line
- Skills: `wiki-ingest` ships its `ingest-ledger` tool as a plain Python script, so the first use no longer downloads a 10 MB archive; the tool needs only Python 3.11 or later, with no network
- Daemon: each query embedding waits for at most one passage group (up to four texts) during indexing, and indexing uses less peak memory
- Search: a page whose file name holds only words of the query ranks higher
- Search: `ground` scans corpus folders with several threads, so searches in a large repository take less time
- Skills: each new wiki topic page that a skill writes opens with `type`, `title`, `description` and `tags` frontmatter, so search finds the page by its description and by words that its text does not use; an edit of an existing page does not add missing keys
- Skills: `wiki-ingest` no longer changes the Intent or Acceptance of a roadmap goal without the owner's approval of the exact new text; it reports the proposed change and asks
- Skills: `wiki-roadmap` writes each goal as an ordinary wiki page with `type: Goal`, and a roadmap `index.md` has no frontmatter; prerequisites are links in the page. The `kind`, `slug`, `roadmap`, `created` and `prereqs` keys are gone
- Wiki: page `status` uses the Open Knowledge Format values `draft`, `stable` and `deprecated`, and `ground` shows the latest date in the format's `verified` key as `last_verified`

### Fixed

- Search: `ground` now uses embedded ripgrep libraries for literal matches and no longer runs an external `rg` executable
- Daemon: a configured corpus folder that does not exist on this machine is optional; `daemon status` lists it instead of counting it as degraded, only a search pinned to its corpus warns about it, and it is watched and indexed once created
- Daemon: the first search in a checkout no longer waits for storage maintenance to allow index writes; the daemon retries deferred updates automatically
- Indexer: a PDF with a cycle in its page `/Parent` chain or between form XObjects is now skipped with an extraction error, instead of hanging or crashing the daemon
- Indexer: frontmatter with more than 256 `[` and `{` characters combined no longer stalls indexing. The block stays searchable as body text but loses its structured metadata. `add_markdown` returns a warning
- Search: a query that is an identifier (such as `queue-depth`), a page title or a glossary term now finds the page that holds it exactly, even when the full-text and vector searches miss it
- Search: in a large repository, exact-text matches now count for the pages that sort last; before, the files that sort first used up the match limit and `ground` returned `ripgrep-unresolved`
- Search: a page that two corpora select now takes one position in each ranking signal, so its copies no longer lower the scores of other pages; the results still list the page once for each corpus
- Search: the vector search now uses the whole text of a chunk, also on pages with long headings, summaries or tags; before, the end of a long chunk could be missing from it, in one measured index for a quarter of the chunks and typically by about 30 tokens. Full-text search was not affected. A very long spreadsheet row can still lose its end

### Upgrade notes

- Skills: milknado cannot import a roadmap that the new `wiki-roadmap` writes, or an old roadmap after you add a new goal to it. Existing roadmaps do not change
- Ground: a page with `status: reviewed` or `status: trusted` now shows `stable`, so a script that compares the label must change. The pages need no edit, but other Open Knowledge Format readers treat the old values as not current
- Ground: a page that already had `status: stable` or a `verified` key when it was indexed gets its new label when the page changes. To update all pages now, run `hallouminate daemon stop`, delete the ground directory, then run `hallouminate index` in each repository; all repositories share that directory
- Ground: restart each open agent session or MCP server after the upgrade. An older one cannot read the `stable` label, so its `ground` calls fail with `daemon returned unexpected payload` when a result has it
- Search: a page that is already indexed keeps its shortened vectors until the page changes. To update all pages now, delete the ground directory and index again, as described above for page status

## [0.15.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.15.1) - 2026-12-27

### Changed

- Dependencies: notify 9.0.1

### Fixed

- Daemon: a busy daemon holds much less memory on Linux, where it could grow to several gigabytes; each index store limits its LanceDB caches to 640 MB, Linux builds for glibc use the jemalloc allocator, and on macOS the daemon asks the system every 30 seconds to take back freed memory

## [0.15.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.15.0) - 2026-12-25

### Added

- Skills: `wiki-audit` checks claims against original sources, reports citation problems without blocking writes, and records explicit owner answers on the same page
- Ground: CLI and MCP page results show the indexed `status` and `last_verified` labels when present

### Changed

- Skills: `wiki-ingest` no longer rolls back a topic page that misses its exact-title search; it merges a duplicate page into the older one and deletes the duplicate, or keeps the page with a retrieval warning, and it resolves a canonical-URL clash by merging true duplicates or giving each source a distinct URL
- Skills: `wiki-ingest` requires an independent source check before publishing a delegated draft for a new source page
- Skills: `wiki-roadmap` preserves final owner wording and asks for joint approval of Intent and Acceptance when it drafts either
- Skills: `wiki-init` saves only explicitly approved interview excerpts on a linked source page
- Daemon: the watcher no longer scans every corpus root each minute or after each file change; it indexes a changed file directly, scans a root when a change needs it (a new or moved directory, new ignore rules, lost events), and scans every root each 15 minutes. Set `[watch].full_scan_interval_secs` to change that interval
- Daemon: `daemon status` shows how many changed files wait (not the folders that wait for a rescan after a very large burst), how long the queue has not been empty, how long maintenance has blocked writes, and recent watchdog aborts; the daemon logs a warning when changed files wait, or maintenance blocks writes, longer than `[daemon].watchdog_stall_secs`
- Dependencies: calamine 0.40, zip 9.10.0, rmcp 3.16.0, fastembed 7.8.2, tokio 1.55.0, rustls 0.23.49, Starlight 0.43.3, Astro 7.5.2, pnpm 12.30.1

### Fixed

- Wiki audit: Saving an answer no longer sends two copies of a large page to the daemon
- MCP: `add_markdown` with `under_heading` adds only the newlines that are missing around the inserted text; before, it always added a blank line, also at the end of the file. Blank lines that are already in the file stay
- Daemon: the watchdog aborts the daemon only when the whole process is frozen; before, one long index or maintenance step could abort a daemon that still worked
- Daemon: a burst of changes no longer blocks writes for about five minutes; only old index versions that maintenance can delete count toward the write limit, maintenance starts early to delete them, and `[daemon].debt_version_ceiling` (default 2500) bounds all old versions
- Daemon: files that change together are indexed in groups of up to 16, one database commit for each group, so a burst leaves far fewer old index versions; when a group fails, each file is retried alone
- Daemon: when the operating system drops file events, the watcher scans every affected corpus root at its next one-minute check; before, it kept only the latest such request and could miss the others
- Daemon: changes below ignored or excluded directories no longer write to the index; before, the watcher indexed markdown files there and the next scan removed them
- Daemon: `daemon status` answers from any directory, without repository discovery, so a large workspace or a repository without Hallouminate config no longer delays or fails it
- Daemon: Maintenance under I/O pressure now compacts the index; before, it could finish without removing any fragment
- Daemon: on macOS, `daemon stop` and `daemon restart` no longer hang forever when the daemon closes its socket while the command checks it
- Daemon: `daemon stop` and `daemon restart` now end the old process even when a file read in it never returns; before, they reported success and the process stayed alive. When a request is stuck, the command can fail after 10 seconds while the daemon still stops; run it again

### Upgrade notes

- Index: v0.14.0 stores can retain mistyped lifecycle frontmatter as body text and omit a valid label from the same block. Incremental indexing skips unchanged sources. To rebuild, set baseline `[storage].ground_dir` to a new empty directory, restart the daemon, and run `hallouminate index --corpus <name>` from the relevant checkout for each intended corpus. Keep the old store intact; there is no automatic migration.
- Rust API: Add `status: None` and `last_verified: None` to existing `DocFile` and `SearchHit` struct literals without lifecycle metadata. Bind the fields in exhaustive patterns or use `..`. Both fields remain optional on the wire.
- Config: `[daemon].debt_version_ceiling` (default 2500) now also blocks writes. If you raised `debt_hard_stale_versions` above 2500, raise the ceiling too, or the ceiling decides first.
- Rust API: `LanceStore::debt` takes the prune grace and reports each table's removable and protected versions. Add `debt_version_ceiling` to `DaemonConfig` struct literals, or use `..`.
- Daemon: a change that the operating system never reports can now stay out of the index for 15 minutes instead of 1 minute. The same applies to a file that changes but keeps its modification time. For a network file system without file events, set `[watch].full_scan_interval_secs = 60`. The daemon also does not see a change to a `.gitignore` file above a watched folder until the next full scan or restart.
- Rust API: add `full_scan_interval_secs: None` to `WatchConfig` struct literals, or use `..`.
- Config: `[daemon]` no longer has `churn_warn_at`, `churn_act_at`, `restart_intensity_cap`, and `restart_intensity_window_secs`. Delete them; the daemon ignores them, and `config validate` reports them as unknown.
- Breaking: `daemon status` no longer reports task states and ladder trips. An older CLI cannot read the status of the new daemon, so upgrade both.
- Rust API: `StatusReport` loses `trips`, `TaskStatus` loses `state`, and `TaskState`, `TripState`, and `LadderAction` are gone. `StatusReport` gains `waiting_files`, `waiting_secs`, `maintenance_blocking_secs`, and `recent_watchdog_aborts`. `DaemonConfig` loses the four settings above.

## [0.14.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.14.0) - 2026-12-14

### Added

- Ground: `output: "paths"` (CLI `--output paths`) returns a ranked file list with path, score, and the best chunk's heading and line range, without snippets

### Changed

- Skills: `wiki-ingest` identifies a source page by its canonical URL or slug through `ingest-ledger source-key`, and a source-title rank miss is a warning instead of a rollback
- Ground: the built-in defaults change to 5 files and 2 chunks per file (were 10 and 3). They apply when a request omits `top_files` or `chunks_per_file` and the config sets no `top_files_default` or `chunks_per_file_default`. `output: "counts"` ignores `top_files` and can list more files. `config init` no longer writes the two default keys
- MCP: the server instructions open with a short consumer loop and fit in 4,000 chars. The authoring rules move to the `add_markdown` tool description
- MCP: the `ground` tool description drops from 4,164 to 913 chars. The response shape, score, fallback, and warning-code details move to the MCP page of the docs site
- Dependencies: lancedb 0.42.1 (lance 15, arrow 59), calamine 0.39, zip 9.9.0, rmcp 3.12.1, serde_json 1.0.157, windows-sys 0.101, rust_xlsxwriter 0.105, toml 1.2.3, clap 4.6.10, Starlight 0.43.2

### Fixed

- Daemon: after an upgrade replaces the binary, a respawn starts the upgraded binary when it can find it. Before, an npm upgrade made each running MCP server fail with `No such file or directory (os error 2)`. When the upgraded binary cannot be found, a respawn on Linux starts the old binary image and logs a warning; restart the MCP server to load the upgrade
- Nightly releases: new pushes no longer interrupt uploads and leave downloads from different commits. Install checks wait longer for npm to serve the new version

### Security

- Dependencies: bump calamine to 0.39 for RUSTSEC-2026-0628 to stop panics and unbounded allocations on crafted .xls, .xlsb, and .ods files. Replace the yanked pin-project-lite 0.2.17 with 0.2.19
- Dependencies: bump serde_json to 1.0.157 for RUSTSEC-2026-0649 (a `RawValue` read from a map skipped JSON validation) and RUSTSEC-2026-0650 (deeply nested untrusted input could overflow the stack). Replace the yanked serde 1.0.229 with 1.0.230

### Upgrade notes

- Breaking: `ground` defaults change to 5 files and 2 chunks per file. A config from an older `config init` keeps `top_files_default = 10` and `chunks_per_file_default = 3`, so it keeps the old caps. Delete the two lines and restart the daemon to get the new defaults; a running daemon keeps the baseline config it read at startup. While they stay, a repo config that sets either key to another value fails with `scalar conflict on search.top_files_default` (or `chunks_per_file_default`). A repo value of 5 or 2 equals the built-in default, so it counts as unset and the old 10 or 3 stays
- Source builds: use Rust 1.95 or later for LanceDB 0.42

## [0.13.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.13.0) - 2026-11-30

### Added

- Windows: native `x86_64-pc-windows-msvc` support. The release ships a zip archive, and npm installs it. The daemon listens on an account-restricted named pipe. Filesystem validation and store locks work on Windows
- Daemon: an operations log. The daemon and each client append one outcome row per operation to `operations-YYYY-MM-DD.jsonl` in the state directory. The `[logging] operations*` keys control it
- CI: native Windows and distribution verification jobs

### Changed

- Logging: each process writes its own log file (`daemon.log`, `serve-<pid>.log`, `cli-<pid>.log`) instead of one shared `hallouminate.log`
- Daemon: the server logs each failed request once, and clients log daemon failures on their side
- Search: the expected ripgrep pool-gating warning moves to a lower level
- CI: the CI token has read access only, and checkouts do not keep it
- Dependencies: zip 9.8.1, fastembed 7.8.0, notify 9.0.0, notify-debouncer-full 0.8.0-rc.4, rmcp 3.11.0, text-splitter 0.33.6, clap 4.6.9, toml 1.2.2, rust_xlsxwriter 0.103.0, Starlight 0.43, Astro 7.4.13, pnpm 12.23.0

### Fixed

- Daemon: a dev build from a source checkout uses its own `hallouminate-dev` socket, ground dir, and state dir, so it never touches an installed release. A second daemon that loses the start race exits quietly
- Daemon: the operations log directory and the log lock files are owner-only on Unix
- Watch: retire the registrations of deleted roots

### Security

- Dependencies: bump url to 2.5.9 and form_urlencoded to 1.2.3 for RUSTSEC-2026-0592 to stop a stack overflow in `Url::origin()` on nested `blob:` URLs

### Upgrade notes

- A build without a release marker is a dev build. It uses the `hallouminate-dev` directories and socket. The first dev build starts with an empty dev store, and later dev builds reuse it. `cargo install hallouminate`, the npm package, and the release archives are release builds and keep the existing paths. A build from `cargo install --git` or `--path` is a dev build
- The shared `hallouminate.log` is no longer written. Read the per-process log files in the same state directory

## [0.12.2](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.12.2) - 2026-11-21

### Fixed

- Release: link the Xcode clang runtime into the macOS dist build. The dist profile's thin LTO drops the `___isPlatformVersionAtLeast` symbol that the prebuilt onnxruntime needs (rust-lang/rust#164915), so the v0.12.1 macOS build failed to link. v0.12.1 published only to crates.io and the skill pack, with no GitHub release, binaries, or npm package

## [0.12.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.12.1) - 2026-11-21

### Fixed

- Release: build `aarch64-apple-darwin` on `macos-latest`. dist's default `macos-14` runner is no longer supported, so v0.12.0 published only to crates.io and the skill pack, with no GitHub release, binaries, or npm package

### Changed

- Dependencies: pnpm 12.20.0

## [0.12.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.12.0) - 2026-11-21

### Added

- Ground: exact phrase match mode
- Ground: chunk overlap, page rollup, and phrase counts in results
- Ground: useful results on the first call in a fresh worktree
- Indexer: index JSON and JSONL source files
- MCP: batch markdown operations and clearer retrieval recovery messages
- Adapters: scalar indexes on `corpus`, `root`, and `content_hash`
- Skills: `wiki-ingest` bundles the `ingest-ledger` CLI
- Fuzz: `cargo-fuzz` targets and a Fuzz workflow for domain parsers and indexer format handlers
- Build: Windows verification leases
- Site: illuminated halloumi favicon

### Changed

- Lance: defer FTS and FM index rebuilds from `apply_batch` to maintenance, and project only hit columns in `fts_scan` and `vector_scan`
- Daemon: batch the ancestor reindex for `add_markdown` and add timing spans
- Build: sccache locally and in CI; Rust nightly pin moves to nightly-2026-11-12; MSRV rises to 1.94 for lancedb 0.41
- CI: daily security re-check for advisories and stale dependency reviews; auto-merge for bot patch and minor bumps
- Docs: document body-only phrase matching and the daemon reply-size guard
- Dependencies: lancedb 0.41, rmcp 3.10.0, ort pinned to 2.0.0-rc.15, zip 9.x (via calamine 0.38), notify 9.0.0-rc.8, notify-debouncer-full 0.8.0-rc.3, fastembed 7.7, rust_xlsxwriter 0.102.0, text-splitter 0.33.2, TypeScript 7, Node 26, pnpm 12.19.0, Astro 7.4.8, Starlight 0.42.10

### Fixed

- Search: match wrapped phrases and name skipped index files
- Search: prioritize headings and lower the ranking of generated index pages
- Search: match the FM literal signal case-insensitively
- Ground: rank corpora together and skip missing corpus roots
- Daemon: recover stale `ground_dir` override stores per request
- Daemon: report a per-build identity in Ping so a new build restarts stale nightlies
- Daemon: remove legacy XDG socket probing from default discovery
- Adapters: recover table directories left without a manifest
- Adapters: keep ONNX sessions on CPU with fastembed 7.7 `PreferCPU` to stop CoreML auto-selection on macOS
- MCP: return an actionable `InvalidParams` error when `cwd` is missing
- Config: explain baseline-only conflicts and stop reporting a found repo config as missing
- Claim marks: strip claim comments until none remain
- Eval: measure only the baseline arm in CI measure mode
- Security: bump rmcp to 3.9.0 for RUSTSEC-2026-0462, and pulldown-cmark to 0.13.5 to stop an offset-iterator panic

## [0.11.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.11.1) - 2026-09-23

### Changed

- Daemon: batch each watcher reconcile into one `update_paths` call, so a macOS reconcile rebuilds the FSEvents stream once instead of once per root; pins `notify` 9.0.0-rc.5 and `notify-debouncer-full` 0.8.0-rc.2
- Dependencies: fastembed 7.1.0, rmcp 3.4.1, thiserror 2.0.21, stop-words 0.10.1, pnpm 12.6.0, Astro 7.3.4, Starlight 0.42.3; CI runners move to Ubuntu 26

### Fixed

- Daemon: skip missing watch roots and retry failed installs on reconcile ticks
- Daemon: restart the idle-exit window only for inference work
- Config: `config validate` accepts all `watch`, `daemon`, and `search` keys

## [0.11.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.11.0) - 2026-09-19

### Added

- CLI: `wiki status` lists uncommitted wiki and corpus files
- Config: `inherit_global_corpora` repo-level opt-out for inherited global corpora
- Daemon: watch discovered corpus roots and reconcile external changes at runtime
- Daemon: `daemon status` reports `degraded_watch_roots`, the count of watch registrations that run on periodic reconciliation only, on the wire and in the CLI render

### Changed

- **Breaking**: MCP tools enforce explicit workspace path contracts; a missing, relative, or nonexistent path now fails the call instead of falling back to an implicit working directory
- Dependencies: rmcp 3.4.0, fastembed 6.1.0, tokenizers 0.23.2, clap 4.6.7, pdf-extract 0.12.1, rust_xlsxwriter 0.99.1, toml 1.1.6, pnpm 12, Astro 7.3.3

### Fixed

- Adapters: stop ONNX Runtime from retaining gigabytes of memory after embedding
- Adapters: merge index deltas before compaction so hard debt drains
- Daemon: harden watcher, backpressure, and lexical ranking for release
- Daemon: keep runtime discovery and periodic reconciliation active when the native watcher cannot start
- Daemon: bound lazy reranker admission per model
- Daemon: bound coverage scans across concurrent requests
- Daemon: disable recursive watcher file-ID cache
- Index: validate donor input and bound retained candidates
- Ground: preserve fusion results and report `crossencoder-unavailable` when the reranker worker fails

### Removed

- **Breaking**: `TaskName::Provision` and the separate Provisioner loop; `daemon status` `per_task` drops from six rows to five; the watcher registry owns runtime catch-up

## [0.10.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.10.0) - 2026-09-01

### Added

- Corpus: index text-layer PDFs page by page with `page:N` breadcrumbs and
  graceful handling of empty or unreadable documents

### Fixed

- Eval: re-baseline ground retrieval to the lance-9/10 ranking

### Changed

- Dependencies: rmcp 3.2.0, pdf-extract 0.12, Astro 7.2.10

## [0.9.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.9.0) - 2026-08-30

### Added

- Ground: search the repo wiki and every configured corpus by default while
  preserving slots for local results
- Ground: warn when the index trails files currently present on disk
- Daemon: provision newly discovered corpora in the background and reuse vectors
  for byte-identical files across worktrees

### Changed

- Embeddings: upgrade FastEmbed to 6.0.1

## [0.8.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.8.0) - 2026-08-24

### Added

- Daemon: per-task restart counts in status
- Daemon: classify supervisor crash loops as targeted task restarts
- Skills: explicit-only `wiki-harvest-memory` workflow for reviewing durable
  Claude Code or Codex memories and curating approved facts into a repo wiki

### Changed

- Build: slimmer development debug information


### Added

- Indexer: reStructuredText and prose format ingestion
- Errors: unknown-corpus errors enumerate configured corpora with a
  closest-match suggestion; `read_markdown` misses list the nearest existing
  directory plus top fuzzy path matches, and its `corpus` param now defaults
  to the repo wiki like the other read tools
- Config: stable not-configured error prefix with onboarding guidance

### Removed

- **Breaking**: `get_footnote` MCP tool removed; use `read_markdown` with
  `footnotes: "only"`. `backlinks` promoted in the server instructions

### Changed

- Docs site rebuilt on Starlight (replacing mdBook) with the
  @cheeselord/design flavor shell
- LanceDB storage engine upgraded to 0.37; arrow sourced from lancedb's
  re-export

## [0.6.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.6.1) - 2026-07-30

### Fixed

- Daemon: resolve socket wedge from runtime/cache path disagreement,
  canonicalize outline path prefixes, and reap stale dated log files

## [0.6.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.6.0) - 2026-07-29

### Added

- Search: fuse all four retrieval signals as peer ranked lists
- Search: isolate worktree corpora and improve ranking
- Daemon: garbage-collect chunk rows at retired worktree roots
- Eval: record ripgrep provenance and pin the eval gate's warning taxonomy

### Changed

- Docs: prefer npm/npx install, split plugin vs manual skills+MCP setup
- Docs: correct crate structure drift and stale source paths

### Fixed

- Eval: allow bounded Jina measurement latency
- Daemon: gate PSI helpers by target

## [0.5.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.5.0) - 2026-07-19

### Added

- FM-Index as an additive exact-substring search signal
- Daemon: reindex only on real content change (mtime + blake3 gate)
- Daemon: starvation-free maintenance with debt-graduated backpressure
- Daemon: supervise long-lived tasks with a watchdog and boot backoff
- Daemon: status introspection, churn escalation, and supervision wiring

### Changed

- Extracted `hallouminate-daemon` and `hallouminate-config` crates
- Daemon: share one exponential-backoff curve across supervisor and watchdog

### Fixed

- Daemon: ignore access events in the watcher pending-set

## [0.4.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.4.1) - 2026-07-16

### Changed

- Docs: local-link corpus rule + skill-improver audit fixes

### Fixed

- Daemon: probe sibling socket before auto-spawning

## [0.4.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.4.0) - 2026-07-16

### Added

- Configurable crossencoder rerank timeout
- Daemon: trace maintenance lifecycle
- Daemon: pressure-aware, configurable LanceDB maintenance
- Plugin support for major agent harnesses

### Changed

- Split into domain and adapter crates; sealed the adapter/domain APIs and
  the tokenizer boundary with `cargo-deny`
- Established the application and MCP boundaries

### Fixed

- Daemon: per-request-class client timeouts and rmcp tool annotations
- Indexer: scope deletes to `corpus.paths` and offload embedding via
  `block_in_place`
- Search: bound crossencoder rerank ONNX batch size
- Daemon: retry cold-start connection polling
- Daemon: bound tracing log size and coalesce watcher failures

## [0.3.2](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.3.2) - 2026-07-12

### Fixed

- Race-free npm publishing (idempotent nightly job + custom release-pipeline
  publish job)
- Unbroke `release.yml` startup and the nightly smoke assertion

## [0.3.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.3.1) - 2026-07-12

### Added

- npm: `npx` install shim with prebuilt binary download
- Corpus: validate `[[wikilinks]]` and expose a `backlinks` tool
- Release: nightly npx channel and OIDC trusted publishing

### Fixed

- Resolved six bugs from a bug-hunt sweep across the CLI, indexer, and daemon
- Daemon: bound crossencoder rerank with a per-request timeout, plus a
  fusion fallback
- Config: validate unknown keys in every config layer
- Ground: render results by relevance instead of path order
- Search: kill the ripgrep child when the result limit stops the drain
- Daemon: close a watcher symlink TOCTOU by reading corpus files no-follow
- Corpus: close sandbox symlink races and surface partial results
- Lance: pin ground-store ownership to the store itself with a single-owner
  flock
- Completed remediation of a whole-repo bug hunt (per-request resources,
  IPC hardening)
- Capped the bootstrap log, hash-checked bulk indexing, bounded embed
  batches

## [0.3.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.3.0) - 2026-07-08

### Added

- Daemon: replace session-eviction with process idle-exit

### Changed

- Ground: embed the union query once and stop cloning hits
- Lance: add store maintenance and a latch text-index guard

### Fixed

- Search: treat `rg` exit 1 with no hits as an empty result, not an error
- Daemon: offload blocking work, timeout idle reads, prune stale backups

## [0.2.4](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.2.4) - 2026-07-07

### Fixed

- Config: per-repository wiki root override + warn on unknown nested keys

## [0.2.3](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.2.3) - 2026-07-05

### Added

- Indexer: format-aware multi-format ingestion (Phase 1)

### Changed

- Removed MCP client-roots support from tools

### Fixed

- CI: don't let the skills-pack release steal `/latest` from the binary
  release

## [0.2.2](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.2.2) - 2026-06-27

### Added

- Corpus: claim-level provenance marks
- Ground: corpus-relative path, stale-index detection, and score-semantics
  docs
- Crossencoder: pre-warm the reranker on config download, with progress
  display
- Daemon: auto-rebuild the ground store on schema-version mismatch
- Ground: per-query z-score normalization alongside score
- MCP: full `add_markdown` edit API — heading splice / line-range /
  text-match
- MCP: `corpus_stats` tool for corpus index health
- Wiki-ingest: 3-layer dedup + append-only `log.md` + `index.md` routing
- Daemon: evict the idle embedder to release ORT arena memory

### Fixed

- Config: worktree-aware config discovery

## [0.2.1](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.2.1) - 2026-06-14

### Fixed

- Marketplace: resolve plugin source to `./plugins/hallouminate`

## [0.2.0](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.2.0) - 2026-06-13

### Added

- MCP: footnote citations — authoring guidance + footnote-aware grounding
- Corpus: optional page-level YAML frontmatter (lifecycle + provenance)
- Cross-harness installable plugin
- Skills: `wiki-reindex` skill
- Ground: cross-repo union ground from a parent directory

### Changed

- Docs: mdBook documentation site; README/wiki accuracy fixes; restyled
  README/docs
- Docs: lead install instructions with the prebuilt-binary installer
- Removed the `globalize_markdown` tool from the MCP

### Fixed

- Daemon: degrade to baseline-only when cwd is above all repos
- Indexer: skip a missing corpus root with a warning instead of aborting
  the run

## [0.1.3](https://github.com/paulnsorensen/hallouminate/releases/tag/v0.1.3) - 2026-06-02

Initial public release.

### Added

- Core corpus slice: walker, hasher, chunker, summary, keywords, snippet
  extraction
- Storage/embedding backend: SQLite adapter, later swapped for LanceDB +
  text-splitter
- Embeddings + indexer pipeline; per-file rollup orchestrator + TOML config
  loader
- `clap`-derive CLI: `index`, `ground`, `config`, `hook` subcommands
- MCP server: `add_markdown` (with auto-indexing), `read_markdown`,
  `delete_markdown`, `config validate`
- IPC daemon so MCP tools share one LanceDB handle; watcher, lifecycle
  commands, wiki globalize
- Repo-level `.hallouminate/config.toml` auto-discovery
- Weighted RRF reranker biased toward FTS
- Wiki defaults: default to repo wiki, `list_tree`, auto-maintained
  `index.md`
- Dense embeddings, opt-in at first, then defaulted on with the
  snowflake-arctic model; curated 384-dim model menu
- Config: warn on an unregistered `.hallouminate/wiki/` in `show`/`validate`
- Markdown linting on `add_markdown`, returning advisory warnings
- Daemon: version-skew self-heal, multi-root reads
- Skill pack: hallouminate skill pack + release-skills workflow; wiki
  lifecycle skills (init, query, ingest)
- MCP: `line_numbers` option for `read_markdown`

### Changed

- Sandbox: migrated from raw libc syscalls to rustix, then to cap-std
- Daemon: hardened dispatch path validation, mtime handling, and telemetry
- Cached ensured search indexes; hardened docs, style, telemetry

### Fixed

- Embeddings: use canonical HuggingFace repo ids for embedding and
  tokenizer loading
- Wiki: skip YAML frontmatter when reading the `index.md` H1 gloss
- Daemon: surface a serialize failure as an Internal error, not a null
  success
- MCP: resolve daemon cwd from client roots
- Sandbox: log the canonicalize fallback; restore explicit `0o755` mode on
  intermediate dir creates
- CI: pin `scorecard-action` to v2.4.3
- Release: install protoc for binary builds; idempotent re-runs; fix the
  ort/ONNX binary build; literal-match the crates.io publish guard; native
  arm runner for aarch64-linux
