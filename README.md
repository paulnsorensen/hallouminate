# 🧀 hallouminate 🧀

[![CI](https://img.shields.io/github/actions/workflow/status/paulnsorensen/hallouminate/ci.yml?branch=main&label=CI&style=flat-square)](https://github.com/paulnsorensen/hallouminate/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/hallouminate?style=flat-square)](https://crates.io/crates/hallouminate)
[![License: MIT](https://img.shields.io/github/license/paulnsorensen/hallouminate?style=flat-square)](LICENSE)
[![Latest release](https://img.shields.io/github/v/release/paulnsorensen/hallouminate?style=flat-square)](https://github.com/paulnsorensen/hallouminate/releases/latest)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/paulnsorensen/hallouminate/badge)](https://scorecard.dev/viewer/?uri=github.com/paulnsorensen/hallouminate)
[![Conventional Commits](https://img.shields.io/badge/Conventional%20Commits-1.0.0-yellow?style=flat-square)](https://www.conventionalcommits.org)
[![Agent Skills](https://img.shields.io/badge/Agent%20Skills-spec-blueviolet?style=flat-square)](https://agentskills.io/specification)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-brightgreen?style=flat-square)](https://github.com/paulnsorensen/hallouminate/pulls)
[![Buy Me a Coffee](https://img.shields.io/badge/Buy_Me_a_Coffee-FFDD00?style=flat-square&logo=buymeacoffee&logoColor=black)](https://www.buymeacoffee.com/paulnsorensen)

**Persistent, repo-local knowledge for coding agents.**

hallouminate gives your coding agent a wiki it writes and searches — plain
markdown you review and commit with the code. The markdown files remain the
source of truth; hallouminate builds a derived local index so agents can
retrieve the right context without rereading the entire repository.

![Terminal demo: hallouminate answers a design question from the repository wiki, then shows the underlying markdown files](https://raw.githubusercontent.com/paulnsorensen/hallouminate/main/docs/assets/demo.gif)

- **Human-owned:** ordinary markdown in `.hallouminate/wiki/`, readable and
  editable with any text editor.
- **Agent-native:** a focused MCP surface for searching, reading, and safely
  updating the wiki.
- **Local-first:** embeddings and search run on your machine; no hosted account
  or content upload is required.
- **Repo-aware:** each repository gets its own wiki, with optional union search
  across repositories.

hallouminate is not a code-intelligence engine: it can index source files as
text, but it does not parse symbols, types, or call graphs. Pair it with your
code-search tools; use hallouminate for the durable knowledge those tools
cannot infer — the architecture, conventions, gotchas, and reasons behind a
design.

**[Install](#install)** · **[First run](#first-run)** ·
**[Full documentation](https://cheeselord.dev/hallouminate/)** ·
**[How it compares](https://cheeselord.dev/hallouminate/comparison/)**

## Install

The preferred install is via npm — the package is a thin shim whose
postinstall downloads the matching prebuilt binary from the GitHub release.
No Rust toolchain, no `protoc`:

```sh
npm install -g hallouminate   # persistent — puts `hallouminate` on PATH
npx hallouminate --version    # or one-off, no global install
```

On macOS and Linux, the prebuilt installer is also available:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.sh | sh
```

Prebuilts cover Apple-silicon macOS (`aarch64-apple-darwin`) and x86_64 /
aarch64 Linux (glibc ≥ 2.39), plus x86_64 Windows (MSVC). Re-run the install command any time to upgrade.

On x64 Windows, install the [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe),
then use npm as above or run the native installer in PowerShell.

The installer accepts `RemoteSigned`, `Unrestricted`, and `Bypass` execution
policies. If `Get-ExecutionPolicy` reports another policy and your local policy
permits it, run `Set-ExecutionPolicy -Scope Process -ExecutionPolicy RemoteSigned`
first to enable the installer for the current session.

```powershell
irm https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.ps1 | iex
```

The PowerShell installer adds its installation directory (normally
`$HOME\.cargo\bin` or `$env:CARGO_HOME\bin` if set) to your user PATH. Open a
new PowerShell window and run `hallouminate --version`. Restart your MCP client
from an environment with the updated PATH so it can launch `hallouminate serve`.
Windows ARM64 has no native prebuilt.

Other installation options:

```sh
cargo binstall hallouminate          # same prebuilts, via dist-manifest.json
cargo install hallouminate --locked  # source build — needs Rust + protoc
```

Source builds need `protoc` (the `lancedb` build dependency:
`brew install protobuf` / `apt install protobuf-compiler`); from a git
checkout, `cargo build --release` lands the binary at
`target/release/hallouminate`.

Intel macOS and older-glibc Linux have no prebuilt (`ort`/ONNX Runtime ships
no Intel-mac build — pykeio/ort#556); use the source build there. Windows source
builds require the MSVC Rust toolchain, Visual Studio C++ Build Tools with the
Windows SDK, and `protoc`. From a checkout, run `just verify`; the executable
is `target/debug/hallouminate.exe`.

The Windows verification gate also needs Python, `just`, ripgrep, and the Rust
`rustfmt` and `clippy` components. Enable Windows Developer Mode before running
the sandbox tests: they create symbolic links to verify filesystem containment.

Verify with `hallouminate --version`.

### Plugin setup (recommended)

The plugin pack is the preferred integration: one install registers the MCP
server (bundled `.mcp.json` launching `hallouminate serve`) **and** the wiki
skills (`/hallouminate:install`, wiki authoring workflows). Install it through
the harness-native route:

| Harness | Install the plugin / skills | MCP registration |
| --- | --- | --- |
| **Claude Code** | `/plugin marketplace add paulnsorensen/hallouminate` → `/plugin install hallouminate@hallouminate` | Bundled `.mcp.json`; user fallback: `claude mcp add hallouminate --scope user -- hallouminate serve` |
| **Codex** | `codex plugin marketplace add paulnsorensen/hallouminate`, restart, then `codex plugin add hallouminate@hallouminate` (or install from `/plugins`) | Bundled `.mcp.json` |
| **Copilot CLI** | `copilot plugin marketplace add paulnsorensen/hallouminate` → `copilot plugin install hallouminate@hallouminate` | Bundled `.mcp.json` |
| **OMP** | `/marketplace add paulnsorensen/hallouminate` → `/marketplace install hallouminate@hallouminate` | Bundled Claude-compatible `.mcp.json` |
| **Cursor** | Teams/Enterprise: import `https://github.com/paulnsorensen/hallouminate` under **Plugins → Team Marketplaces**. Local: clone, copy or symlink `plugins/hallouminate` to `~/.cursor/plugins/local/hallouminate`, then reload/restart Cursor. | Bundled `.mcp.json` through the Cursor manifest |
| **Gemini CLI** | From a checkout: `gemini extensions install ./plugins/hallouminate --consent`. From an extracted release archive: `gemini extensions install ./hallouminate-skills-<version>/plugins/hallouminate --consent`. | Inline in `gemini-extension.json`; bundled skills are auto-discovered |
| **opencode** | Copy `plugins/hallouminate/skills/` to `~/.config/opencode/skills/` | Add `{ "mcp": { "hallouminate": { "type": "local", "command": ["hallouminate", "serve"] } } }` to `opencode.json` |


To curate local Claude Code or Codex memories into the current repo wiki, invoke
`/hallouminate:wiki-harvest-memory claude` in Claude Code or
`$wiki-harvest-memory codex` in Codex. The skill cannot run implicitly; Claude
Code also keeps it out of model context until invocation. It presents a redacted
candidate review, then writes only the facts the user approves.

To check wiki claims against their original sources, explicitly invoke
`/hallouminate:wiki-audit <page or claim>` in Claude Code or
`$wiki-audit <page or claim>` in Codex. Citation checks are advisory. The
skill adds only the owner's explicit answers to the same page and leaves
the original prose unchanged.

### Without the plugin: skills + MCP by hand

The plugin is a convenience wrapper — both halves can be wired manually:

- **MCP** — register the stdio server directly:
  - Claude Code: `claude mcp add hallouminate --scope user -- hallouminate serve`
  - opencode: the `opencode.json` snippet from the table above
  - Any other MCP client: launch `hallouminate serve` over stdio — or
    `npx -y hallouminate serve` to skip the PATH install entirely (first run
    pays the binary download)
- **Skills** — copy [`plugins/hallouminate/skills/`](plugins/hallouminate/skills)
  into your harness's skills directory (Claude Code: `~/.claude/skills/`;
  opencode: `~/.config/opencode/skills/`). Skills are optional — the MCP
  tools work without them.

### First run

1. `hallouminate config init` — scaffold the XDG baseline config.
2. `hallouminate init-repo <name>` in your repo — seed
   `.hallouminate/config.toml` plus the wiki skeleton; the wiki becomes the
   `repo:<name>:wiki` corpus. Identical on every harness.
3. `hallouminate index` — build the index (auto-spawns the daemon and
   downloads the embedding model on first use).
4. `hallouminate ground "<a question your wiki answers>"` — prove the loop.

## Usage

`hallouminate serve` starts the stdio MCP server (auto-spawning the daemon if
none is running) — this is what an MCP client launches:

```sh
hallouminate serve
```

From a source checkout, run subcommands through cargo:

```sh
cargo run -- serve                       # stdio MCP server
cargo run -- index                       # bulk (re)index every configured corpus
cargo run -- ground "how does the daemon work"   # CLI semantic search
cargo run -- config show                 # print the effective merged config
```

## MCP

`hallouminate serve` starts a stdio MCP server. Every tool call takes a
required `cwd` argument: the absolute path of the directory the request
applies to. Pass your own active checkout — in a git worktree, the harness's
original working directory is often a different checkout from the one you
are working in, and passing the stale one silently reads and writes the
wrong worktree. Tools:

- `ground` — semantic search.
- `index` — bulk (re)build a corpus index.
- `corpus_stats` — index health for one corpus: indexed file count, total
  chunk rows, newest index timestamp, unindexed-file count, and zero-match
  include/exclude warnings.
- `list_corpora` — list every configured corpus.
- `list_files` — flat list of relative paths in a corpus.
- `list_tree` — the same files grouped into a directory tree, for
  progressive disclosure without reading every `index.md`.
- `add_markdown` — write a markdown file under the corpus' first root,
  atomic and no-symlink-follow, with auto-reindex of just that file.
  Returns advisory lint `warnings` (empty-destination links, empty mermaid
  blocks, heading-level jumps) without blocking or rewriting the content.
- `read_markdown` — verbatim UTF-8 file contents. Use before overwriting.
- `delete_markdown` — unlink the file and prune its rows from the index.
- `backlinks` — corpus-relative paths of every page that links to a given
  page via a `[[wikilink]]`.

Document paths (`path` on `add_markdown`, `read_markdown`, `delete_markdown`,
`backlinks`) are corpus-relative. Absolute paths and `..` traversal are
rejected.

Markdown content is stored verbatim — hallouminate imposes no schema.
Convention for LLM wiki authors: one topic per file, a file stem that matches
the slug, and `# Title` as the first line of the body. Each new topic page
opens with `type`, `title`, `description` and `tags` frontmatter, so that
search finds it.

## Config

The config lives at `$XDG_CONFIG_HOME/hallouminate/config.toml`
(`~/.config/hallouminate/config.toml` by default).

- `hallouminate config init` — scaffold a baseline config.
- `hallouminate config show` — print the effective merged config for the
  current working directory (baseline + repo layer).
- `hallouminate config validate` — parse and flag unknown top-level keys.
- `hallouminate config download` — pre-fetch the configured embedding model
  so the first `index` doesn't pay the download cost.

Corpus globs select which supported documents are indexed. The indexer handles
Markdown, plain text, reStructuredText, CSV, xlsx/xls/ods spreadsheets, and
text-layer PDFs. PDF chunks carry `page:N` breadcrumbs; image-only pages require
OCR and are skipped with a warning. For example:

```toml
[[corpus]]
name = "project-docs"
paths = ["~/Dev/project/docs"]
globs = ["**/*.md", "**/*.pdf"]
```

Include and exclude patterns match paths relative to each configured corpus
root. For example, `docs/**/*.md` selects root-level `docs/`, not `libs/docs/`.
Use `**/docs/**/*.md` to select both. The most-specific root owns files when
roots overlap. A single-file root matches patterns against its file name.
Absolute patterns are errors; no legacy matching or automatic rewrite exists.

`config validate` and `corpus_stats` report patterns with zero matches as
advisory warnings. Each warning names the corpus, root, rule kind, and pattern.
A valid empty corpus still succeeds. These warnings do not certify index freshness.

## Cross-repo union search

`ground` (and the read/list tools) resolve corpora relative to the directory
passed as `cwd`:

- **Inside a repo** — a `ground` call with **no explicit `corpus`** searches
  the _union_ of that repo's own `repo:<name>:wiki` with every other
  config-declared corpus — baseline-registered `[[repository]]` wikis,
  user-declared `[[corpus]]` entries, and each repository's
  `repo:<name>:corpus` source corpus when configured — fused as one ranking.
  The repo's own pages win score ties and keep reserved `top_files` slots.
- **Above all repos** (e.g. `cwd: ~/Dev`) — a `ground` call with **no explicit
  `corpus`** searches the _union_ of every effective corpus: discovered sub-repo
  wikis + baseline-registered `[[repository]]` wikis, plus user-declared
  `[[corpus]]` entries and each repository's `repo:<name>:corpus` source corpus
  when configured. The results are merged and re-ranked into one response, and
  **each hit is attributed to its source corpus** (file-level `corpus` plus
  per-chunk `provenance.corpus`).

The downward walk is bounded: it honours `.gitignore`, skips hidden
directories (except `.hallouminate` itself), caps its depth, and never scans
above the `cwd` directory. Walk-discovered wikis are deduped against the
baseline by resolved path; a discovered local config that collides with a
baseline repository of the same name wins, with a `cross-repo-union` warning
on the response rather than a silent shadow.

Passing an explicit `corpus` always pins the search to that one corpus,
unchanged. **Writes** (`add_markdown` / `delete_markdown`) still require an
explicit single-root corpus — the multi-root union is read- and search-only.

## How the daemon works

A long-lived local daemon owns the LanceDB ground directory, the repository
registry, and per-corpus mutation locks. The CLI and the stdio MCP server are
thin clients that use a Unix domain socket or a Windows named pipe.

- **Auto-spawn** — `hallouminate serve`, `index`, and `ground` start a
  detached daemon automatically when none is listening; there is nothing to
  start by hand.
- **Endpoint** — set `HALLOUMINATE_SOCKET` to an explicit full path to override
  the default and disable auto-spawn. The default on Unix is
  `<account-home>/.cache/hallouminate/daemon.sock`. On Windows it is
  `<account-home>\AppData\Local\hallouminate\daemon.sock`. The OS supplies
  the account home. On Windows this path identifies the named pipe.
- **Lifecycle** — `hallouminate daemon status` / `stop` / `restart`; bare
  `hallouminate daemon` runs it in the foreground. A lock permits only one
  daemon per endpoint.
- **Version-skew respawn** — after a binary upgrade, the next client pings
  the running daemon and compares versions; a mismatch stops the stale daemon
  and spawns a fresh one. No manual restart needed after upgrades.
- **Diagnostics** — anything the auto-spawned daemon emits before its logger
  is up (panics, early config errors) lands in
  `~/.local/state/hallouminate/daemon-bootstrap.log` (`$XDG_STATE_HOME`).
- **Process logs** — each process writes its own file in
  `$XDG_STATE_HOME/hallouminate/` (default `~/.local/state/hallouminate/`).
  Development builds use `hallouminate-dev` instead. The daemon writes
  `daemon.log`, or `daemon-<pid>.log` when another process holds the
  `daemon.log` lock. MCP servers write `serve-<pid>.log`, and CLI commands that
  log write `cli-<pid>.log`. New process logs and bootstrap captures are
  owner-only on Unix. They can contain sensitive diagnostics, including panic
  payloads. Each file rotates at 10 MiB into numbered archives. Pruning targets
  100 MiB across all files and skips files held by other writers. Lowering the
  file limit removes oversized removable archives; another live writer's files
  stay. Oversized records are dropped without copying their payload to stderr.
  Panics are logged as `hallouminate::panic` events when the log filter admits
  that target. The event has a stack backtrace only when `RUST_BACKTRACE=1` or
  `RUST_LIB_BACKTRACE=1` is set. Configure
  `[logging].max_file_bytes` / `max_total_bytes`, or override them with
  `HALLOUMINATE_LOG_MAX_FILE_BYTES` / `HALLOUMINATE_LOG_MAX_TOTAL_BYTES`.
  `[watch].failure_reminder_secs` defaults to 60 seconds; override it with
  `HALLOUMINATE_WATCH_FAILURE_REMINDER_SECS` or set `0` to disable suppression.
- **Operations log** — each operation appends JSON rows to
  `operations-YYYY-MM-DD.jsonl` in the same state directory (read with the glob
  `operations-*.jsonl`). Disable it with `[logging].operations = false`.
  `[logging].operations_max_total_bytes` is a retention target for all
  segments (default 50 MiB). The daemon deletes the oldest segments toward
  it, but it keeps the segment for the current UTC date, and clients do not
  delete segments.
  Schema and examples:
  [Operations log](https://paulnsorensen.github.io/hallouminate/operations-log/).
- **Windows** — the daemon uses a local named pipe restricted to the current
  account. `daemon stop`, `daemon restart`, and MCP use the same protocol as
  Linux and macOS. Windows ARM64 release artifacts are not provided.

## FAQ

### How do I turn embeddings off?

Dense embeddings are **on by default**, using the
`snowflake/snowflake-arctic-embed-s` model. On first index hallouminate
downloads that model and fuses its vector signal with lexical search.

To run lexically only — full-text search + ripgrep + rerank, no embedding
model downloaded (just the tokenizer used for chunking) — set `enabled = false`
in `~/.config/hallouminate/config.toml`:

```toml
[embeddings]
enabled = false
```

Changing the embedding mode (or model) for a ground directory that was already
indexed under a different mode trips the store's mismatch guard on the next
run. Delete the ground directory and re-run `hallouminate index` to rebuild:

```sh
rm -rf ~/.local/share/hallouminate/ground
hallouminate index
```

### Which embedding models are supported?

Set `embeddings.model` in your config to one of these (all embed to 384-dim
vectors). Omitting `embeddings.model` selects the default.

| Model | Notes |
| --- | --- |
| `snowflake/snowflake-arctic-embed-s` | **Default.** English, symmetric retrieval. |
| `BAAI/bge-small-en-v1.5` | English, symmetric retrieval. |
| `intfloat/multilingual-e5-small` | Multilingual, asymmetric retrieval; no quantized variant. |

## Skill pack

A cross-harness plugin pack ships in this repo under
[`plugins/hallouminate`](plugins/hallouminate): skills for installing
hallouminate and authoring wikis, plus MCP registration for each supported
plugin format. Claude Code and OMP use `.claude-plugin/marketplace.json`,
Codex uses `.agents/plugins/marketplace.json`, Copilot CLI uses the payload's
root `plugin.json`, Cursor uses `.cursor-plugin/`, and Gemini CLI uses
`gemini-extension.json` — see the [install matrix](#plugin-setup-recommended).
`tests/plugin_manifests.rs` pins every manifest to the crate version, and the
`release-skills` workflow publishes versioned plugin-pack archives on every
`v*` release tag.

## License

MIT — see [LICENSE](LICENSE).
