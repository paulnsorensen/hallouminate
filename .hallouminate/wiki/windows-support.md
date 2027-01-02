# Windows support

Hallouminate builds, tests, and ships on `x86_64-pc-windows-msvc` since PRs #621, #622, #623, and #624 (merged 2026-11-29 and 2026-11-30 as `39eff41`, `35cbeb8`, `83e890e`, `66d33e3`). The daemon uses an account-restricted named pipe on Windows and a Unix socket elsewhere. A required CI job runs the full gate on `windows-2025`. There is no Windows ARM64 build.

Unix code paths did not change. Each platform difference is a small helper with a `#[cfg(unix)]` body and a `#[cfg(windows)]` body.

## Windows daemon transport: a named pipe behind a marker file

The Windows daemon endpoint is a named pipe, and the endpoint path is a marker file that holds the pipe's random name.

- `crates/hallouminate-daemon/src/transport.rs` exports `LocalListener` and `LocalStream`. On Unix they are the tokio Unix socket types. On Windows they are the types in `transport/windows.rs`.
- `LocalListener::bind` writes 64 hexadecimal characters from the system random generator to the marker file and creates the pipe with that name. The marker file and the pipe get an owner-only DACL (`crates/hallouminate-daemon/src/windows_security.rs`).
- The pipe rejects remote clients, and the first instance is created with `first_pipe_instance(true)`.
- `LocalStream::connect_until` compares the server account SID with the client's SID. The server authorizes mutating requests by SID in `crates/hallouminate-daemon/src/server.rs::authorize_peer`. A missing identity refuses only mutating requests.
- The default endpoint is `<account home>\AppData\Local\<app dir>\daemon.sock` (`crates/hallouminate-daemon/src/socket.rs::windows_socket_path`). The app dir follows the build channel; see [[build-channel-paths]].
- A named pipe has no half-close. `shutdown` sends no end-of-file, so each request must end with a line feed. The real client always sends one.

## A busy Windows pipe means that the daemon is alive

When every pipe instance is in use, a Windows client gets `ERROR_PIPE_BUSY`. Hallouminate treats that as "alive and saturated", never as "not running".

- `LocalStream::connect` retries a busy pipe for 5 seconds (`BUSY_RETRY_BUDGET`).
- `crates/hallouminate-daemon/src/client.rs::daemon_busy` identifies the error. It is always false on Unix.
- `connect_or_spawn` does not respawn. `status` returns a retryable error and the operations log records `Retryable`. `stop` waits for the pipe and then for the single-instance lock.
- The bootstrap version probe adopts a busy daemon (`bootstrap.rs::running_daemon_verdict`).
- One case remains on all platforms: a Ping with no answer inside the 2-second probe timeout still restarts the daemon. Issue #846 tracks it.

## Windows file system rules that broke Unix-shaped code

Each rule below caused a compile error or a test failure when `main`'s Unix-only code met Windows on 2026-11-29.

- **An append-only handle cannot truncate.** `set_len` fails with "Access is denied". Log rotation truncates through a second handle (`crates/hallouminate/src/logging.rs::truncate_active`). The operations-log writer opens its segment with read and write access on Windows and seeks to the end before each write (`crates/hallouminate-daemon/src/oplog/writer.rs::write_line`).
- **A directory needs backup semantics.** `File::open` on a directory fails. Open it with `FILE_FLAG_BACKUP_SEMANTICS`. A flush also needs write access (`sandbox.rs::fsync_dir`, `state.rs::sync_dirs`), and a time stamp needs `FILE_WRITE_ATTRIBUTES` (`state.rs::set_directory_modified`).
- **File identity is the volume serial number plus the file index.** `same-file` compares two files (`lance.rs::StoreLockGuard::validate_path`, `logging.rs::path_names_file`). `winapi-util` gives the numbers for the store-migration proof (`crates/hallouminate-daemon/src/state.rs::directory_metadata`).
- **The store lock is a mandatory byte-range lock.** The owner metadata therefore lives beside the lock in `store.lock.owner.json`, not inside `store.lock` (`lance.rs::store_owner_path`). See [[daemon-canonical-identity-003]].
- **`:` and `"` are reserved in file names.** The write sandbox refuses a citation path such as `notes.md:12` with "path contains a Windows reserved character". The citation hint still works for a regular file, and a symlink still gets no hint.
- **A junction is a symlink for the sandbox.** A directory junction needs no privilege to create. The sandbox classifies it as `WriteErrorKind::Symlink`, and a test creates one with `mklink /J`.
- **`/` is not a separator inside a `\\?\` path.** `canonicalize` returns that form. Join path components; do not join a `/`-separated string (`sandbox.rs::insert_into_tree`).

## Windows CI: what proves a change

The job `Windows MSVC verification` in `.github/workflows/ci.yml` runs `just verify` on `windows-2025`: fmt, clippy with warnings denied, build, and tests. The required check `build & test` needs the jobs `setup`, `build-test-matrix`, `windows`, `verification-lease`, and `npm-installer`. It fails when one of them fails or is cancelled. A skip passes only when `setup` succeeded and chose to skip that job.

- On a pull request and on a push to `main`, `setup` runs the Windows job only when the diff touches Windows-affected code (`windows_affected` in `ci.yml`). Each other path skips it. A diff that Git cannot read runs every job.
- Windows-affected code is one of these:
  - A Rust change whose function or item has platform code: `cfg` with `windows` or `unix`, `target_os`, `std::os::`, `windows_sys`, `winapi`, or `MAIN_SEPARATOR`. A Rust file with `windows` in its path always counts.
  - A crate manifest, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, or `.gitattributes`. A release bump changes the manifests, so each release commit gets a Windows run.
  - The Windows job in `ci.yml` or the top-level `env`, `permissions`, and `defaults` that it inherits, `justfile`, `scripts/verify.py`, or `tests/bdd/tokenizer.toml`. An action bump in another job of `ci.yml` does not count.
- Put Windows-only code in a file with `windows` in its name. The filter does not see an attribute that is far from the change: `#![cfg(windows)]` at the top of a file, `#[cfg(windows)] mod pipe;` in another file, or `#[cfg(windows)]` on an enclosing `mod`. A pass for an enclosing attribute was tried and removed in PR #1017: it changed no decision in 231 commits on `main`, and only added runs for Unix-only code.
- The daily schedule (05:23 UTC) and `workflow_dispatch` always run Windows. A Rust change with no platform code near it can still break Windows, for example with a `/`-only path in a new test. That break shows first in the daily run. To check a branch early, run `gh workflow run ci.yml --ref <branch>`.
- A green `main` run can follow a red Windows run, because the next push can skip Windows. `just release` refuses such a commit; see [[release-ceremony]].
- Why the filter is narrow: before 2026-12-28, every Rust file and every `ci.yml` change ran Windows. A replay of the new filter over the runs since 2026-12-07 skips 106 of 195 successful pull request runs (about 50 of 108 hours). Seven of the 10 failed pull request runs were intermittent tests on action bumps, and the filter skips those. It keeps the three failed runs on Rust or dependency changes.
- The job limit is 90 minutes. A job cancelled at the limit saves no cache, so each later run is cold too.
- `just verify` uses two Cargo jobs on a GitHub Actions Windows runner and one everywhere else (`JOBS` in `scripts/verify.py`). On 2027-01-02, the first run with two jobs and no build cache took 33 minutes, against 53 with one job on a runner of similar speed. Runner speed varies: 25 runs with one job and no cache took 46 to 81 minutes, so keep the 90-minute limit.
- With two jobs, free memory stayed above 3.8 GiB of 16 GiB (PR #1045). Measure memory again before you raise the number: one relink of the integration-test binary used 2.53 GiB on macOS.
- `protoc` comes from `arduino/setup-protoc`. On 2026-11-29 the Chocolatey feed returned 504 and `choco install` exited 0 with nothing installed.
- The job fetches the tokenizer once and runs the tests with `HF_HUB_OFFLINE=1`.
- Windows clippy denies warnings for every target. An item that only `#[cfg(unix)]` code uses is dead code on Windows. Gate the item, its imports, and its only callers together.
- `cargo test` stops at the first failing test binary. To list every Windows failure in one run, push a throwaway branch with a workflow that runs `cargo test --locked --no-fail-fast`. On 2026-11-29 that run listed 11 failures in 4 binaries; the final run passed 1,891 tests.

## Windows test fixtures

- Use `hallouminate_daemon::transport::{LocalListener, LocalStream}` in tests, not the tokio Unix types.
- Write a path into TOML as a TOML value (`toml::Value::String` or the `toml_path` helper). A raw Windows path has backslashes that TOML reads as escapes.
- Give each busy-pipe test its own nonce in the marker file. The tests of one crate run in one process, and a pipe name allows one first instance.
- Keep a test Unix-only when it checks permission bits, uids, signals, or the `sun_path` limit. Port every other test.

## Windows release packaging

`dist-workspace.toml` lists the target `x86_64-pc-windows-msvc` on the `windows-2025` runner and adds the PowerShell installer. The archive is a ZIP with `hallouminate.exe` at the root.

- `release.yml` checks the Windows ZIP in its own step: it starts the binary and requires the `(stable)` channel. The bash channel guard reads only `.tar.xz` archives.
- `npm/extract.js` extracts the ZIP with the .NET `ZipFile` API, and `npm/run.js` does not forward console signals on Windows. A console event already reaches the child, and `child.kill` there terminates it at once.
- `release.yml` runs `dist` in plan mode on a pull request, so no pull request builds the Windows archive. A throwaway branch workflow built and installed it on 2026-11-29: the extracted binary, the PowerShell installation, and the npm launcher each reported `hallouminate 0.12.2 (stable)`. See [[release-ceremony]] for the release flow.

## Related

- [[macos-ci-runs-only-on-main]] — the other platform leg and its portability rules.
- [[operations-log-implementation]] — the log writer whose torn-row repair needed the truncation fix.
- [[per-process-log-files]] — the log rotation that needed the truncation fix.

_Source: PRs #621, #622, #623, #624; CI runs 46312456826 (all Windows tests), 46301664624 (release archive), 46318227984 (Windows MSVC verification); issue #846; `.github/workflows/ci.yml`; PR #1045 · Updated: 2027-01-02 · Supersedes: —_
