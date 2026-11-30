# Build channel paths

A compile-time marker decides the build channel of each `hallouminate` binary. A release build uses the `hallouminate` directories. A dev build uses separate `hallouminate-dev` directories, so a local `cargo build` never touches the store, the socket, or the logs of an installed release. Shipped in PR #790.[^790]

Why: before #790, a dev build migrated the shared store to schema v4. The installed nightly (schema v3) then failed to open it 144 times. Lock-race losers also wrote 436 errors to `daemon-bootstrap.log`.[^790]

## How the channel is decided

- `HALLOUMINATE_RELEASE_CHANNEL` is read at compile time with `option_env!` (`crates/hallouminate-config/src/channel.rs:18`).
- A non-empty marker gives `BuildChannel::Release`. A missing or empty marker gives `BuildChannel::Dev` (`channel.rs:45-51`).
- `app_dir()` returns `hallouminate` for release and `hallouminate-dev` for dev (`channel.rs:63-68`).
- `build_label()` returns the marker text, or `dev` when the marker is missing or empty (`channel.rs:25-31`).
- The workflows set the marker: `stable` in `release.yml` (`.github/workflows/release.yml:115-117`) and `nightly` in `nightly.yml` (`.github/workflows/nightly.yml:101`).
- crates.io: `cargo install` builds from a packaged crate, and no workflow sets the marker. `cargo package` writes `.cargo_vcs_info.json` into each packaged crate. `crates/hallouminate-config/build.rs` emits the marker `crates-io` when that file exists. An explicit non-empty marker wins. The pure function `crates_io_marker` in `crates/hallouminate-config/src/release_marker.rs` holds this decision. `build.rs` includes that file with `#[path]`, and its unit tests cover all cases (PR #861).

Nightly and stable are both release channels. They share one set of directories and one socket. [[daemon-version-skew]] decides which of them keeps the running daemon. That page uses "channel" for nightly versus stable, which is a different axis.

## Paths per channel

| Path | Release build | Dev build |
| --- | --- | --- |
| Default ground dir | `~/.local/share/hallouminate/ground` | `~/.local/share/hallouminate-dev/ground` |
| Default socket | `<account-home>/.cache/hallouminate/daemon.sock` | `<account-home>/.cache/hallouminate-dev/daemon.sock` |
| State dir | `$XDG_STATE_HOME/hallouminate` (or `~/.local/state/hallouminate`) | same, with `hallouminate-dev` |
| Process logs | `<state dir>/daemon.log`, `serve-<pid>.log`, `cli-<pid>.log` | same |
| Operations log | `<state dir>/operations-YYYY-MM-DD.jsonl` | same |
| Bootstrap log | `<state dir>/daemon-bootstrap.log` | same |
| Embed cache | `~/.cache/hallouminate/fastembed` | shared, the same path |

Before 2026-11-29, every process wrote one shared `<state dir>/hallouminate.log`. PR #788 replaced it with one file per process. See [[per-process-log-files]]. The operations log shipped on the same date in PR #755. See [[operations-log-implementation]].

Evidence:

- Ground dir: `ground_dir_for` formats `~/.local/share/{app_dir}/ground` (`crates/hallouminate-config/src/lib.rs:1643-1645`).
- Socket: `canonical_socket_path` joins `.cache/<app_dir>/daemon.sock` to the account home (`crates/hallouminate-daemon/src/socket.rs:112-117`). See [[daemon-canonical-identity-004]].
- State dir: `xdg::state_dir()` joins `app_dir` (`crates/hallouminate-config/src/xdg.rs:17-25`).
- Process logs: `logging::init` passes `xdg::state_dir()` to `install` (`crates/hallouminate/src/logging.rs:117-127`). The module doc names the three file families and the channel-aware `$XDG_STATE_HOME/<app dir>/` path (fixed in PR #861).
- Operations log: `OpLog::from_config` resolves the state directory (`crates/hallouminate-daemon/src/oplog/writer.rs:117`).
- Bootstrap log: `crates/hallouminate-daemon/src/bootstrap.rs:83`.

A dev build has its own socket. So its `serve` never connects to, or restarts, the installed daemon.

## What stays shared: the embed cache

`[embeddings].cache_dir` defaults to `~/.cache/hallouminate/fastembed` in both channels (`crates/hallouminate-config/src/lib.rs:28`). Model files are immutable downloads with no store schema, so sharing is safe (`lib.rs:110-114`). The eval baseline also records this path as part of its embedding identity (`eval/baseline.json:7`). A per-channel default would change that identity on each dev build and download every model again.

## `--version` shows the channel

`hallouminate --version` prints `hallouminate <version> (<label>)`, for example `hallouminate 0.12.2 (stable)` (`crates/hallouminate/src/cli.rs:70`, `cli.rs:76-85`). A dev build prints `(dev)`. A crates.io build prints `(crates-io)`. The test is `version_output_names_the_build_channel` (`cli.rs:521-531`).

## Config: `ground_dir` follows the channel

- The `config init` template no longer pins `ground_dir`. The key is a comment that names both defaults (`crates/hallouminate/src/cli/config-default.toml:67-68`).
- A dev build redirects only the old release default. `isolate_dev_ground_dir` maps `~/.local/share/hallouminate/ground`, as a literal or tilde-expanded path, to the dev default (`crates/hallouminate-config/src/lib.rs:1646-1660`). `normalize` prints a notice when it remaps. A `static Once` limits the notice to one per process, because the daemon parses config on each request (PR #861).
- Any other explicit `ground_dir` stays as written, also on a dev build. A user who points a dev build at a custom store still shares that store.
- Tests: `dev_build_redirects_only_the_release_ground_dir` (`lib.rs:4243-4259`), `old_template_ground_dir_follows_the_build_channel` (`lib.rs:4205`), and `repo_layer_legacy_ground_dir_follows_the_build_channel` (`lib.rs:4223`).

Why remap the old default: config files that an older `config init` wrote pin the release path. Without the remap, a dev build reads that file and opens the release store again.

## Gotcha: a release that loses the marker ships dev paths

If a release workflow drops `HALLOUMINATE_RELEASE_CHANNEL`, the binary is a dev build. Installed users then move to empty `hallouminate-dev` directories and a separate socket. Two guards stop this:

- release.yml "Guard release channel" unpacks each dist archive, runs the binary's `--version`, and fails unless the line ends with ` (stable)` (`.github/workflows/release.yml:188-229`).
- nightly.yml "Guard release channel" runs `target/release/hallouminate --version` and fails unless the line ends with ` (nightly)` (`.github/workflows/nightly.yml:151-165`).

The release guard was rehearsed on a PR before it shipped. See [[release-ceremony]].

## Related

- [[daemon-canonical-identity-004]] — the default socket is one per build channel.
- [[daemon-and-cli]] — socket resolution and the single-instance lock.
- [[config-layering]] — `storage.ground_dir` and `embeddings.cache_dir` are baseline-only.
- [[per-process-log-files]] — the process log files and their retention.

[^790]: PR #790, merge commit `c5f8e94` ("fix(daemon): isolate dev-build data dirs and quiet lock-race losers").

_Source: PR #790; PR #788; PR #755; PR #861 · Updated: 2026-11-30 · Supersedes: the shared `hallouminate.log` row (before 2026-11-29)_
