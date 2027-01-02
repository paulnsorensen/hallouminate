---
name: install
description: Install hallouminate and bootstrap the user's first LLM-authored per-repo wiki. Use when the user runs /install from the hallouminate skill pack, or asks to "install hallouminate", "set up hallouminate", "get hallouminate working", or "start a hallouminate wiki" on a machine without a working install. Do NOT use when the binary already works — route a brand-new wiki to wiki-init and new content to wiki-ingest.
argument-hint: "[target repo path]"
allowed-tools: AskUserQuestion, Read, Write, Edit, Bash(npm:*), Bash(curl:*), Bash(sh:*), Bash(uname:*), Bash(cargo:*), Bash(rustup:*), Bash(hallouminate:*), Bash(git:*), Bash(claude:*), Bash(codex:*), Bash(copilot:*), Bash(gemini:*), Bash(which:*), Bash(command:*), Bash(protoc:*)
---

# Install hallouminate & start your first wiki

You are guiding the user from zero to a working hallouminate install with a
first, indexed wiki page — committed to git. Work through the phases in order.
Narrate briefly; do **not** dump this whole document back to the user.

`hallouminate` is a markdown-corpus indexer: an LLM authors per-repo wikis
through an MCP surface (`add_markdown` / `read_markdown` / `delete_markdown` /
`ground`) and queries them semantically. The filesystem is the source of truth;
wikis live under `<repo>/.hallouminate/wiki/`.

If the user passed a target repo path as an argument, treat that as the wiki's
home and skip the "where" question in Phase 5.

## Phase 1 — Platform check

On macOS or Linux, run `uname -sm`. On native Windows, run
`[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture` in
PowerShell. Prebuilt binaries exist for:

| Platform check | target |
| --- | --- |
| `Darwin arm64` | aarch64-apple-darwin |
| `Linux aarch64` | aarch64-unknown-linux-gnu |
| `Linux x86_64` | x86_64-unknown-linux-gnu |
| Windows `X64` | x86_64-pc-windows-msvc |

- **Windows x64**: native prebuilt binaries and the MCP server are supported.
  Use PowerShell for the installer and ensure the
  [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe)
  is installed. No WSL or Rust toolchain is required for prebuilt installs.
- **Windows ARM64**: no native release artifact is published.
- **Intel macOS (`Darwin x86_64`)**: no prebuilt — the `ort` (ONNX Runtime)
  dependency ships no x86_64-darwin binary. Say so loudly and go straight to
  the source build (Phase 2, step 4), which needs Rust and `protoc`.

## Phase 2 — Install the binary (cascade)

Try each step in order and stop at the first that leaves `hallouminate
--version` working. No Rust toolchain or `protoc` is needed unless you reach
step 4.

1. **npm (preferred, when `npm` is available):**

   ```sh
   npm install -g hallouminate
   ```

   The package is a thin shim — its postinstall downloads the prebuilt for the
   detected platform from the matching GitHub release and the global install
   puts `hallouminate` on PATH.

2. **Prebuilt installer (no node needed):**

   On macOS and Linux:

   ```sh
   curl --proto '=https' --tlsv1.2 -LsSf \
     https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.sh | sh
   ```

   On Windows x64, use PowerShell. The installer accepts `RemoteSigned`,
   `Unrestricted`, and `Bypass` execution policies. If `Get-ExecutionPolicy`
   reports another policy and local policy permits it, run
   `Set-ExecutionPolicy -Scope Process -ExecutionPolicy RemoteSigned` first to
   enable the installer for the current session.

   ```powershell
   irm https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.ps1 | iex
   ```

   The installer downloads the prebuilt for the detected platform and prints
   its installation directory (typically `~/.cargo/bin` or `~/.local/bin` on
   macOS and Linux). On Windows this is normally `$HOME\.cargo\bin`
   (or `$env:CARGO_HOME\bin` if set); the installer adds it to the user PATH.
   Restart the shell or refresh its PATH using the directory printed by the
   installer, then run `hallouminate --version` before continuing.

3. **cargo binstall (if already installed):** `cargo binstall hallouminate`
   — fetches the same prebuilt via the Release's `dist-manifest.json`.

4. **Source build (fallback; required on Intel macOS):** needs `cargo`
   (<https://rustup.rs>) and `protoc` (`brew install protobuf` on macOS,
   `sudo apt-get install -y protobuf-compiler` on Debian/Ubuntu, or
   `choco install protoc` on Windows with Chocolatey). On Windows x64, also
   install the MSVC Rust toolchain and Visual Studio C++ Build Tools with the
   Windows SDK. Then:

   ```sh
   cargo install hallouminate --locked
   ```

   This compiles native dependencies and takes a few minutes. Cargo installs
   to `~/.cargo/bin` by default, which must be on PATH.

## Phase 3 — Make the MCP tools available

The MCP server is `hallouminate serve` over stdio. Use the current harness's
plugin route when available:

- **Claude Code**: the installed plugin bundles `.mcp.json`. Install with
  `/plugin marketplace add paulnsorensen/hallouminate`, then
  `/plugin install hallouminate@hallouminate`. For user scope, or when the
  bundled registration has not loaded, run:

  ```sh
  claude mcp add hallouminate --scope user -- hallouminate serve
  ```

- **Codex**: run
  `codex plugin marketplace add paulnsorensen/hallouminate`, restart, then
  `codex plugin add hallouminate@hallouminate` (or install from `/plugins`).
  The plugin bundles the skills and `.mcp.json`.

- **Copilot CLI**: run
  `copilot plugin marketplace add paulnsorensen/hallouminate`, then
  `copilot plugin install hallouminate@hallouminate`. The root
  `plugin.json` exposes the bundled skills and `.mcp.json`.

- **OMP**: run `/marketplace add paulnsorensen/hallouminate`, then
  `/marketplace install hallouminate@hallouminate`. OMP consumes the
  Claude-compatible marketplace and payload.

- **Cursor**: for Teams/Enterprise, import
  `https://github.com/paulnsorensen/hallouminate` under
  **Plugins → Team Marketplaces**. For a local install, clone the repo, copy or
  symlink `plugins/hallouminate` to
  `~/.cursor/plugins/local/hallouminate`, then reload/restart Cursor. The
  Cursor manifest exposes the bundled skills and `.mcp.json`.

- **Gemini CLI**: from a checkout, run
  `gemini extensions install ./plugins/hallouminate --consent`. From an
  extracted versioned archive, use
  `./hallouminate-skills-<version>/plugins/hallouminate` instead. Gemini
  reads the inline MCP server from `gemini-extension.json` and auto-discovers
  `skills/`.

- **opencode**: add the MCP server to the active `opencode.json`:

  ```json
  {
    "mcp": {
      "hallouminate": {
        "type": "local",
        "command": ["hallouminate", "serve"]
      }
    }
  }
  ```

  Copy the skills to `~/.config/opencode/skills/`:

  ```sh
  cp -r plugins/hallouminate/skills/ ~/.config/opencode/skills/
  ```

- **Anything else**: any MCP client can launch `hallouminate serve` over
  stdio.

The hallouminate MCP tools (`ground`, `add_markdown`, `read_markdown`,
etc.) appear after the harness reloads its plugins or MCP servers. On Windows,
fully restart the harness from a new shell or another process with the updated
user PATH. If the tools have not loaded in this session, use the CLI for the
remaining phases.

Every MCP tool call takes a required `cwd` argument: the absolute path of
your own active checkout. In a git worktree, this can differ from the
harness's original directory. Passing the wrong one silently reads or writes
the wrong worktree.

## Phase 4 — Initialize config

Run `hallouminate config init` to write the XDG baseline config
(`~/.config/hallouminate/config.toml`), then `hallouminate config validate` to
confirm it parses. Don't hand-edit the baseline here — the per-repo wiki is
declared by a repo-layer config in Phase 6.

## Phase 5 — Plan one useful page

Use **First page** in [Plan the first entries](../references/bootstrap.md)
(relative to this SKILL.md). Keep discovery to 3–4 short `AskUserQuestion`
turns, reflecting each answer in one line:

1. Unless given a target, ask where the wiki belongs. Offer the current
   Git repository after checking `git rev-parse --show-toplevel`.
2. Agree on the first topic and audience using the shared questions.
3. Confirm permission to branch and commit. Agree on a branch name
   (for example, `hallouminate-wiki`).

## Phase 6 — Seed the repo

In the target repo, run the seeding subcommand (identical on every harness):

```sh
hallouminate init-repo <repo-name>          # seeds the current directory
# or: hallouminate init-repo <repo-name> --path <repo-root>
```

It writes `.hallouminate/config.toml` declaring the repo as a tenant
(`[[repository]]` with `path = "."`, which resolves against the repo root so it
works from any checkout or worktree) and a `.hallouminate/wiki/` skeleton. The
wiki becomes searchable as the `repo:<repo-name>:wiki` corpus. Choose a unique
`<repo-name>`, and do **not** also declare the same name in the XDG baseline,
or the two layers collide on the duplicate-name check. If a repo config already
exists, `init-repo` refuses; `--force` overwrites the config but never touches
an existing wiki.

**Narrate the first daemon spawn.** The first `hallouminate index` / `ground` /
`serve` after install auto-spawns a background daemon — the single owner of the
LanceDB ground directory. CLI and MCP talk to it over a Unix socket on macOS
and Linux or an account-restricted named pipe on Windows. Tell the user this
once so the background process isn't a surprise, and where to look:
`hallouminate daemon status` / `stop` / `restart`, with early-startup errors
landing in `~/.local/state/hallouminate/daemon-bootstrap.log`. The README's
"How the daemon works" section has the full lifecycle.

## Phase 7 — Author the first wiki page

Write the agreed page yourself from the repository evidence. Follow **Entry**
and **New page** in [Author wiki topics](../references/authoring.md),
relative to this SKILL.md. Prefer the `add_markdown` MCP tool with the
corpus seeded in Phase 6. Resolve its lint warnings.

If MCP has not loaded, use an atomic create-only write to
`.hallouminate/wiki/<slug>.md`. If the tool cannot guarantee this, stop
until MCP is available. A direct write returns no warnings, so check the
frontmatter block yourself. With either method, leave an occupied path
untouched and agree on a different path with the user before retrying.

## Phase 8 — Index & verify

If you wrote files directly (no `add_markdown`), run `hallouminate index` to
build the index. Then prove it end-to-end:

```sh
hallouminate ground "<a question the page answers>"
```

Show the user the hit. A real result confirms the daemon, index, and corpus
wiring all work.

## Phase 9 — Commit with git

Only with Phase 5 approval, create the agreed branch and commit the scaffolding
and first page:

```sh
git checkout -b <branch>
git add .hallouminate/
git commit -m "Add hallouminate wiki scaffolding and first page"
```

Show the diff and summarize what landed. Then offer next steps:

- Add more pages with `add_markdown` (or the CLI).
- Optionally install the auto-reindex git hooks: `hallouminate hook install`
  adds `post-commit` / `post-merge` hooks that re-index in the background.
- Query anytime with `hallouminate ground "<query>"` or the `ground` MCP tool.

## Done

Report the binary, MCP and config status, the seeded repo and the verified
first page. Say whether you committed it and how to grow the wiki.
