//! Daemon auto-spawn for the MCP `serve` command.
//!
//! `ground` / `index` / etc. deliberately fail loudly when the daemon is
//! unreachable (see `lib.rs`) — interactive users get a clear "start the
//! daemon" hint. The MCP transport (`hallouminate serve`) is non-interactive:
//! the caller is Claude Code or another MCP host, and the user does not see
//! daemon-bootstrap errors. So `serve` auto-spawns a daemon on first launch.
//!
//! The flock in `acquire_single_instance` makes this safe under concurrent
//! `serve` launches: only one spawned daemon wins the lock; the others exit
//! cleanly and every `serve` polls the same socket.

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context as _;

use super::transport::connect;

use super::client::{connect_at, daemon_busy};
use super::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse};
use super::socket::daemon_socket_path;

const CONNECTION_BUDGET: Duration = Duration::from_secs(90);
const INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on the version probe's `Ping` round-trip. `call_raw` has no
/// built-in timeout, so a daemon that accepts the connection but never replies
/// would otherwise hang `ensure_daemon_running` at MCP startup. Cap it: an
/// elapsed probe is treated as unverifiable (→ restart), the same fate as a
/// transport error or a legacy bare-`"pong"` reply.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Size cap for `daemon-bootstrap.log`. The file is append-only across every
/// auto-spawn and failed start, so with no cap repeated restarts (or a daemon
/// that fails to come up in a crash loop) grow it forever. It is a startup
/// diagnostic, not an audit trail, so a simple truncate-at-startup is enough.
const MAX_BOOTSTRAP_LOG_BYTES: u64 = 1024 * 1024;

/// Ensure a daemon is reachable, spawning a detached one if not.
///
/// No-ops when `HALLOUMINATE_SOCKET` is set: the explicit-socket convention
/// means the caller (tests, custom launchers) manages daemon lifecycle.
pub async fn ensure_daemon_running() -> anyhow::Result<()> {
    if has_explicit_socket_override(std::env::var_os("HALLOUMINATE_SOCKET").as_deref()) {
        return Ok(());
    }

    let socket = daemon_socket_path()?;
    let socket = socket.as_path();
    if let Some((verdict, theirs)) = probe_running_daemon(socket).await {
        let theirs = theirs.as_deref().unwrap_or("unreported");
        match verdict {
            SkewVerdict::Adopt => return Ok(()),
            SkewVerdict::Newer => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    socket = %socket.display(),
                    ours = super::ipc::BUILD_IDENTITY,
                    theirs,
                    "running daemon is newer than this build in the same channel; adopting it \
                     (run `hallouminate daemon restart` to replace it with this build)",
                );
                return Ok(());
            }
            SkewVerdict::Restart => {
                tracing::info!(
                    target: "hallouminate::daemon",
                    socket = %socket.display(),
                    ours = super::ipc::BUILD_IDENTITY,
                    theirs,
                    "running daemon is older, from another channel, or unverifiable; restarting it",
                );
                super::lifecycle::stop_at(socket).await?;
            }
        }
    }

    // Stderr capture for the auto-spawned daemon. Lives in the XDG state
    // dir alongside the rotating tracing log; the bootstrap log catches
    // anything emitted before the subscriber installs (panics, early
    // config errors) and is the fallback diagnostic when the daemon
    // refuses to come up.
    let log_path = hallouminate_config::xdg::state_dir().join("daemon-bootstrap.log");
    let exe =
        std::env::current_exe().context("cannot resolve the running hallouminate executable")?;
    let exe = respawn_executable(exe, OWN_IMAGE.map(Path::new));
    spawn_detached_daemon(&exe, &log_path)?;
    let started = std::time::Instant::now();
    let socket_for_connect = socket.to_path_buf();
    wait_for_daemon_socket(
        socket,
        &log_path,
        CONNECTION_BUDGET,
        move || {
            let socket = socket_for_connect.clone();
            async move { connect(&socket).await.is_ok() }
        },
        tokio::time::sleep,
        || started.elapsed(),
    )
    .await
}

async fn probe_running_daemon(socket: &Path) -> Option<(SkewVerdict, Option<String>)> {
    let Err(error) = connect_at(socket).await else {
        return Some(running_daemon_verdict(socket).await);
    };
    // A saturated Windows daemon refuses with a busy pipe, not an absent one.
    if daemon_busy(&error) {
        return Some((SkewVerdict::Adopt, None));
    }
    drop(error);
    None
}

/// Starts `exe daemon` as a detached process whose stdout and stderr append
/// to `log_path`.
///
/// # Errors
///
/// Returns an error when the log cannot be prepared or the process cannot
/// start.
pub(super) fn spawn_detached_daemon(exe: &Path, log_path: &Path) -> anyhow::Result<()> {
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create bootstrap log directory {}", dir.display()))?;
    }
    truncate_log_if_oversized(log_path, MAX_BOOTSTRAP_LOG_BYTES)
        .with_context(|| format!("cannot truncate bootstrap log {}", log_path.display()))?;
    let log = open_bootstrap_capture(log_path)
        .with_context(|| format!("cannot open bootstrap log {}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .with_context(|| format!("cannot duplicate bootstrap log {}", log_path.display()))?;

    let mut command = Command::new(exe);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let Err(error) = command.spawn() else {
        return Ok(());
    };
    let hint = if error.kind() == std::io::ErrorKind::NotFound {
        "; an upgrade may have replaced this binary, so restart the process that runs it \
         (for example the MCP server)"
    } else {
        ""
    };
    Err(anyhow::Error::new(error).context(format!(
        "cannot spawn daemon from executable {}{hint}",
        exe.display()
    )))
}

/// Suffix that Linux appends to `current_exe` after an upgrade unlinks the
/// running binary.
const DELETED_EXE_SUFFIX: &str = " (deleted)";

/// Directory that holds npm packages, directly or under an `@scope`.
const NODE_MODULES: &str = "node_modules";

/// Kernel link to the image of this process. It stays executable after an
/// upgrade unlinks the binary file.
#[cfg(target_os = "linux")]
const OWN_IMAGE: Option<&str> = Some("/proc/self/exe");
#[cfg(not(target_os = "linux"))]
const OWN_IMAGE: Option<&str> = None;

/// Returns the executable that respawns the daemon.
///
/// An upgrade can replace the binary of a long-lived `serve` process. Linux
/// then reports `current` as `<path> (deleted)`. The upgraded binary at
/// `<path>` takes precedence. An npm upgrade first renames the package
/// directory to `.<name>-<suffix>`, so the upgraded binary under `<name>`
/// comes next. `own_image` runs the replaced binary when no upgraded binary
/// exists. Otherwise `current` returns unchanged, and the spawn reports the
/// missing file.
fn respawn_executable(current: PathBuf, own_image: Option<&Path>) -> PathBuf {
    if current.exists() {
        return current;
    }
    let replaced = strip_deleted_suffix(&current);
    let upgraded = match replaced {
        Some(replaced) if replaced.exists() => Some(replaced),
        Some(replaced) => retired_npm_package(&replaced),
        None => None,
    };
    if let Some(upgraded) = upgraded {
        tracing::info!(
            target: "hallouminate::daemon",
            replaced = %current.display(),
            upgraded = %upgraded.display(),
            "running binary was replaced; spawning the daemon from the upgraded binary",
        );
        return upgraded;
    }
    let Some(own_image) = own_image else {
        return current;
    };
    tracing::warn!(
        target: "hallouminate::daemon",
        replaced = %current.display(),
        image = %own_image.display(),
        "running binary was removed; spawning the daemon from this process image \
         (restart the MCP server to pick up an upgrade)",
    );
    own_image.to_path_buf()
}

/// Returns `current` without the ` (deleted)` suffix, also for a path that
/// is not UTF-8.
#[cfg(unix)]
fn strip_deleted_suffix(current: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let replaced = current
        .as_os_str()
        .as_bytes()
        .strip_suffix(DELETED_EXE_SUFFIX.as_bytes())?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(replaced)))
}

/// Returns `current` without the ` (deleted)` suffix.
#[cfg(not(unix))]
fn strip_deleted_suffix(current: &Path) -> Option<PathBuf> {
    let replaced = current.to_str()?.strip_suffix(DELETED_EXE_SUFFIX)?;
    Some(PathBuf::from(replaced))
}

/// Maps each `.<name>-<suffix>` package directory of `path` to `<name>` and
/// returns the first mapped path that exists.
///
/// npm renames a package directory this way before it deletes it during an
/// upgrade, while the new package lands at `<name>`. Only a package
/// directory in `node_modules` or in a `node_modules/@scope` qualifies, so a
/// dotted ancestor such as `~/.npm-global` does not match.
fn retired_npm_package(path: &Path) -> Option<PathBuf> {
    let mut parent = PathBuf::new();
    let mut components = path.components();
    while let Some(component) = components.next() {
        let name = component.as_os_str();
        if let Some(package) = name.to_str().and_then(npm_live_name)
            && holds_npm_packages(&parent)
        {
            let mut live = parent.join(package);
            live.extend(components.clone());
            if live.exists() {
                return Some(live);
            }
        }
        parent.push(name);
    }
    None
}

/// Returns whether `dir` is a `node_modules` directory or an `@scope`
/// directory in one.
fn holds_npm_packages(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name == NODE_MODULES {
        return true;
    }
    if !name.starts_with('@') {
        return false;
    }
    dir.parent()
        .and_then(Path::file_name)
        .is_some_and(|scope_parent| scope_parent == NODE_MODULES)
}

/// Returns `<name>` from a retired npm package directory `.<name>-<suffix>`.
fn npm_live_name(component: &str) -> Option<&str> {
    let (name, _suffix) = component.strip_prefix('.')?.rsplit_once('-')?;
    if name.is_empty() {
        return None;
    }
    Some(name)
}

async fn wait_for_daemon_socket<Connect, ConnectFuture, Sleep, SleepFuture, Elapsed>(
    socket: &Path,
    log_path: &Path,
    connection_budget: Duration,
    mut connect: Connect,
    mut sleep: Sleep,
    mut elapsed: Elapsed,
) -> anyhow::Result<()>
where
    Connect: FnMut() -> ConnectFuture,
    ConnectFuture: std::future::Future<Output = bool>,
    Sleep: FnMut(Duration) -> SleepFuture,
    SleepFuture: std::future::Future<Output = ()>,
    Elapsed: FnMut() -> Duration,
{
    let mut poll_interval = INITIAL_POLL_INTERVAL;
    loop {
        if connect().await {
            return Ok(());
        }

        let remaining = connection_budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }

        sleep(poll_interval.min(remaining)).await;
        poll_interval = poll_interval.saturating_mul(2).min(MAX_POLL_INTERVAL);
    }

    anyhow::bail!(
        "daemon socket {} did not become reachable within the {}s total connection budget; see bootstrap log {}",
        socket.display(),
        connection_budget.as_secs(),
        log_path.display(),
    )
}

/// Pure predicate split out so tests can exercise both branches without
/// mutating process env (unsafe on edition 2024).
pub(super) fn has_explicit_socket_override(env_value: Option<&std::ffi::OsStr>) -> bool {
    env_value.is_some_and(|v| !v.is_empty())
}

fn open_bootstrap_capture(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // `mode` applies only at creation, so tighten a capture from an older install.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Caps `daemon-bootstrap.log` at `max_bytes` before the next append. Called
/// once per `ensure_daemon_running` invocation, right before the log is
/// (re)opened in append mode, so a log that grew past the cap on a prior
/// spawn (or crash loop) is reset to empty instead of appended to forever.
/// A missing file (first run) is not an error.
fn truncate_log_if_oversized(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > max_bytes => truncate_existing(path),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Truncates `path` without creating it. A capture that an external rotation
/// moved after the size check is not an error; `open_bootstrap_capture`
/// creates its replacement.
fn truncate_existing(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Probe the already-running daemon's build via `Ping` and judge it against
/// our [`BUILD_IDENTITY`](super::ipc::BUILD_IDENTITY).
///
/// Tolerant by design (see the [`PongResult`](super::ipc::PongResult) wire-compat
/// note): a daemon from a release before the version field answers the bare
/// `"pong"` string — which has no `version` — and any transport or daemon-side
/// error is likewise unverifiable. All of these resolve to [`SkewVerdict::Restart`]
/// rather than erroring, so an unverifiable daemon is replaced, never adopted.
/// A busy Windows pipe is the exception: the daemon is alive and saturated,
/// so it is adopted.
async fn running_daemon_verdict(socket: &Path) -> (SkewVerdict, Option<String>) {
    let client = match connect_at(socket).await {
        Ok(c) => c,
        Err(e) => {
            if daemon_busy(&e) {
                return (SkewVerdict::Adopt, None);
            }
            // bootstrap path: log it so an alive-but-unprobeable daemon (which
            // we then treat as skew and restart) is diagnosable.
            tracing::debug!(
                target: "hallouminate::daemon",
                error = %e,
                "version probe could not connect to the running daemon; treating as unverifiable",
            );
            return (SkewVerdict::Restart, None);
        }
    };
    let probe = client.call_raw_quiet(DaemonRequest::new(
        std::env::current_dir().unwrap_or_default(),
        DaemonRequestPayload::Ping,
    ));
    match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
        Ok(Ok(resp)) => (
            skew_verdict(super::ipc::BUILD_IDENTITY, &resp),
            reported_identity(&resp).map(str::to_owned),
        ),
        Ok(Err(e)) => {
            if daemon_busy(&e) {
                return (SkewVerdict::Adopt, None);
            }
            tracing::debug!(
                target: "hallouminate::daemon",
                error = %e,
                "version probe Ping failed; treating the daemon as unverifiable",
            );
            (SkewVerdict::Restart, None)
        }
        Err(_elapsed) => {
            // The daemon accepted the connection but did not answer within
            // `PROBE_TIMEOUT`. A wedged daemon must not hang startup — treat
            // the silence as unverifiable so the caller restarts it.
            tracing::debug!(
                target: "hallouminate::daemon",
                timeout_secs = PROBE_TIMEOUT.as_secs(),
                "version probe Ping timed out; treating the daemon as unverifiable",
            );
            (SkewVerdict::Restart, None)
        }
    }
}

/// The build identity a `Ping` reply reports, when the reply carries one.
fn reported_identity(resp: &DaemonResponse) -> Option<&str> {
    let DaemonResponse::Ok { result } = resp else {
        return None;
    };
    result.get("version").and_then(|v| v.as_str())
}

/// What `serve` does with an already-running daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkewVerdict {
    /// Same build: keep the daemon.
    Adopt,
    /// Older, other-channel, or unverifiable daemon: replace it.
    Restart,
    /// Newer daemon in the same channel: keep it.
    Newer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Nightly,
    Release,
}

/// Parse an identity as semver and classify its channel. Nightlies are
/// `0.0.0-experimental.*`; every other parseable identity is a release.
fn classify_identity(identity: &str) -> Option<(Channel, semver::Version)> {
    let version = semver::Version::parse(identity).ok()?;
    let is_nightly = version.major == 0
        && version.minor == 0
        && version.patch == 0
        && version.pre.as_str().split('.').next() == Some("experimental");
    let channel = if is_nightly {
        Channel::Nightly
    } else {
        Channel::Release
    };
    Some((channel, version))
}

/// Pure skew verdict for a `Ping` response against `ours`. Order only
/// within one channel; across channels or on a parse failure, use exact
/// match. A non-`Ok` envelope or a missing `version` (the old bare-`"pong"`
/// daemon) yields [`SkewVerdict::Restart`].
fn skew_verdict(ours: &str, resp: &DaemonResponse) -> SkewVerdict {
    let DaemonResponse::Ok { result } = resp else {
        return SkewVerdict::Restart;
    };
    let Some(theirs) = result.get("version").and_then(|v| v.as_str()) else {
        return SkewVerdict::Restart;
    };
    let exact = if theirs == ours {
        SkewVerdict::Adopt
    } else {
        SkewVerdict::Restart
    };
    let (Some((our_channel, our_version)), Some((their_channel, their_version))) =
        (classify_identity(ours), classify_identity(theirs))
    else {
        return exact;
    };
    if our_channel != their_channel {
        return exact;
    }
    match their_version.cmp(&our_version) {
        std::cmp::Ordering::Less => SkewVerdict::Restart,
        std::cmp::Ordering::Equal => SkewVerdict::Adopt,
        std::cmp::Ordering::Greater => SkewVerdict::Newer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_present_executable_respawns_itself() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("hallouminate");
        std::fs::write(&exe, b"")?;
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(exe.clone(), Some(&image)), exe);
        Ok(())
    }

    #[test]
    fn a_replaced_executable_respawns_the_upgraded_binary() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let upgraded = dir.path().join("hallouminate");
        std::fs::write(&upgraded, b"")?;
        let replaced = dir.path().join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), upgraded);
        Ok(())
    }

    #[test]
    fn a_removed_executable_respawns_the_process_image() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let replaced = dir.path().join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), image);
        Ok(())
    }

    #[test]
    fn a_removed_executable_without_an_image_stays_unchanged() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let replaced = dir.path().join("hallouminate (deleted)");
        assert_eq!(respawn_executable(replaced.clone(), None), replaced);
        Ok(())
    }

    #[test]
    fn an_npm_upgrade_respawns_the_binary_in_the_live_package() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let scope = dir.path().join("node_modules").join("@paulnsorensen");
        let upgraded = scope
            .join("hallouminate-nightly")
            .join("bin")
            .join("hallouminate");
        std::fs::create_dir_all(upgraded.parent().expect("bin dir"))?;
        std::fs::write(&upgraded, b"")?;
        let replaced = scope
            .join(".hallouminate-nightly-qNmSjDa3")
            .join("bin")
            .join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), upgraded);
        Ok(())
    }

    #[test]
    fn a_dotted_directory_without_a_live_package_respawns_the_image() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let replaced = dir
            .path()
            .join(".hallouminate-nightly-qNmSjDa3")
            .join("bin")
            .join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), image);
        Ok(())
    }

    #[test]
    fn an_npm_prefix_with_a_dotted_ancestor_respawns_the_live_package() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("npm"))?;
        let scope = dir
            .path()
            .join(".npm-global")
            .join("lib")
            .join("node_modules")
            .join("@paulnsorensen");
        let upgraded = scope
            .join("hallouminate-nightly")
            .join("bin")
            .join("hallouminate");
        std::fs::create_dir_all(upgraded.parent().expect("bin dir"))?;
        std::fs::write(&upgraded, b"")?;
        let replaced = scope
            .join(".hallouminate-nightly-qNmSjDa3")
            .join("bin")
            .join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), upgraded);
        Ok(())
    }

    #[test]
    fn a_dotted_directory_outside_node_modules_respawns_the_image() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let planted = dir.path().join("foo").join("bin").join("hallouminate");
        std::fs::create_dir_all(planted.parent().expect("bin dir"))?;
        std::fs::write(&planted, b"")?;
        let replaced = dir
            .path()
            .join(".foo-bar")
            .join("bin")
            .join("hallouminate (deleted)");
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), image);
        Ok(())
    }

    #[test]
    fn npm_live_name_reads_retired_package_directories() {
        assert_eq!(
            npm_live_name(".hallouminate-nightly-qNmSjDa3"),
            Some("hallouminate-nightly")
        );
        assert_eq!(npm_live_name(".local"), None);
        assert_eq!(npm_live_name(".-qNmSjDa3"), None);
        assert_eq!(npm_live_name("hallouminate-nightly"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_npm_replaced_executable_spawns_after_resolution() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let scope = dir.path().join("node_modules").join("@paulnsorensen");
        let bin = scope.join("hallouminate-nightly").join("bin");
        std::fs::create_dir_all(&bin)?;
        std::os::unix::fs::symlink("/usr/bin/true", bin.join("hallouminate"))?;
        let replaced = scope
            .join(".hallouminate-nightly-qNmSjDa3")
            .join("bin")
            .join("hallouminate (deleted)");
        let log_path = dir.path().join("state").join("daemon-bootstrap.log");
        assert!(
            spawn_detached_daemon(&replaced, &log_path).is_err(),
            "the replaced path must not spawn before resolution"
        );
        let exe = respawn_executable(replaced, None);
        spawn_detached_daemon(&exe, &log_path)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_executable_with_a_non_utf8_path_respawns_the_upgraded_binary()
    -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir()?;
        let upgraded = dir
            .path()
            .join(std::ffi::OsStr::from_bytes(b"halloum\xffinate"));
        std::fs::write(&upgraded, b"")?;
        let replaced = dir
            .path()
            .join(std::ffi::OsStr::from_bytes(b"halloum\xffinate (deleted)"));
        let image = dir.path().join("image");
        assert_eq!(respawn_executable(replaced, Some(&image)), upgraded);
        Ok(())
    }

    #[test]
    fn truncating_a_vanished_capture_is_not_an_error() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("daemon-bootstrap.log");
        truncate_existing(&path)?;
        assert!(!path.exists(), "truncation must not create the capture");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn new_bootstrap_capture_is_owner_only() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("daemon-bootstrap.log");
        open_bootstrap_capture(&path)?;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "bootstrap capture permits group or other access"
        );
        Ok(())
    }

    #[test]
    fn unset_socket_env_does_not_bypass_spawn() {
        assert!(!has_explicit_socket_override(None));
    }

    #[test]
    fn empty_socket_env_does_not_bypass_spawn() {
        // POSIX/XDG convention: empty env value treated as unset.
        assert!(!has_explicit_socket_override(Some(std::ffi::OsStr::new(
            ""
        ))));
    }

    #[test]
    fn set_socket_env_bypasses_spawn() {
        // Test harnesses set HALLOUMINATE_SOCKET to per-test sockets and
        // manage their own daemon. ensure_daemon_running must no-op there
        // so a stray hallouminate daemon doesn't get spawned during tests.
        assert!(has_explicit_socket_override(Some(std::ffi::OsStr::new(
            "/tmp/test.sock"
        ))));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn version_probe_adopts_a_daemon_whose_pipe_is_busy() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        // Each busy-pipe test needs its own nonce: tests run in one process,
        // and a pipe name allows one first instance.
        std::fs::write(&socket, "12".repeat(32)).expect("write endpoint marker");
        let name = crate::transport::pipe_name(&socket).expect("pipe name");
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&name)
            .expect("create single-instance pipe");
        let held = ClientOptions::new().open(&name).expect("occupy pipe");
        server.connect().await.expect("accept occupying client");

        let (verdict, theirs) = running_daemon_verdict(&socket).await;

        assert_eq!(
            verdict,
            SkewVerdict::Adopt,
            "a busy daemon is alive, so it must not be restarted"
        );
        assert_eq!(theirs, None);
        drop(held);
        drop(server);
    }

    #[tokio::test]
    async fn probe_running_daemon_reports_version_of_live_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read request");
                if line.is_empty() {
                    continue;
                }
                let response = DaemonResponse::ok(&super::super::ipc::PongResult {
                    version: super::super::ipc::BUILD_IDENTITY.to_string(),
                });
                let mut response = serde_json::to_string(&response).expect("serialize response");
                response.push('\n');
                write_half
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                break;
            }
        });

        let (verdict, theirs) = probe_running_daemon(&socket)
            .await
            .expect("live socket must be detected");

        assert_eq!(
            verdict,
            SkewVerdict::Adopt,
            "live socket reports the current version"
        );
        assert_eq!(theirs.as_deref(), Some(super::super::ipc::BUILD_IDENTITY));
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn running_daemon_probe_emits_no_client_warning_on_unusable_replies() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (capture, _guard) = crate::test_support::EventCapture::install();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            for reply in [Some("not json\n"), None] {
                loop {
                    let (stream, _) = listener.accept().await.expect("accept");
                    let (read_half, mut write_half) = stream.into_split();
                    let mut line = String::new();
                    tokio::io::BufReader::new(read_half)
                        .read_line(&mut line)
                        .await
                        .expect("read request");
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(reply) = reply {
                        write_half
                            .write_all(reply.as_bytes())
                            .await
                            .expect("write reply");
                    }
                    break;
                }
            }
        });

        for _ in 0..2 {
            let (verdict, theirs) = running_daemon_verdict(&socket).await;
            assert_eq!(verdict, SkewVerdict::Restart);
            assert_eq!(theirs, None);
        }
        server.await.expect("server task");

        let events = capture.events_for("hallouminate::client");
        for event in &events {
            assert!(
                event.level > tracing::Level::INFO,
                "the probe must not log at WARN or above: {event:?}"
            );
        }
    }

    #[tokio::test]
    async fn version_probe_writes_no_client_row_and_status_writes_one() {
        use super::super::ipc::{DebtLevel, PongResult, StatusReport, WatcherCounters};
        use super::super::lifecycle::status_with;
        use super::super::oplog::{
            Client, ClientCall, OpLog, OperationRecord, Outcome, RecordKind,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let log_dir = dir.path().join("state");
        let listener = crate::transport::LocalListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            let responses = [
                DaemonResponse::ok(&PongResult {
                    version: super::super::ipc::BUILD_IDENTITY.to_string(),
                }),
                DaemonResponse::ok(&StatusReport {
                    per_task: Vec::new(),
                    debt: DebtLevel::Ok,
                    defer_count: 0,
                    watcher: WatcherCounters::default(),
                    degraded_watch_roots: 0,
                    waiting_files: 0,
                    waiting_secs: None,
                    maintenance_blocking_secs: None,
                    recent_watchdog_aborts: 0,
                    missing_folders: Vec::new(),
                }),
            ];
            for response in responses {
                loop {
                    let (stream, _) = listener.accept().await.expect("accept");
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = tokio::io::BufReader::new(read_half);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.expect("read request");
                    if line.is_empty() {
                        continue;
                    }
                    let mut response =
                        serde_json::to_string(&response).expect("serialize response");
                    response.push('\n');
                    write_half
                        .write_all(response.as_bytes())
                        .await
                        .expect("write response");
                    break;
                }
            }
        });
        let oplog = OpLog::in_dir(&log_dir, &hallouminate_config::LoggingConfig::default());
        let rows = |dir: &Path| -> Vec<OperationRecord> {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return Vec::new();
            };
            let mut rows = Vec::new();
            for entry in entries {
                let path = entry.expect("log dir entry").path();
                for line in std::fs::read_to_string(&path)
                    .expect("read segment")
                    .lines()
                {
                    rows.push(serde_json::from_str::<OperationRecord>(line).expect("row json"));
                }
            }
            rows
        };

        let (verdict, _) = running_daemon_verdict(&socket).await;

        assert_eq!(
            verdict,
            SkewVerdict::Adopt,
            "the probe reached the test daemon"
        );
        assert!(
            rows(&log_dir).is_empty(),
            "the bootstrap version probe must write no client_call row"
        );

        let mut call = ClientCall::start(&oplog, Client::Cli, "status", "status", None);
        status_with(&socket, Some(&mut call))
            .await
            .expect("status call");
        call.finish(Outcome::Ok);
        server.await.expect("server task");

        let [row] = <[OperationRecord; 1]>::try_from(rows(&log_dir))
            .expect("the lifecycle status command writes exactly one row");
        assert_eq!(row.op, "status");
        assert_eq!(row.outcome, Outcome::Ok);
        let RecordKind::ClientCall(fields) = row.kind else {
            panic!("status row must be a client_call row, got {:?}", row.kind);
        };
        assert_eq!(fields.client, Client::Cli);
    }

    // ── Curd C: version-skew detection ───────────────────────────────────

    #[test]
    fn pong_with_our_version_is_a_match() {
        let resp = DaemonResponse::ok(&super::super::ipc::PongResult {
            version: super::super::ipc::BUILD_IDENTITY.to_string(),
        });
        assert_eq!(
            skew_verdict(super::super::ipc::BUILD_IDENTITY, &resp),
            SkewVerdict::Adopt,
            "same version must match"
        );
    }

    #[test]
    fn pong_with_a_different_version_is_a_mismatch() {
        // A daemon from another release reports its own version; the new
        // client must NOT adopt it.
        let resp = DaemonResponse::ok(&super::super::ipc::PongResult {
            version: "0.0.0-stale".to_string(),
        });
        assert_eq!(
            skew_verdict("0.0.0-experimental.346.1", &resp),
            SkewVerdict::Restart,
            "a different version must not match"
        );
    }

    fn pong(version: &str) -> DaemonResponse {
        DaemonResponse::ok(&super::super::ipc::PongResult {
            version: version.to_string(),
        })
    }

    #[test]
    fn older_serve_does_not_restart_newer_daemon() {
        assert_eq!(
            skew_verdict(
                "0.0.0-experimental.345.1",
                &pong("0.0.0-experimental.346.1")
            ),
            SkewVerdict::Newer,
        );
    }

    #[test]
    fn newer_serve_restarts_older_daemon() {
        assert_eq!(
            skew_verdict(
                "0.0.0-experimental.346.1",
                &pong("0.0.0-experimental.345.1")
            ),
            SkewVerdict::Restart,
        );
    }

    #[test]
    fn nightly_numeric_prerelease_orders_numerically() {
        assert_eq!(
            skew_verdict(
                "0.0.0-experimental.345.2",
                &pong("0.0.0-experimental.346.1")
            ),
            SkewVerdict::Newer,
        );
        assert_eq!(
            skew_verdict("0.0.0-experimental.9.1", &pong("0.0.0-experimental.10.1")),
            SkewVerdict::Newer,
        );
    }

    #[test]
    fn nightly_serve_restarts_release_daemon() {
        assert_eq!(
            skew_verdict("0.0.0-experimental.346.1", &pong("0.11.1")),
            SkewVerdict::Restart,
        );
    }

    #[test]
    fn release_serve_restarts_nightly_daemon() {
        assert_eq!(
            skew_verdict("0.11.1", &pong("0.0.0-experimental.346.1")),
            SkewVerdict::Restart,
        );
    }

    #[test]
    fn unparseable_unequal_identities_restart_and_equal_adopt() {
        assert_eq!(
            skew_verdict("0.11.1", &pong("not-semver")),
            SkewVerdict::Restart,
        );
        assert_eq!(skew_verdict("dev", &pong("0.11.1")), SkewVerdict::Restart,);
        assert_eq!(skew_verdict("dev", &pong("dev")), SkewVerdict::Adopt,);
    }

    #[test]
    fn release_versions_order_within_the_channel() {
        assert_eq!(
            skew_verdict("0.11.1", &pong("0.11.0")),
            SkewVerdict::Restart,
        );
        assert_eq!(skew_verdict("0.11.0", &pong("0.11.1")), SkewVerdict::Newer,);
    }

    #[test]
    fn bare_pong_string_from_old_daemon_is_a_mismatch() {
        // Pre-Curd-C daemons answer Ping with the bare string `"pong"`, which
        // has no `version`. The client must treat that as a mismatch (→
        // restart), never as a match or a hard error.
        let resp = DaemonResponse::ok(&"pong");
        assert_eq!(
            skew_verdict(super::super::ipc::BUILD_IDENTITY, &resp),
            SkewVerdict::Restart,
            "legacy bare-pong daemon must be treated as skew"
        );
    }

    #[test]
    fn error_response_is_a_mismatch() {
        let resp = DaemonResponse::internal("boom");
        assert_eq!(
            skew_verdict(super::super::ipc::BUILD_IDENTITY, &resp),
            SkewVerdict::Restart,
            "an error response is unverifiable → mismatch"
        );
    }

    #[tokio::test]
    async fn socket_available_after_thirty_seconds_connects_within_total_budget() {
        let elapsed = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let connect_attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let connect_elapsed = elapsed.clone();
        let observed_connect_attempts = connect_attempts.clone();
        let sleep_elapsed = elapsed.clone();
        let socket = Path::new("/tmp/hallouminate-delayed.sock");
        let log = Path::new("/tmp/hallouminate-bootstrap.log");

        wait_for_daemon_socket(
            socket,
            log,
            CONNECTION_BUDGET,
            || {
                observed_connect_attempts.set(observed_connect_attempts.get() + 1);
                std::future::ready(connect_elapsed.get() > Duration::from_secs(30))
            },
            |delay| {
                sleep_elapsed.set(sleep_elapsed.get() + delay);
                std::future::ready(())
            },
            || elapsed.get(),
        )
        .await
        .expect("daemon becoming available in the second window must connect");

        assert_eq!(elapsed.get(), Duration::from_millis(30_400));
        assert_eq!(
            connect_attempts.get(),
            33,
            "polling must continue past 30 seconds without restarting the wait"
        );
    }

    #[tokio::test]
    async fn unavailable_socket_exhausts_total_budget_with_connection_context() {
        let elapsed = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let sleep_elapsed = elapsed.clone();
        let delays = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed_delays = delays.clone();
        let socket = Path::new("/tmp/hallouminate-unavailable.sock");
        let log = Path::new("/tmp/hallouminate-bootstrap.log");

        let error = wait_for_daemon_socket(
            socket,
            log,
            CONNECTION_BUDGET,
            || std::future::ready(false),
            |delay| {
                observed_delays.borrow_mut().push(delay);
                sleep_elapsed.set(sleep_elapsed.get() + delay);
                std::future::ready(())
            },
            || elapsed.get(),
        )
        .await
        .expect_err("an unavailable daemon must exhaust its bounded budget");
        let error = error.to_string();
        let delays = delays.borrow();

        assert_eq!(elapsed.get(), CONNECTION_BUDGET);
        assert_eq!(delays.len(), 92);
        assert_eq!(
            &delays[..3],
            &[
                INITIAL_POLL_INTERVAL,
                Duration::from_millis(400),
                Duration::from_millis(800),
            ],
        );
        for delay in &delays[3..delays.len() - 1] {
            assert_eq!(*delay, MAX_POLL_INTERVAL);
        }
        assert_eq!(
            delays.last().copied(),
            Some(Duration::from_millis(600)),
            "the final sleep must be clipped to the remaining budget"
        );
        assert_eq!(
            error,
            "daemon socket /tmp/hallouminate-unavailable.sock did not become reachable within the 90s total connection budget; see bootstrap log /tmp/hallouminate-bootstrap.log"
        );
    }

    // ── bootstrap log size cap ──

    #[test]
    fn undersized_log_is_left_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("daemon-bootstrap.log");
        std::fs::write(&path, b"small").expect("write");
        truncate_log_if_oversized(&path, 1024).expect("truncate check");
        assert_eq!(std::fs::read(&path).expect("read"), b"small");
    }

    #[test]
    fn oversized_log_is_truncated_to_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("daemon-bootstrap.log");
        std::fs::write(&path, vec![b'x'; 2048]).expect("write");
        truncate_log_if_oversized(&path, 1024).expect("truncate");
        assert_eq!(
            std::fs::read(&path).expect("read").len(),
            0,
            "log past the cap must be reset to empty, not left to grow further"
        );
    }

    #[test]
    fn missing_log_file_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("does-not-exist.log");
        assert!(truncate_log_if_oversized(&path, 1024).is_ok());
    }
}
