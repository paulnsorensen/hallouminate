#!/usr/bin/env node

"use strict";

// Thin launcher for the downloaded binary. Node has no execve, so we can't
// truly replace this process — instead we spawn the binary, forward the
// termination/job-control signals a caller might send to this wrapper, and
// exit reflecting the child's fate (same code, or re-raise the same signal).
// This matters for `hallouminate serve`: an MCP client that shuts the server
// down by signalling the launcher PID must have that signal reach the binary.
const { spawn } = require("child_process");
const path = require("path");

const bin = path.join(__dirname, "bin", process.platform === "win32" ? "hallouminate.exe" : "hallouminate");

const child = spawn(bin, process.argv.slice(2), { stdio: "inherit", windowsHide: true });

// Registering a listener overrides Node's default (which would kill the
// wrapper and orphan the child); forward to the child and let its exit drive
// ours. SIGKILL/SIGSTOP can't be trapped, so they're intentionally absent.
//
// Windows does not forward. A console event (Ctrl-C, Ctrl-Break, console
// close) already reaches the child, and `child.kill` there is an immediate
// TerminateProcess that would cut off the daemon's own shutdown. The listener
// only keeps this wrapper alive until the child exits.
const FORWARD_SIGNALS = process.platform !== "win32";
const SIGNALS = process.platform === "win32" ? ["SIGINT", "SIGTERM", "SIGHUP", "SIGBREAK"] : [
  "SIGINT",
  "SIGTERM",
  "SIGHUP",
  "SIGQUIT",
  "SIGUSR1",
  "SIGUSR2",
];
for (const sig of SIGNALS) {
  process.on(sig, () => {
    if (FORWARD_SIGNALS && child.exitCode === null && child.signalCode === null) {
      try {
        child.kill(sig);
      } catch {
        /* child already gone */
      }
    }
  });
}

child.on("exit", (code, signal) => {
  if (signal) {
    for (const sig of SIGNALS) process.removeAllListeners(sig);
    // Re-raise so our parent observes signal-death, not a synthetic exit code.
    process.kill(process.pid, signal);
  } else {
    process.exit(code === null ? 1 : code);
  }
});

child.on("error", (err) => {
  console.error(`hallouminate: failed to run binary at ${bin}`);
  console.error(err.message);
  process.exit(1);
});
