---
title: "Installation"
---

The preferred path is npm — a prebuilt binary with no Rust toolchain, no
`protoc`, no compile. Build from source with cargo only if your platform has no
prebuilt, or you want a development checkout.

## npm (recommended)

The npm package is a thin shim: its postinstall downloads the prebuilt
`hallouminate` binary for your platform from the matching GitHub release.

```sh
npm install -g hallouminate   # persistent — puts `hallouminate` on PATH
npx hallouminate --version    # or one-off, no global install
```

An MCP client can also launch the server as `npx -y hallouminate serve`
without any global install — the first run pays the binary download.

## Prebuilt-binary installer

Same prebuilts without npm — downloads `hallouminate` for your platform and
adds it to your PATH. On macOS and Linux:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.sh | sh
```

Verify the installation with `hallouminate --version`.

Prebuilt binaries are published for each release:

| Platform | Target |
| --- | --- |
| macOS, Apple Silicon | `aarch64-apple-darwin` |
| Linux, arm64 | `aarch64-unknown-linux-gnu` (glibc ≥ 2.39) |
| Linux, x86-64 | `x86_64-unknown-linux-gnu` (glibc ≥ 2.39) |
| Windows, x86-64 | `x86_64-pc-windows-msvc` |

Re-run the one-liner any time to upgrade to the latest release. On Intel Mac,
or an older glibc, build from source with cargo below.

### Windows (x64)

Install the [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe).
The npm package uses the matching Windows ZIP release. Alternatively, run the
native installer in PowerShell (no WSL or Rust toolchain required).

The installer accepts `RemoteSigned`, `Unrestricted`, and `Bypass` execution
policies. If `Get-ExecutionPolicy` reports another policy and your local policy
permits it, run `Set-ExecutionPolicy -Scope Process -ExecutionPolicy RemoteSigned`
first to enable the installer for the current session.

```powershell
irm https://github.com/paulnsorensen/hallouminate/releases/latest/download/hallouminate-installer.ps1 | iex
```

The installer adds its installation directory (normally `$HOME\.cargo\bin` or
`$env:CARGO_HOME\bin` if set) to your user PATH. Open a new PowerShell window
to pick up the change and verify the installation:

```powershell
hallouminate --version
```

Restart your MCP client from an environment with the updated PATH so it can
launch `hallouminate serve`. Windows ARM64 has no native prebuilt.

## From crates.io

Builds from source, so it works on any platform with a Rust toolchain — at the
cost of compiling native dependencies (a few minutes).

### Prerequisites

- A Rust toolchain (`cargo`) — see <https://rustup.rs>.
- `protoc` (the Protocol Buffers compiler) — the `lancedb` build needs it.
  - macOS: `brew install protobuf`
  - Debian/Ubuntu: `apt install protobuf-compiler`
  - Windows: `choco install protoc` (when using Chocolatey).
- For Windows source builds, the MSVC Rust toolchain and Visual Studio C++
  Build Tools with the Windows SDK. From a checkout, `just verify` runs the
  native verification gate using Python and produces `target/debug/hallouminate.exe`.

```sh
cargo install hallouminate --locked
```

The binary installs to `~/.cargo/bin/hallouminate` (`hallouminate.exe` on
Windows) by default. Make sure `~/.cargo/bin` is on your PATH.

## From source

Same prerequisites as crates.io. Clone and build:

```sh
git clone https://github.com/paulnsorensen/hallouminate.git
cd hallouminate
cargo build --release
```

The binary lands in `target/release/hallouminate` (`target/release/hallouminate.exe`
on Windows).

## Install for your harness

Every integration launches the same `hallouminate serve` stdio server.

### Plugin (recommended)

The plugin pack is the preferred integration: one install registers the MCP
server (bundled `.mcp.json`) **and** the wiki skills
(`/hallouminate:install`, wiki authoring workflows). Install it through the
harness-native route:

| Harness | Install the plugin / skills | MCP registration |
| --- | --- | --- |
| **Claude Code** | `/plugin marketplace add paulnsorensen/hallouminate` → `/plugin install hallouminate@hallouminate` | Bundled `.mcp.json`; user fallback: `claude mcp add hallouminate --scope user -- hallouminate serve` |
| **Codex** | `codex plugin marketplace add paulnsorensen/hallouminate`, restart, then `codex plugin add hallouminate@hallouminate` (or install from `/plugins`) | Bundled `.mcp.json` |
| **Copilot CLI** | `copilot plugin marketplace add paulnsorensen/hallouminate` → `copilot plugin install hallouminate@hallouminate` | Bundled `.mcp.json` |
| **OMP** | `/marketplace add paulnsorensen/hallouminate` → `/marketplace install hallouminate@hallouminate` | Bundled Claude-compatible `.mcp.json` |
| **Cursor** | Teams/Enterprise: import `https://github.com/paulnsorensen/hallouminate` under **Plugins → Team Marketplaces**. Local: clone, copy or symlink `plugins/hallouminate` to `~/.cursor/plugins/local/hallouminate`, then reload/restart Cursor. | Bundled `.mcp.json` through the Cursor manifest |
| **Gemini CLI** | From a checkout: `gemini extensions install ./plugins/hallouminate --consent`. From an extracted release archive: `gemini extensions install ./hallouminate-skills-<version>/plugins/hallouminate --consent`. | Inline in `gemini-extension.json`; bundled skills are auto-discovered |
| **opencode** | Copy `plugins/hallouminate/skills/` to `~/.config/opencode/skills/` | Add `{ "mcp": { "hallouminate": { "type": "local", "command": ["hallouminate", "serve"] } } }` to `opencode.json` |

### Without the plugin: skills + MCP by hand

The plugin is a convenience wrapper — both halves can be wired manually:

- **MCP** — register the stdio server directly:
  - Claude Code: `claude mcp add hallouminate --scope user -- hallouminate serve`
  - opencode: the `opencode.json` snippet from the table above
  - Any other MCP client: launch `hallouminate serve` over stdio — or
    `npx -y hallouminate serve` to skip the PATH install entirely (first run
    pays the binary download)
- **Skills** — copy
  [`plugins/hallouminate/skills/`](https://github.com/paulnsorensen/hallouminate/tree/main/plugins/hallouminate/skills)
  into your harness's skills directory (Claude Code: `~/.claude/skills/`;
  opencode: `~/.config/opencode/skills/`). Skills are optional — the MCP
  tools work without them.

`hallouminate serve` auto-spawns the daemon if none is running, so there is no
separate process to manage.

## Bootstrap a config

```sh
hallouminate config init       # scaffold the XDG baseline config
hallouminate config validate   # confirm it parses
```

See [Configuration](/hallouminate/config/) for what goes in the config and how the
XDG baseline merges with a repo-layer `.hallouminate/config.toml`.
