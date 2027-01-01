//! Cross-manifest drift test for the plugin pack (issue #107).
//!
//! The plugin pack ships native manifests for Claude Code, Codex, Copilot CLI,
//! Cursor, and Gemini CLI, plus declarative MCP registration and marketplace
//! files. These must agree with each other and with the crate version in
//! `Cargo.toml`, or installs silently drift.
//!
//! opencode has no plugin-manifest convention — it loads the MCP server and
//! skills directly (`opencode.json` + `~/.config/opencode/skills/`), so the
//! pack ships no `.opencode-plugin/` manifest for this test to pin.

use std::path::{Path, PathBuf};

use hallouminate_domain::corpus::{self, INDEX_END_MARKER, INDEX_START_MARKER};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read_json(relative: &str) -> serde_json::Value {
    let path = repo_root().join(relative);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn str_at<'a>(value: &'a serde_json::Value, pointer: &str, file: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("{file}: missing string at {pointer}"))
}

#[test]
fn plugin_manifests_share_the_crate_name() {
    let manifests = [
        ("plugins/hallouminate/.claude-plugin/plugin.json", "claude"),
        ("plugins/hallouminate/.codex-plugin/plugin.json", "codex"),
        ("plugins/hallouminate/plugin.json", "copilot"),
        ("plugins/hallouminate/.cursor-plugin/plugin.json", "cursor"),
        ("plugins/hallouminate/gemini-extension.json", "gemini"),
    ];
    for (path, harness) in manifests {
        let manifest = read_json(path);
        assert_eq!(
            str_at(&manifest, "/name", path),
            "hallouminate",
            "{harness} manifest must share the crate name"
        );
    }
}

#[test]
fn plugin_versions_match_the_crate_version() {
    let crate_version = env!("CARGO_PKG_VERSION");
    let manifests = [
        "plugins/hallouminate/.claude-plugin/plugin.json",
        "plugins/hallouminate/.codex-plugin/plugin.json",
        "plugins/hallouminate/plugin.json",
        "plugins/hallouminate/.cursor-plugin/plugin.json",
        "plugins/hallouminate/gemini-extension.json",
    ];
    for path in manifests {
        let manifest = read_json(path);
        assert_eq!(
            str_at(&manifest, "/version", path),
            crate_version,
            "{path} version drifted from Cargo.toml"
        );
    }
}

#[test]
fn claude_marketplace_resolves_to_the_plugin_directory() {
    // The installer resolves `plugins[].source` relative to the repo root and
    // ignores `metadata.pluginRoot` (issue #118), so `source` must carry the
    // full payload path. Mirror the codex sibling's flat resolution; do not
    // reintroduce `pluginRoot`.
    let marketplace = read_json(".claude-plugin/marketplace.json");
    let entry = marketplace
        .pointer("/plugins")
        .and_then(|p| p.as_array())
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|p| p.pointer("/name").and_then(|n| n.as_str()) == Some("hallouminate"))
        })
        .expect("marketplace.json: no plugin entry named hallouminate");
    let source = str_at(entry, "/source", "marketplace.json");
    assert_eq!(source, "./plugins/hallouminate");
    assert_is_plugin_dir(&repo_root().join(source));
}

#[test]
fn codex_marketplace_resolves_to_the_plugin_directory() {
    let marketplace = read_json(".agents/plugins/marketplace.json");
    assert_eq!(
        str_at(&marketplace, "/name", ".agents/plugins/marketplace.json"),
        "hallouminate",
        "codex marketplace must have a stable install selector"
    );
    assert_eq!(
        str_at(
            &marketplace,
            "/plugins/0/name",
            ".agents/plugins/marketplace.json",
        ),
        "hallouminate",
        "codex marketplace entry must name the plugin"
    );
    let path = str_at(
        &marketplace,
        "/plugins/0/source/path",
        ".agents/plugins/marketplace.json",
    );
    assert_eq!(path, "./plugins/hallouminate");
    assert_eq!(
        str_at(
            &marketplace,
            "/plugins/0/source/source",
            ".agents/plugins/marketplace.json",
        ),
        "local",
        "codex marketplace must keep a local path source"
    );
    assert_is_plugin_dir(&repo_root().join(path));
}

#[test]
fn cursor_marketplace_resolves_to_the_plugin_directory() {
    let marketplace = read_json(".cursor-plugin/marketplace.json");
    assert_eq!(
        str_at(&marketplace, "/name", ".cursor-plugin/marketplace.json"),
        "hallouminate"
    );
    assert_eq!(
        str_at(
            &marketplace,
            "/plugins/0/name",
            ".cursor-plugin/marketplace.json",
        ),
        "hallouminate"
    );
    let source = str_at(
        &marketplace,
        "/plugins/0/source",
        ".cursor-plugin/marketplace.json",
    );
    assert_eq!(source, "plugins/hallouminate");
    assert_is_plugin_dir(&repo_root().join(source));
}

#[test]
fn codex_plugin_manifest_declares_bundled_components() {
    let codex = read_json("plugins/hallouminate/.codex-plugin/plugin.json");
    assert_eq!(
        str_at(&codex, "/skills", "codex plugin.json"),
        "./skills/",
        "codex plugin must expose the bundled skills"
    );
    assert_eq!(
        str_at(&codex, "/mcpServers", "codex plugin.json"),
        "./.mcp.json",
        "codex plugin must expose the bundled MCP config"
    );
    assert_eq!(
        str_at(&codex, "/author/name", "codex plugin.json"),
        "Paul Sorensen",
        "codex plugin must include required author metadata"
    );
    assert_eq!(
        str_at(&codex, "/interface/displayName", "codex plugin.json"),
        "Hallouminate",
        "codex plugin must include required interface metadata"
    );
}

#[test]
fn session_start_hook_runs_background_index_and_always_exits_zero() {
    let hooks = read_json("plugins/hallouminate/hooks/hooks.json");
    let events = hooks
        .pointer("/hooks")
        .and_then(|v| v.as_object())
        .expect("hooks.json must wrap events in a top-level `hooks` object");
    assert_eq!(
        events.keys().collect::<Vec<_>>(),
        ["SessionStart"],
        "the pack declares only the SessionStart event"
    );
    let groups = events["SessionStart"].as_array().expect("group array");
    assert_eq!(groups.len(), 1, "exactly one SessionStart group");
    let handlers = groups[0]["hooks"].as_array().expect("handler array");
    assert_eq!(
        groups[0]["matcher"], "startup|resume",
        "hook must skip clear and compact sources"
    );
    assert_eq!(handlers.len(), 1, "exactly one SessionStart handler");
    assert_eq!(handlers[0]["type"], "command");
    let timeout = handlers[0]["timeout"].as_u64().expect("numeric timeout");
    assert!(
        (1..=30).contains(&timeout),
        "hook must stay short: {timeout}"
    );
    let command = handlers[0]["command"].as_str().expect("command string");
    assert!(
        command.contains("hallouminate index --background"),
        "{command}"
    );

    let codex = read_json("plugins/hallouminate/.codex-plugin/plugin.json");
    assert_eq!(
        str_at(&codex, "/hooks", "codex plugin.json"),
        "./hooks/hooks.json",
        "codex plugin must reference the shared hook file"
    );

    #[cfg(unix)]
    check_session_start_hook_execution(command);
}

#[cfg(unix)]
fn check_session_start_hook_execution(command: &str) {
    let empty = tempfile::tempdir().expect("tempdir");
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .env("PATH", empty.path())
        .status()
        .expect("run hook command");
    assert_eq!(
        status.code(),
        Some(0),
        "hook must exit 0 when hallouminate is missing"
    );

    let bin = tempfile::tempdir().expect("tempdir");
    let fake = bin.path().join("hallouminate");
    std::fs::write(&fake, "#!/bin/sh\nsleep 5\n").expect("write fake binary");
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod fake binary");
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let started = std::time::Instant::now();
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .env("PATH", path)
        .status()
        .expect("run hook command");
    assert_eq!(status.code(), Some(0));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "hook must detach the index command: {:?}",
        started.elapsed()
    );
}

#[test]
fn copilot_plugin_manifest_declares_bundled_components() {
    let copilot = read_json("plugins/hallouminate/plugin.json");
    assert_eq!(
        str_at(&copilot, "/name", "copilot plugin.json"),
        "hallouminate"
    );
    assert_eq!(
        str_at(&copilot, "/skills", "copilot plugin.json"),
        "./skills/"
    );
    assert_eq!(
        str_at(&copilot, "/mcpServers", "copilot plugin.json"),
        "./.mcp.json"
    );
}

#[test]
fn cursor_plugin_manifest_declares_bundled_components() {
    let cursor = read_json("plugins/hallouminate/.cursor-plugin/plugin.json");
    assert_eq!(
        str_at(&cursor, "/skills", "cursor plugin.json"),
        "./skills/"
    );
    assert_eq!(
        str_at(&cursor, "/mcpServers", "cursor plugin.json"),
        "./.mcp.json"
    );
}

#[test]
fn gemini_extension_declares_the_bundled_server() {
    let gemini = read_json("plugins/hallouminate/gemini-extension.json");
    assert_eq!(
        str_at(
            &gemini,
            "/mcpServers/hallouminate/command",
            "gemini-extension.json",
        ),
        "hallouminate"
    );
    assert_eq!(
        gemini.pointer("/mcpServers/hallouminate/args"),
        Some(&serde_json::json!(["serve"]))
    );
}

#[test]
fn payload_mcp_json_registers_the_path_binary_serve_command() {
    let mcp = read_json("plugins/hallouminate/.mcp.json");
    assert_eq!(
        str_at(&mcp, "/mcpServers/hallouminate/command", ".mcp.json"),
        "hallouminate",
        ".mcp.json must invoke the PATH binary, not an absolute path"
    );
    assert_eq!(
        mcp.pointer("/mcpServers/hallouminate/args"),
        Some(&serde_json::json!(["serve"])),
        ".mcp.json args must be exactly [\"serve\"]"
    );
}

fn assert_is_plugin_dir(resolved: &Path) {
    assert!(
        resolved.join(".claude-plugin/plugin.json").is_file(),
        "{} does not contain .claude-plugin/plugin.json",
        resolved.display()
    );
    assert!(
        resolved.join(".codex-plugin/plugin.json").is_file(),
        "{} does not contain .codex-plugin/plugin.json",
        resolved.display()
    );
    assert!(
        resolved.join("plugin.json").is_file(),
        "{} does not contain Copilot plugin.json",
        resolved.display()
    );
    assert!(
        resolved.join(".cursor-plugin/plugin.json").is_file(),
        "{} does not contain .cursor-plugin/plugin.json",
        resolved.display()
    );
    assert!(
        resolved.join("gemini-extension.json").is_file(),
        "{} does not contain gemini-extension.json",
        resolved.display()
    );
    assert!(
        resolved.join("skills/install/SKILL.md").is_file(),
        "{} does not contain the install skill",
        resolved.display()
    );
}

#[test]
fn release_workflow_tag_trigger_stays_anchored_at_v() {
    // The double-publish risk: a `skills-v*` or greedy `**` tag trigger would
    // re-fire release-skills.yml on the `skills-v` tag this workflow itself
    // creates, publishing a second release. Only the `v[0-9]+` pattern is safe.
    let path = repo_root().join(".github/workflows/release-skills.yml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let workflow: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));

    // serde_yaml_ng parses bare `on` as Value::String("on") (YAML 1.2 semantics —
    // only true/false are booleans, not on/off/yes/no).
    let tags = workflow
        .get("on")
        .and_then(|o| o.get("push"))
        .and_then(|p| p.get("tags"))
        .and_then(|t| t.as_sequence())
        .expect("release-skills.yml: on.push.tags must be a sequence");

    // Exactly the anchored crate-tag pattern must be present.
    let tag_strs: Vec<&str> = tags
        .iter()
        .map(|v| v.as_str().expect("tag pattern must be a string"))
        .collect();
    assert_eq!(
        tag_strs,
        ["v[0-9]+.[0-9]+.[0-9]+*"],
        "release-skills.yml on.push.tags must equal exactly [\"v[0-9]+.[0-9]+.[0-9]+*\"]"
    );

    // Every entry must start with `v` (anchored). No `skills-v` or `**` globs.
    for pattern in &tag_strs {
        assert!(
            pattern.starts_with('v'),
            "tag pattern {pattern:?} must start with 'v' to stay anchored"
        );
        assert!(
            !pattern.starts_with("skills-v"),
            "tag pattern {pattern:?} must not start with 'skills-v' (re-trigger risk)"
        );
        assert!(
            !pattern.starts_with("**"),
            "tag pattern {pattern:?} must not be a greedy ** glob"
        );
    }
}

#[test]
fn release_workflow_packages_every_marketplace() {
    let path = repo_root().join(".github/workflows/release-skills.yml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let workflow: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));

    let pull_request_paths = workflow
        .get("on")
        .and_then(|on| on.get("pull_request"))
        .and_then(|pull_request| pull_request.get("paths"))
        .and_then(|paths| paths.as_sequence())
        .expect("release-skills.yml: on.pull_request.paths must be a sequence");
    for required in [".agents/**", ".cursor-plugin/**"] {
        let mut found = false;
        for path in pull_request_paths {
            if path.as_str() == Some(required) {
                found = true;
                break;
            }
        }
        assert!(found, "release-skills.yml must run for {required}");
    }

    let env = workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("release-skills"))
        .and_then(|job| job.get("env"))
        .expect("release-skills.yml: jobs.release-skills.env must exist");
    for (variable, expected) in [
        ("MARKETPLACE", ".claude-plugin/marketplace.json"),
        ("CODEX_MARKETPLACE", ".agents/plugins/marketplace.json"),
        ("CURSOR_MARKETPLACE", ".cursor-plugin/marketplace.json"),
    ] {
        assert_eq!(
            env.get(variable).and_then(|value| value.as_str()),
            Some(expected),
            "release-skills.yml must bind {variable} to {expected}"
        );
    }

    let steps = workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("release-skills"))
        .and_then(|job| job.get("steps"))
        .and_then(|steps| steps.as_sequence())
        .expect("release-skills.yml: jobs.release-skills.steps must be a sequence");
    let mut package_run = None;
    for step in steps {
        if step.get("name").and_then(|name| name.as_str()) == Some("Package skill pack") {
            package_run = step.get("run").and_then(|run| run.as_str());
            break;
        }
    }
    let package_run =
        package_run.expect("release-skills.yml: 'Package skill pack' step must have a run field");
    for variable in ["$MARKETPLACE", "$CODEX_MARKETPLACE", "$CURSOR_MARKETPLACE"] {
        assert!(
            package_run.contains(variable),
            "skill archive must copy {variable}"
        );
    }

    let mut release_run = None;
    for step in steps {
        if step.get("name").and_then(|name| name.as_str()) == Some("Create GitHub Release") {
            release_run = step.get("run").and_then(|run| run.as_str());
            break;
        }
    }
    let release_run = release_run
        .expect("release-skills.yml: 'Create GitHub Release' step must have a run field");
    for route in [
        "OMP:",
        "Codex:",
        "Copilot CLI:",
        "Cursor Teams/Enterprise:",
        "Gemini CLI",
    ] {
        assert!(
            release_run.contains(route),
            "release notes must mention the {route} install route"
        );
    }
}

#[test]
fn every_pack_skill_opens_with_description_frontmatter() {
    // Local mirror of the "Validate skill frontmatter" CI step in
    // release-skills.yml, so a broken SKILL.md fails `cargo test` before push.
    let skills_dir = repo_root().join("plugins/hallouminate/skills");
    let mut checked = Vec::new();
    for entry in std::fs::read_dir(&skills_dir).expect("read skills dir") {
        let entry = entry.expect("dir entry").path();
        let skill = entry.join("SKILL.md");
        if !skill.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&skill)
            .unwrap_or_else(|e| panic!("read {}: {e}", skill.display()));
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some("---"),
            "{}: SKILL.md must open with a --- frontmatter block",
            skill.display()
        );
        let frontmatter: Vec<&str> = lines.take_while(|line| *line != "---").collect();
        assert!(
            frontmatter.iter().any(|l| l.starts_with("description:")),
            "{}: frontmatter is missing a description:",
            skill.display()
        );
        checked.push(
            entry
                .file_name()
                .expect("skill dir name")
                .to_string_lossy()
                .into_owned(),
        );
    }
    for required in [
        "install",
        "wiki-audit",
        "wiki-ingest",
        "wiki-init",
        "wiki-query",
        "wiki-roadmap",
        "wiki-harvest-memory",
    ] {
        assert!(
            checked.contains(&required.to_string()),
            "pack skill {required} is missing its SKILL.md (found: {checked:?})"
        );
    }
}

#[test]
fn sensitive_pack_skills_are_explicit_only() {
    for name in ["wiki-harvest-memory", "wiki-audit"] {
        let skill = read_pack_file(&format!("plugins/hallouminate/skills/{name}/SKILL.md"));
        let frontmatter: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(frontmatter_block(&skill)).expect("parse skill frontmatter");
        assert_eq!(
            frontmatter
                .get("disable-model-invocation")
                .and_then(serde_yaml_ng::Value::as_bool),
            Some(true),
            "{name}: Claude must hide the skill from model context and allow only explicit invocation"
        );

        let agent = read_pack_file(&format!(
            "plugins/hallouminate/skills/{name}/agents/openai.yaml"
        ));
        let agent: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&agent).expect("parse Codex skill metadata");
        assert_eq!(
            agent
                .get("policy")
                .and_then(|policy| policy.get("allow_implicit_invocation"))
                .and_then(serde_yaml_ng::Value::as_bool),
            Some(false),
            "{name}: Codex must prevent implicit invocation"
        );
    }
}

fn read_pack_file(relative: &str) -> String {
    let path = repo_root().join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// First non-blank line after the closing `---` fence — the H1-first rule's
/// subject for both hallouminate's chunker and milknado's `extract_title`.
fn first_body_line(text: &str) -> &str {
    let body = text
        .splitn(3, "---\n")
        .nth(2)
        .expect("template must open with a ---fenced frontmatter block");
    body.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

/// Content between the two `---` fences.
fn frontmatter_block(text: &str) -> &str {
    text.split("---\n")
        .nth(1)
        .expect("template must open with a ---fenced frontmatter block")
}

/// True when the frontmatter block (not the body) carries a `key:` line.
fn frontmatter_has_key(text: &str, key: &str) -> bool {
    frontmatter_block(text).lines().any(|l| l.starts_with(key))
}

/// Identity keys that milknado's `RoadmapDocument` requires in `index.md`.
const ROADMAP_INDEX_IDENTITY: &[&str] = &["kind: roadmap", "slug: <roadmap-slug>"];
/// Identity keys that milknado's `GoalDocument` requires in each goal file.
const ROADMAP_GOAL_IDENTITY: &[&str] =
    &["kind: goal", "slug: <goal-slug>", "roadmap: <roadmap-slug>"];

#[test]
fn roadmap_templates_match_the_milknado_import_contract() {
    // Pins the shape milknado's `roadmap import` consumes (milknado
    // src/milknado/domains/wiki/: importer.py + _serialize.py): a leading
    // frontmatter block (stamping `created` via set_frontmatter_field errors
    // without one), a `created:` key that keys the deterministic wiki_ref,
    // and an H1-first title. model.py also requires `kind` and `slug` on
    // every file, and `roadmap` on a goal. Harvest markers stay out —
    // `milknado roadmap export` appends and owns them.
    for (relative, identity) in [
        (
            "plugins/hallouminate/templates/roadmap/index.md",
            ROADMAP_INDEX_IDENTITY,
        ),
        (
            "plugins/hallouminate/templates/roadmap/goal.md",
            ROADMAP_GOAL_IDENTITY,
        ),
    ] {
        let text = read_pack_file(relative);
        for key in identity {
            assert!(
                frontmatter_has_key(&text, key),
                "{relative}: frontmatter must carry {key:?}"
            );
        }
        assert!(
            text.starts_with("---\n"),
            "{relative}: must open with a frontmatter block"
        );
        assert!(
            frontmatter_has_key(&text, "created:"),
            "{relative}: frontmatter must carry created:"
        );
        assert!(
            first_body_line(&text).starts_with("# "),
            "{relative}: first body line must be the H1 title"
        );
        assert!(
            !text.contains("milknado:harvest"),
            "{relative}: harvest markers are milknado-owned"
        );
    }
    let goal = read_pack_file("plugins/hallouminate/templates/roadmap/goal.md");
    assert!(
        frontmatter_has_key(&goal, "prereqs:"),
        "goal template frontmatter must carry prereqs:"
    );
    for required in ["\n## Intent", "\n## Acceptance"] {
        assert!(
            goal.contains(required),
            "goal template must carry {required:?}"
        );
    }
    assert!(
        !goal.contains("## Outcome"),
        "goal template must not pre-add the milknado-owned Outcome section"
    );
}

#[test]
fn wiki_entry_template_follows_the_authoring_conventions() {
    // The conventions SERVER_INSTRUCTIONS pins (src/adapters/mcp/tools.rs):
    // optional frontmatter with the recognized lifecycle keys, H1 as the
    // first body line, footnote citations.
    let text = read_pack_file("plugins/hallouminate/templates/wiki-entry.md");
    assert!(text.starts_with("---\n"), "must demo the frontmatter block");
    for key in ["status:", "last_verified:", "sources:"] {
        assert!(
            frontmatter_has_key(&text, key),
            "frontmatter must demo {key}"
        );
    }
    assert!(
        first_body_line(&text).starts_with("# "),
        "first body line must be the H1 title"
    );
    assert!(
        text.contains("[^1]"),
        "must demo the footnote citation convention"
    );
}

#[test]
fn wiki_roadmap_skill_points_at_the_shipped_templates() {
    let skill = read_pack_file("plugins/hallouminate/skills/wiki-roadmap/SKILL.md");
    assert!(
        skill.contains("templates/roadmap/"),
        "skill must reference the roadmap templates"
    );
    assert!(
        skill.contains("milknado roadmap import"),
        "skill must name the import command the format serves"
    );
    // The skill inlines index/goal skeletons for harnesses that copy only
    // SKILL.md; pin the same contract tokens the template files carry so
    // skeleton drift fails this gate too.
    for token in ["created:", "prereqs:", "## Intent", "## Acceptance"] {
        assert!(
            skill.contains(token),
            "skill's inline skeletons must carry {token:?}"
        );
    }
    for (heading, identity) in [
        ("### index.md skeleton", ROADMAP_INDEX_IDENTITY),
        ("### goal skeleton", ROADMAP_GOAL_IDENTITY),
    ] {
        let (_, section) = skill
            .split_once(heading)
            .unwrap_or_else(|| panic!("skill must carry {heading:?}"));
        for key in identity {
            assert!(
                frontmatter_has_key(section, key),
                "{heading}: frontmatter must carry {key:?}"
            );
        }
    }
}

#[test]
fn wiki_ingest_asks_before_it_changes_a_roadmap_goal() {
    let authoring = read_pack_file("plugins/hallouminate/skills/references/authoring.md");
    let (_, write) = authoring
        .split_once("\n## Write\n")
        .expect("authoring.md must carry the Write section");
    let (_, rule) = write
        .split_once("- **Roadmap goal:**")
        .expect("Write must carry the roadmap goal rule");
    for required in [
        "`roadmaps/<slug>/<goal>.md`",
        "`## Intent` or `## Acceptance`",
        "explicit approval of the exact new text",
        "no user to ask",
    ] {
        assert!(
            rule.contains(required),
            "roadmap goal rule lacks: {required}"
        );
    }

    let ingest = read_pack_file("plugins/hallouminate/skills/wiki-ingest/SKILL.md");
    let (_, phase) = ingest
        .split_once("## Phase 4 — Write")
        .expect("wiki-ingest must carry the write phase");
    let (phase, _) = phase
        .split_once("Before journaling, verify the complete topic-and-source write set")
        .expect("wiki-ingest must write before it verifies");
    assert!(
        phase.contains("apply **Roadmap goal**"),
        "wiki-ingest write phase must point to the roadmap goal rule"
    );
}

#[test]
fn template_frontmatter_parses_with_the_crates_own_parser() {
    // The placeholders (`<YYYY-MM-DD>`, inline `#` comments) must still form a
    // valid YAML mapping: split_frontmatter is fail-soft, and a malformed
    // block stays in the body — polluting chunks at index time and defeating
    // milknado's `created` stamping (set_frontmatter_field needs a parseable
    // leading block).
    for relative in [
        "plugins/hallouminate/templates/wiki-entry.md",
        "plugins/hallouminate/templates/roadmap/index.md",
        "plugins/hallouminate/templates/roadmap/goal.md",
    ] {
        let text = read_pack_file(relative);
        let (frontmatter, body, _) = corpus::split_frontmatter(&text);
        assert!(
            frontmatter.is_some(),
            "{relative}: frontmatter must parse as a YAML mapping"
        );
        assert!(
            body.trim_start().starts_with("# "),
            "{relative}: the parser-stripped body must open with the H1"
        );
    }
    let entry = read_pack_file("plugins/hallouminate/templates/wiki-entry.md");
    let (frontmatter, _, _) = corpus::split_frontmatter(&entry);
    assert_eq!(
        frontmatter.expect("entry frontmatter").status,
        Some(corpus::LifecycleStatus::Draft),
        "wiki-entry must demo a recognized lifecycle status"
    );
}

#[test]
fn roadmap_index_template_carries_the_daemon_index_markers() {
    // With the marker pair present, the daemon maintains the goal link list
    // between them; if the markers drift from the constants the daemon
    // matches, the template silently opts out of auto link-list maintenance.
    let text = read_pack_file("plugins/hallouminate/templates/roadmap/index.md");
    assert!(
        text.contains(INDEX_START_MARKER) && text.contains(INDEX_END_MARKER),
        "roadmap index template must carry the daemon's exact marker pair"
    );
}

#[test]
fn release_workflow_guards_against_double_publish() {
    // Two safety invariants in release-skills.yml prevent a second `gh release
    // create` from running on a tag whose release already exists, and prevent a
    // version/tag mismatch from silently shipping the wrong pack.
    let path = repo_root().join(".github/workflows/release-skills.yml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let workflow: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));

    let steps = workflow
        .get("jobs")
        .and_then(|j| j.get("release-skills"))
        .and_then(|j| j.get("steps"))
        .and_then(|s| s.as_sequence())
        .expect("release-skills.yml: jobs.release-skills.steps must be a sequence");

    let release_run = steps
        .iter()
        .find(|s| s.get("name").and_then(|n| n.as_str()) == Some("Create GitHub Release"))
        .and_then(|s| s.get("run"))
        .and_then(|r| r.as_str())
        .expect("release-skills.yml: 'Create GitHub Release' step must have a run field");

    // The existing-release branch: check before creating, refresh assets with
    // --clobber instead of double-publishing.
    assert!(
        release_run.contains("gh release view"),
        "'Create GitHub Release' must check for an existing release with `gh release view`"
    );
    assert!(
        release_run.contains("--clobber"),
        "'Create GitHub Release' must refresh existing assets with --clobber (not double-publish)"
    );

    // The version/tag mismatch guard lives in the 'Read pack version' step.
    let ver_run = steps
        .iter()
        .find(|s| s.get("name").and_then(|n| n.as_str()) == Some("Read pack version"))
        .and_then(|s| s.get("run"))
        .and_then(|r| r.as_str())
        .expect("release-skills.yml: 'Read pack version' step must have a run field");

    // The comparison that aborts when the pushed tag doesn't match plugin.json.
    assert!(
        ver_run.contains("\"$GITHUB_REF_NAME\" != \"v$v\""),
        "'Read pack version' must guard against tag/plugin-version mismatch via GITHUB_REF_NAME != v$v"
    );
}
