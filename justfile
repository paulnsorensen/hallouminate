set unstable
set lists
# hallouminate dev commands — run `just` to list recipes.
#
# rustup honors rust-toolchain.toml (the crate's MSRV). protoc must be
# installed locally for the lancedb build script:
#   macOS:  brew install protobuf
#   Debian: sudo apt-get install -y protobuf-compiler

default:
    @just --list

# Canonical local gate. No args runs fmt, clippy, build, and tests; targeted
# Cargo commands use the same cross-worktree verification lease.
[unix]
[script("python3")]
[positional-arguments]
verify *args:
    import runpy
    runpy.run_path("scripts/verify.py", run_name="__main__")

[windows]
[script("python")]
[positional-arguments]
verify *args:
    import runpy
    runpy.run_path("scripts/verify.py", run_name="__main__")

# Compatibility routes retained for contributors and release automation.
ci: verify

llm: (verify "--fix")

# Build once before workers start. Keep compiler work inside the existing lease.
bdd *args:
    uv sync --locked
    just verify cargo build --locked -p hallouminate --bin hallouminate
    just verify cargo run --locked -p hallouminate -- config download --config tests/bdd/tokenizer.toml
    just bdd-check {{quote(args)}}

# CI reuses its built binary and warmed tokenizer cache.
bdd-check *args:
    uv run --locked pytest tests/bdd --collect-only -q
    uv run --locked pytest tests/bdd -n 0 {{quote(args)}}
    uv run --locked pytest tests/bdd -n 2 {{quote(args)}}

# Measure the production fusion baseline against the Jina-v1 diagnostic arm.
eval-measure:
    HALLOUMINATE_EVAL_OUTPUT=.context/issue-288-eval-results.json just verify cargo test -p hallouminate --test eval_ground_recall eval_ground_recall_measure -- --ignored --nocapture --exact

# Measure only the production fusion baseline, without comparison. CI uses this
# for baseline updates; the output has the shape of eval/baseline.json.
eval-measure-baseline:
    HALLOUMINATE_EVAL_OUTPUT=.context/eval-baseline-measurement.json just verify cargo test -p hallouminate --test eval_ground_recall eval_ground_recall_measure_baseline -- --ignored --nocapture --exact

# Enforce the committed production fusion baseline without a crossencoder.
eval:
    just verify cargo test -p hallouminate --test eval_ground_recall eval_ground_recall_enforce -- --ignored --nocapture --exact

# Validate the manifest and question set together. Cheap and safe — this is
# the one a human runs locally before any bench-* recipe below. Defaults
# target the committed example fixtures, so `just bench-validate` passes
# today; point at the real dataset once it exists and is frozen:
# `just bench-validate eval/agent-bench/manifest.toml eval/agent-bench/questions.json`.
# Do not create empty manifest.toml/questions.json stubs to make this pass —
# an empty file would validate clean and defeat the freeze discipline the
# whole benchmark rests on.
bench-validate manifest='eval/agent-bench/manifest.example.toml' questions='eval/agent-bench/questions.example.json':
    just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{manifest}}
    just verify cargo run -q -p agent-bench --bin bench-validate-questions -- --questions {{questions}} --manifest {{manifest}}

# Author one subject repo's wiki under a token budget. Cost-bearing: spends
# real model tokens. Validates the given manifest first so authoring never
# runs against a drifted manifest. Deliberately does NOT validate a question
# set: the protocol freezes the wiki first and authors questions second, and
# bench-validate-questions enforces count and per-repo tag floors that no
# question set can meet before the wiki it describes exists.
bench-author repo budget manifest:
    @echo "bench-author: cost-bearing run — spends real model tokens"
    just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{manifest}}
    just verify cargo run -q -p agent-bench --bin bench-author -- --manifest {{manifest}} --repo {{repo}} --budget-tokens {{budget}} --out-dir eval/agent-bench/wikis/{{repo}}

# Live subject sweeps are blocked until model authentication can be isolated.
bench-run manifest questions arm='both' runs='10':
    @echo "bench-run: cost-bearing sweeps are blocked until model authentication can be isolated"
    results_dir="$(just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{quote(manifest)}} --print-results-dir)" && \
      just verify cargo run -q -p agent-bench --bin bench-validate-questions -- --questions {{quote(questions)}} --manifest {{quote(manifest)}} --check-freeze && \
      just verify cargo run -q -p agent-bench --bin bench-run -- --manifest {{quote(manifest)}} --questions {{quote(questions)}} --arm {{quote(arm)}} --runs {{quote(runs)}} --out-dir "$results_dir"

# Grade sessions against the question set. Cost-bearing: spends real judge
# tokens. Validates the given manifest/questions dataset first so grading
# never runs against a drifted dataset.
bench-judge manifest questions:
    @echo "bench-judge: cost-bearing run — spends real judge tokens"
    results_dir="$(just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{quote(manifest)}} --print-results-dir)" && \
      just verify cargo run -q -p agent-bench --bin bench-validate-questions -- --questions {{quote(questions)}} --manifest {{quote(manifest)}} --check-freeze && \
      just verify cargo run -q -p agent-bench --bin bench-judge -- --manifest {{quote(manifest)}} --sessions "$results_dir/sessions.jsonl" --questions {{quote(questions)}} --out "$results_dir/grades.jsonl"

# Calibrate the automated judge against a human-labelled grades.jsonl.
# Cost-bearing: spends real judge tokens. Validates the given
# manifest/questions dataset first so calibration never runs against a
# drifted dataset.
bench-judge-calibrate manifest questions human_grades:
    @echo "bench-judge-calibrate: cost-bearing run — spends real judge tokens"
    results_dir="$(just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{quote(manifest)}} --print-results-dir)" && \
      just verify cargo run -q -p agent-bench --bin bench-validate-questions -- --questions {{quote(questions)}} --manifest {{quote(manifest)}} --check-freeze && \
      just verify cargo run -q -p agent-bench --bin bench-judge -- --manifest {{quote(manifest)}} --sessions "$results_dir/sessions.jsonl" --questions {{quote(questions)}} --out "$results_dir/grades.jsonl" --calibrate {{quote(human_grades)}}

# Aggregate sessions and grades into report.json/report.md. Not
# cost-bearing: reads already-recorded records, spends no model tokens.
# Still freeze-checks the dataset first: reporting against a drifted
# question set is as wrong as running against one.
bench-report manifest questions:
    results_dir="$(just verify cargo run -q -p agent-bench --bin bench-validate-manifest -- --manifest {{quote(manifest)}} --print-results-dir)" && \
      just verify cargo run -q -p agent-bench --bin bench-validate-questions -- --questions {{quote(questions)}} --manifest {{quote(manifest)}} --check-freeze && \
      just verify cargo run -q -p agent-bench --bin bench-report -- --manifest {{quote(manifest)}} --sessions "$results_dir/sessions.jsonl" --grades "$results_dir/grades.jsonl" --questions {{quote(questions)}} --out-dir "$results_dir" --seed 42

# Build every fuzz target on the nightly pinned in fuzz/rust-toolchain.toml.
fuzz-build:
    cp Cargo.lock fuzz/Cargo.lock
    RUSTUP_TOOLCHAIN="$(sed -n 's/^channel = "\(.*\)"$/\1/p' fuzz/rust-toolchain.toml)" just verify cargo fuzz build --fuzz-dir fuzz --debug-assertions

# Fuzz one target, e.g. `just fuzz claim_marks 300`. Crash inputs land in fuzz/artifacts/.
fuzz target seconds="60": fuzz-build
    mkdir -p fuzz/corpus/{{target}}
    cd fuzz && RUSTUP_TOOLCHAIN="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)" cargo fuzz run --debug-assertions {{target}} corpus/{{target}} seeds ../.hallouminate/wiki -- -dict=markdown.dict -max_total_time={{seconds}}

# Prepare a new release bump PR: crate version, lockfile, and plugin manifests.
prepare-release version:
    #!/usr/bin/env bash
    set -euo pipefail

    version='{{version}}'
    if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$ ]]; then
        echo "version must be SemVer without a leading v: $version" >&2
        exit 2
    fi

    git diff --quiet HEAD || { echo "working tree dirty — commit first" >&2; exit 1; }
    git diff --cached --quiet || { echo "index dirty — commit first" >&2; exit 1; }
    git fetch origin main --tags

    if [ "$(git branch --show-current)" != main ]; then
        echo "prepare-release must start from main" >&2
        exit 1
    fi
    if [ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]; then
        echo "main is not up to date with origin/main" >&2
        exit 1
    fi

    branch="release/v$version"
    if git show-ref --verify --quiet "refs/heads/$branch" || git ls-remote --exit-code --heads origin "$branch" >/dev/null 2>&1; then
        echo "release branch already exists: $branch" >&2
        exit 1
    fi
    if git show-ref --verify --quiet "refs/tags/v$version" || git ls-remote --exit-code --tags origin "refs/tags/v$version" >/dev/null 2>&1; then
        echo "release tag already exists: v$version" >&2
        exit 1
    fi
    if gh release view "v$version" >/dev/null 2>&1; then
        echo "GitHub release already exists: v$version" >&2
        exit 1
    fi

    git switch -c "$branch"
    python3 - "$version" <<'PY'
    import json
    import re
    import sys
    from pathlib import Path

    version = sys.argv[1]

    cargo = Path("Cargo.toml")
    lines = cargo.read_text().splitlines()
    in_workspace_package = False
    version_set = False
    for index, line in enumerate(lines):
        if line == "[workspace.package]":
            in_workspace_package = True
            continue
        if in_workspace_package and line.startswith("["):
            in_workspace_package = False
        if in_workspace_package and not version_set and line.startswith("version = "):
            lines[index] = f'version = "{version}"'
            version_set = True
        if re.match(r"hallouminate-(domain|adapters|config|daemon) = ", line):
            lines[index] = re.sub(r'version = "[^"]*"', f'version = "{version}"', line)
    if not version_set:
        raise SystemExit("Cargo.toml [workspace.package].version not found")
    cargo.write_text("\n".join(lines) + "\n")

    for manifest in [
        Path("plugins/hallouminate/.claude-plugin/plugin.json"),
        Path("plugins/hallouminate/.codex-plugin/plugin.json"),
        Path("plugins/hallouminate/plugin.json"),
        Path("plugins/hallouminate/.cursor-plugin/plugin.json"),
        Path("plugins/hallouminate/gemini-extension.json"),
        Path("npm/package.json"),
    ]:
        data = json.loads(manifest.read_text())
        data["version"] = version
        manifest.write_text(json.dumps(data, indent=2) + "\n")
    PY

    cargo update -p hallouminate --precise "$version"
    just ci

    git add Cargo.toml Cargo.lock npm/package.json \
        plugins/hallouminate/.claude-plugin/plugin.json \
        plugins/hallouminate/.codex-plugin/plugin.json \
        plugins/hallouminate/plugin.json \
        plugins/hallouminate/.cursor-plugin/plugin.json \
        plugins/hallouminate/gemini-extension.json
    git commit -m "chore(release): bump version to $version"
    git push -u origin "$branch"
    gh pr create --base main --head "$branch" --title "chore(release): bump version to $version" --body "Release bump for v$version."

# Release a prepared version from main by pushing v<version>, which triggers dist, crates.io, and skills workflows.
release version:
    #!/usr/bin/env bash
    set -euo pipefail

    version='{{version}}'
    if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$ ]]; then
        echo "version must be SemVer without a leading v: $version" >&2
        exit 2
    fi

    git diff --quiet HEAD || { echo "working tree dirty — commit first" >&2; exit 1; }
    git diff --cached --quiet || { echo "index dirty — commit first" >&2; exit 1; }
    git fetch origin main --tags

    if [ "$(git branch --show-current)" != main ]; then
        echo "release must run from main after the release PR is merged" >&2
        exit 1
    fi
    if [ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]; then
        echo "main is not up to date with origin/main" >&2
        exit 1
    fi

    manifest_version="$(cargo metadata --no-deps --format-version=1 | jq -r '.packages[] | select(.name == "hallouminate") | .version')"
    claude_version="$(jq -r .version plugins/hallouminate/.claude-plugin/plugin.json)"
    codex_version="$(jq -r .version plugins/hallouminate/.codex-plugin/plugin.json)"
    copilot_version="$(jq -r .version plugins/hallouminate/plugin.json)"
    cursor_version="$(jq -r .version plugins/hallouminate/.cursor-plugin/plugin.json)"
    gemini_version="$(jq -r .version plugins/hallouminate/gemini-extension.json)"
    if [ "$manifest_version" != "$version" ] || [ "$claude_version" != "$version" ] || [ "$codex_version" != "$version" ] || [ "$copilot_version" != "$version" ] || [ "$cursor_version" != "$version" ] || [ "$gemini_version" != "$version" ]; then
        echo "version mismatch: Cargo=$manifest_version Claude=$claude_version Codex=$codex_version Copilot=$copilot_version Cursor=$cursor_version Gemini=$gemini_version target=$version" >&2
        exit 1
    fi

    if git show-ref --verify --quiet "refs/tags/v$version" || git ls-remote --exit-code --tags origin "refs/tags/v$version" >/dev/null 2>&1; then
        echo "release tag already exists: v$version" >&2
        exit 1
    fi
    if gh release view "v$version" >/dev/null 2>&1; then
        echo "GitHub release already exists: v$version" >&2
        exit 1
    fi

    ci_run="$(gh run list --branch main --commit "$(git rev-parse HEAD)" --workflow CI --json databaseId,conclusion --jq '.[0] | select(.conclusion == "success") | .databaseId')"
    if [ -z "$ci_run" ]; then
        echo "latest CI run for HEAD is not green" >&2
        exit 1
    fi
    # CI skips Windows for a push with no Windows-affected change. A release
    # needs the Windows result for the commit that gets the tag.
    if [ "$(gh run view "$ci_run" --json jobs --jq 'any(.jobs[]; .name == "Windows MSVC verification" and .conclusion == "success")')" != true ]; then
        echo "CI did not verify Windows for HEAD. Run: gh workflow run ci.yml --ref main" >&2
        exit 1
    fi

    git tag "v$version"
    git push origin "v$version"

# Move v<version> to HEAD and push, retriggering release.yml + publish-crates.yml + release-skills.yml.
re-tag version:
    @git diff --quiet HEAD || { echo "working tree dirty — commit first"; exit 1; }
    -gh release delete v{{version}} --yes
    -git push origin :refs/tags/v{{version}}
    -git tag -d v{{version}}
    git tag v{{version}}
    git push origin v{{version}}

# Regenerate docs/assets/demo.gif; needs the hallouminate binary and vhs on PATH.
demo:
    docs/assets/demo-setup.sh
