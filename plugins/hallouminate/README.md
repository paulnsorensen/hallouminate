# Hallouminate skill pack

A cross-harness plugin that installs
[hallouminate](https://github.com/paulnsorensen/hallouminate) and bootstraps
your first LLM-authored, per-repo wiki.

## Install

| Harness | Install |
| --- | --- |
| **Claude Code** | `/plugin marketplace add paulnsorensen/hallouminate` → `/plugin install hallouminate@hallouminate` |
| **Codex** | `codex plugin marketplace add paulnsorensen/hallouminate`, restart, then `codex plugin add hallouminate@hallouminate` |
| **Copilot CLI** | `copilot plugin marketplace add paulnsorensen/hallouminate` → `copilot plugin install hallouminate@hallouminate` |
| **OMP** | `/marketplace add paulnsorensen/hallouminate` → `/marketplace install hallouminate@hallouminate` |
| **Cursor** | Teams/Enterprise: import `https://github.com/paulnsorensen/hallouminate` under **Plugins → Team Marketplaces**. Local: clone, copy or symlink `plugins/hallouminate` to `~/.cursor/plugins/local/hallouminate`, then reload/restart Cursor. |
| **Gemini CLI** | `gemini extensions install ./plugins/hallouminate --consent`; for an extracted release archive, use `./hallouminate-skills-<version>/plugins/hallouminate` instead. |
| **opencode** | Copy `skills/` to `~/.config/opencode/skills/` and register `hallouminate serve` in `opencode.json`. |

Claude Code users can then run `/hallouminate:install`. The install skill is
model-invocable on every harness, so asking the agent to "install hallouminate"
starts the same workflow.

## What `/install` does

The `install` skill walks you from zero to a working wiki:

1. **Platform check** — prebuilt targets on Apple Silicon macOS, x64/arm64
   Linux and x64 Windows. Intel macOS requires a source build.
2. **Install** — prebuilt-binary cascade: `npm install -g hallouminate`
   (preferred) → `hallouminate-installer.sh` (macOS/Linux) or
   `hallouminate-installer.ps1` (Windows) → `cargo binstall` →
   `cargo install --locked` source fallback. No Rust toolchain or `protoc`
   needed on supported prebuilt targets. Windows requires the
   [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe).
3. **MCP** — the bundled `.mcp.json` registers `hallouminate serve`
   declaratively; `claude mcp add --scope user` survives as the user-scope
   fallback. After a Windows install, restart the harness from an environment
   with the updated user PATH.
4. **Config** — `hallouminate config init` + `validate`.
5. **Socratic discovery** — asks where the wiki should live, what to capture
   first, who reads it, and how to handle git.
6. **Seed** — `hallouminate init-repo <name>` writes the repo-layer
   `.hallouminate/config.toml` tenant plus the wiki skeleton, and narrates the
   first daemon spawn.
7. **Author** — writes a first, grounded wiki page via `add_markdown`.
8. **Index & verify** — indexes and proves it with a `ground` query.
9. **Commit** — branches and commits the scaffolding with git.

## Harvest local agent memory

`wiki-harvest-memory` curates durable, repository-specific knowledge from local
Claude Code or Codex memories into an existing wiki. It rejects secrets,
personal and transient state, verifies candidates against the current repo, and
requires a redacted user review before the first write.

Invoke it explicitly with `/hallouminate:wiki-harvest-memory claude` in Claude
Code or `$wiki-harvest-memory codex` in Codex; pass `both` to review both local
stores. Claude's `disable-model-invocation` flag keeps the skill out of model
context until invocation. Codex's `allow_implicit_invocation: false` policy
prevents implicit invocation.

## Audit wiki claims

Invoke `/hallouminate:wiki-audit <page or claim>` in Claude Code or
`$wiki-audit <page or claim>` in Codex. The skill does not run implicitly in
either harness. It compares specific statements with their original sources and
reports broken or uncertain citation locations without blocking normal writes.

The audit distinguishes source checks, facts the owner can confirm, and choices
the owner can make. Only an explicit answer from the responding owner is saved
under `## Audit` on the same page. The skill leaves the original text intact.
It records no reading history and treats page labels as metadata, not approval.

## Session-start hook

The pack ships a `SessionStart` hook in `hooks/hooks.json`. It runs
`hallouminate index --background` in the session directory. The daemon queues
the catch-up and the hook returns at once. The hook prints nothing and always
exits 0, even when `hallouminate` or the daemon is missing.

Claude Code loads `hooks/hooks.json` from the plugin root on its own. Codex
loads it through `hooks` in `.codex-plugin/plugin.json`. Codex 0.160 lists
`hooks` as stable and `plugin_hooks` as removed. Older builds may need the
`plugin_hooks` flag (`codex features enable plugin_hooks`). Codex asks you to
review and trust the hook before it first runs.

The hook matcher is `startup|resume`, so it does not run on clear or compact.
The hook starts the index command in the background and exits at once.

To disable only this hook, use `/hooks` in Codex (or decline it in the trust
review), or the plugin hook controls in Claude Code. `codex features disable
hooks` disables all hooks, not only this one. You can also delete
`hooks/hooks.json` from a local copy.

## Templates

`templates/wiki-entry.md` is the formal shape of a wiki entry — search
frontmatter (`type`, `title`, `description`, `tags`), optional lifecycle
frontmatter, H1, footnote citations, provenance footer.
`templates/roadmap/` holds the roadmap `index.md` + goal-file pair in exactly
the format [milknado](https://github.com/paulnsorensen/milknado) imports:
author with `/wiki-roadmap`, then `milknado roadmap import <slug>` seeds the
roadmap into an executable graph with no rework.

## Layout

```text
plugins/hallouminate/
├── .claude-plugin/plugin.json     # Claude Code and OMP metadata
├── .codex-plugin/plugin.json      # Codex plugin manifest
├── .cursor-plugin/plugin.json     # Cursor plugin manifest
├── plugin.json                    # Copilot CLI plugin manifest
├── gemini-extension.json          # Gemini CLI extension manifest
├── .mcp.json                      # shared declarative MCP registration
├── hooks/hooks.json               # SessionStart hook (Claude Code, Codex)
├── skills/                        # install and wiki workflows
├── templates/                     # wiki-entry and roadmap templates
└── README.md
```

When copying just `skills/`, include `skills/references/`. These shared
instructions are not extra skills. Resolve their links from the installed
`SKILL.md`, not the repository being documented.

Marketplace manifests live at the repository root: Claude Code, Copilot CLI,
and OMP use `.claude-plugin/marketplace.json`; Codex uses
`.agents/plugins/marketplace.json`; Cursor uses
`.cursor-plugin/marketplace.json`. `tests/plugin_manifests.rs` pins every
manifest to the crate version in `Cargo.toml`. The `release-skills` workflow
publishes versioned plugin-pack archives on every `v*` release tag.
