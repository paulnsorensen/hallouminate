# Default socket per build channel

<certain> The default daemon socket is one stable path per build channel per OS account. A release build and a dev build of one account use different sockets. `HALLOUMINATE_SOCKET` stays an exact override. **Shipped in PR #790.** This ADR amends [[daemon-canonical-identity-001]].[^1]

## ADR-004: Key the default socket on the build channel  [status: shipped in #790]

- **Context:** <certain> ADR-001 gave one socket per account. A dev build from a source checkout therefore connected to, or replaced, the installed release daemon. The dev daemon also opened the shared ground store and migrated it to a newer schema. The installed nightly then failed to open that store 144 times.[^1]
- **Decision:** <certain> Compose the default socket as `<account-home>/.cache/<app_dir>/daemon.sock`. `app_dir` is `hallouminate` for a release build and `hallouminate-dev` for a dev build. The account home still comes from `getpwuid_r`. A non-empty `HALLOUMINATE_SOCKET` still wins as an exact path; an empty value falls back to the default. Each path must fit in `sun_path` (108 bytes on Linux, 104 on macOS, with the trailing NUL).[^2]
- **Alternatives:** <speculative> Keep one socket and refuse a dev daemon at version-skew time: the dev build still shares the store. Make the socket configurable only: each developer must remember to set it. Key the socket on the full version: two nightlies split, and [[daemon-version-skew]] can no longer replace an older daemon.
- **Consequences:** <certain> All default processes of one account and one build channel target the same socket. Stable, nightly, and crates.io builds are all release builds, so they still share one socket. A dev build never stops or restarts the installed daemon. Each channel also gets its own ground dir, state dir, and logs; see [[build-channel-paths]].

<certain> The socket path is still an identity key. The build channel is now part of that key.

## Gotcha

<certain> A release workflow that loses `HALLOUMINATE_RELEASE_CHANNEL` ships a dev build. Its clients then miss the running release daemon and start a second daemon on the dev socket. The "Guard release channel" steps fail the release and nightly workflows in that case. See [[build-channel-paths]] and [[release-ceremony]].

[^1]: PR #790, merge commit `c5f8e94`.
[^2]: `daemon_socket_path` (`crates/hallouminate-daemon/src/socket.rs:26-43`), the empty-override filter (`socket.rs:45-57`), `SUN_PATH_CAPACITY` (`socket.rs:14-17`), `account_home_for_current_user` (`socket.rs:89-110`), `canonical_socket_path` (`socket.rs:112-117`); `app_dir` (`crates/hallouminate-config/src/channel.rs:63-68`).
