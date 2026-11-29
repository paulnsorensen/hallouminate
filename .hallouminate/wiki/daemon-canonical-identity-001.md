# Canonical daemon socket

<certain> The default daemon address is one stable cache socket per OS user; environment variables no longer choose daemon identity. **Shipped in PR #320** — the sections below describe what landed, not a proposal.[^2]

> **Amended by [[daemon-canonical-identity-004]] (PR #790).** The default socket is now one per build channel per OS user: `<account-home>/.cache/hallouminate/daemon.sock` for a release build and `<account-home>/.cache/hallouminate-dev/daemon.sock` for a dev build. The account-record lookup and the exact `HALLOUMINATE_SOCKET` override below are unchanged. See [[build-channel-paths]].

## ADR-001: Resolve the default socket from the OS account record  [status: shipped in #320; amended by ADR-004 in #790]

- **Context:** <certain> Before #320, `daemon_socket_path()` preferred `XDG_RUNTIME_DIR` and fell back to a home-cache path. Processes for one user could therefore select different socket locks while targeting the same ground store.[^1]
- **Decision:** <certain> Resolve the effective UID's account home through POSIX `getpwuid_r` and use `<account-home>/.cache/hallouminate/daemon.sock`. Ignore `HOME`, `XDG_RUNTIME_DIR`, and `XDG_CACHE_HOME` for the canonical default. Preserve `HALLOUMINATE_SOCKET` as an exact override.
- **Alternatives:** <certain> A stable rendezvous record preserves dynamic runtime sockets but adds stale-record and atomic-update protocol. OS socket activation adds installation and cross-platform lifecycle work. Keeping environment-selected defaults preserves the identity split.
- **Consequences:** <certain> All default processes for one account target the same socket. Since #790, this holds per build channel: a dev build targets its own `hallouminate-dev` socket. Account lookup can fail for an unregistered container UID, so resolution becomes fallible and the error names `HALLOUMINATE_SOCKET` as the explicit escape hatch. Windows remains outside the Unix-domain-socket transport.

<certain> The canonical socket path is an identity key, not merely a preferred transport candidate.

[^1]: [Issue #318 — sibling-socket probe does not adopt a live daemon](https://github.com/paulnsorensen/hallouminate/issues/318).
[^2]: As of `c5f8e94`: `daemon_socket_path` (`crates/hallouminate-daemon/src/socket.rs:26-43`), `account_home_for_current_user` (`socket.rs:89-110`), path composition `canonical_socket_path` (`socket.rs:112-117`). See also [daemon-and-cli](daemon-and-cli.md).
