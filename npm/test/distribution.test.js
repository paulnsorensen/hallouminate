"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const crypto = require("node:crypto");
const path = require("node:path");
const { spawn, spawnSync } = require("node:child_process");
const { test } = require("node:test");
const { artifactFor, PLATFORM_MAP } = require("../platform");
const { installArchive } = require("../extract");

const sha256 = (buffer) => crypto.createHash("sha256").update(buffer).digest("hex");

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", windowsHide: true, ...options });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  return result.stdout;
}

function makeArchive(root, artifact) {
  const source = path.join(root, "source");
  const payload = process.platform === "win32" ? source : path.join(source, "hallouminate-release");
  fs.mkdirSync(payload, { recursive: true });
  fs.writeFileSync(path.join(payload, artifact.binary), "executable fixture");
  fs.writeFileSync(path.join(payload, "onnxruntime.dll"), "runtime fixture");
  const archive = path.join(root, artifact.archive);
  if (process.platform === "win32") {
    run("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command",
      "$ErrorActionPreference = 'Stop'; Compress-Archive -Path (Join-Path $env:TEST_SOURCE '*') -DestinationPath $env:TEST_ARCHIVE"],
      { env: { ...process.env, TEST_SOURCE: source, TEST_ARCHIVE: archive } });
  } else {
    run("tar", ["-cJf", archive, "-C", source, "hallouminate-release"]);
  }
  return archive;
}

test("npm platforms match the release targets", () => {
  const config = fs.readFileSync(path.join(__dirname, "../../dist-workspace.toml"), "utf8");
  const targets = JSON.parse(config.match(/^targets = (.+)$/m)[1]);
  assert.deepEqual(Object.values(PLATFORM_MAP).sort(), targets.sort());
  assert.equal(artifactFor("win32", "arm64"), null);
});

test("native archive extraction installs the executable and adjacent runtime files", async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate package "));
  try {
    const artifact = artifactFor(process.platform, process.arch);
    assert.ok(artifact);
    const archive = makeArchive(root, artifact);
    const destination = path.join(root, "installation with 'quotes'", "bin");
    await installArchive(fs.readFileSync(archive), artifact, destination);
    assert.equal(fs.readFileSync(path.join(destination, artifact.binary), "utf8"), "executable fixture");
    assert.equal(fs.readFileSync(path.join(destination, "onnxruntime.dll"), "utf8"), "runtime fixture");
    if (process.platform !== "win32") assert.ok(fs.statSync(path.join(destination, artifact.binary)).mode & 0o111);

    const missing = { ...artifact, binary: "missing-binary" };
    await assert.rejects(installArchive(fs.readFileSync(archive), missing, path.join(root, "missing")), /binary missing/);
    assert.equal(fs.existsSync(path.join(root, "missing")), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("launcher preserves arguments and child exit status", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-launcher-"));
  try {
    const binary = artifactFor(process.platform, process.arch).binary;
    fs.mkdirSync(path.join(root, "bin"));
    fs.copyFileSync(process.execPath, path.join(root, "bin", binary));
    fs.chmodSync(path.join(root, "bin", binary), 0o755);
    fs.copyFileSync(path.join(__dirname, "../run.js"), path.join(root, "run.js"));
    const args = ["space and 'quote'", 'double"quote', "$literal"];
    const stdout = run(process.execPath, [path.join(root, "run.js"), "-e", "console.log(JSON.stringify(process.argv.slice(1)))", ...args]);
    assert.deepEqual(JSON.parse(stdout), args);
    const result = spawnSync(process.execPath, [path.join(root, "run.js"), "-e", "process.exit(23)"], { windowsHide: true });
    assert.equal(result.status, 23);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

// Preload that replaces https.get so install.js runs as a real entrypoint
// against a local archive and checksum instead of GitHub. FAKE_SCRIPT is JSON:
// `sha` and `archive` list the responses to give, in request order, for the
// checksum and archive URLs. A response is `{ status, location? }`. A request
// past the list gets the served file with status 200. FAKE_PLATFORM overrides
// process.platform.
const FAKE_HTTPS = `
const https = require("node:https");
const { EventEmitter } = require("node:events");
const { Readable } = require("node:stream");
const fs = require("node:fs");
if (process.env.FAKE_PLATFORM) {
  Object.defineProperty(process, "platform", { value: process.env.FAKE_PLATFORM });
}
const script = JSON.parse(process.env.FAKE_SCRIPT);
const seen = { sha: 0, archive: 0 };
https.get = (url, _options, callback) => {
  const req = new EventEmitter();
  req.setTimeout = () => {};
  req.destroy = () => {};
  const kind = url.endsWith(".sha256") ? "sha" : "archive";
  const scripted = (script[kind] || [])[seen[kind]++];
  const file = kind === "sha" ? process.env.FAKE_SHA_FILE : process.env.FAKE_ARCHIVE_FILE;
  setImmediate(() => {
    const res = Readable.from([scripted ? Buffer.alloc(0) : fs.readFileSync(file)]);
    res.statusCode = scripted ? scripted.status : 200;
    res.headers = scripted && scripted.location ? { location: scripted.location } : {};
    callback(res);
  });
  return req;
};
`;

function runInstaller(root, archiveBuffer, checksum, fake = {}) {
  const artifact = artifactFor(process.platform, process.arch);
  const pkg = path.join(root, "pkg");
  fs.mkdirSync(pkg);
  for (const file of ["install.js", "extract.js", "platform.js", "package.json"]) {
    fs.copyFileSync(path.join(__dirname, "..", file), path.join(pkg, file));
  }
  const preload = path.join(root, "fake-https.js");
  const archiveFile = path.join(root, "served-archive");
  const shaFile = path.join(root, "served-sha");
  fs.writeFileSync(preload, FAKE_HTTPS);
  fs.writeFileSync(archiveFile, archiveBuffer);
  fs.writeFileSync(shaFile, `${checksum}  ${artifact.archive}\n`);
  const result = spawnSync(process.execPath, ["-r", preload, path.join(pkg, "install.js")], {
    encoding: "utf8",
    windowsHide: true,
    env: {
      ...process.env,
      FAKE_ARCHIVE_FILE: archiveFile,
      FAKE_SHA_FILE: shaFile,
      FAKE_SCRIPT: JSON.stringify({ sha: fake.sha, archive: fake.archive }),
      FAKE_PLATFORM: fake.platform ?? "",
    },
  });
  assert.ifError(result.error);
  return { result, binary: path.join(pkg, "bin", artifact.binary) };
}

test("installer entrypoint installs an archive whose checksum matches", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-installer-"));
  try {
    const artifact = artifactFor(process.platform, process.arch);
    const buffer = fs.readFileSync(makeArchive(root, artifact));
    const { result, binary } = runInstaller(root, buffer, sha256(buffer));
    assert.equal(result.status, 0, result.stderr);
    assert.equal(fs.readFileSync(binary, "utf8"), "executable fixture");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("installer entrypoint rejects a checksum mismatch without installing a binary", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-installer-"));
  try {
    const artifact = artifactFor(process.platform, process.arch);
    const buffer = fs.readFileSync(makeArchive(root, artifact));
    const { result, binary } = runInstaller(root, buffer, sha256(Buffer.from("different archive")));
    assert.equal(result.status, 1);
    assert.match(result.stderr, /checksum mismatch/);
    assert.equal(fs.existsSync(binary), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("installer entrypoint exits non-zero when extraction fails", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-installer-"));
  try {
    const buffer = Buffer.from("not an archive");
    const { result, binary } = runInstaller(root, buffer, sha256(buffer));
    assert.equal(result.status, 1);
    assert.match(result.stderr, /Install manually/);
    assert.equal(fs.existsSync(binary), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

function installerFails(fake, checksum, expected) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-installer-"));
  try {
    const artifact = artifactFor(process.platform, process.arch);
    const buffer = fs.readFileSync(makeArchive(root, artifact));
    const { result, binary } = runInstaller(root, buffer, checksum ?? sha256(buffer), fake);
    assert.equal(result.status, 1, result.stderr);
    for (const message of expected) assert.match(result.stderr, message);
    assert.equal(fs.existsSync(binary), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const redirects = (count, location) =>
  Array.from({ length: count }, (_, hop) => ({ status: 302, location: location(hop) }));

test("installer entrypoint refuses an HTTP redirect target", () => {
  installerFails({ sha: redirects(1, () => "http://example.test/checksum.sha256") }, undefined, [
    /refusing non-HTTPS download URL: http:\/\/example\.test\/checksum\.sha256/,
    /Install manually/,
  ]);
});

test("installer entrypoint stops after more than five redirects", () => {
  const hop = (index) => `https://example.test/hop${index}.sha256`;
  installerFails({ sha: redirects(6, hop) }, undefined, [/too many redirects fetching https:\/\/example\.test\/hop4\.sha256/, /Install manually/]);
});

test("installer entrypoint follows exactly five redirects", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-installer-"));
  try {
    const artifact = artifactFor(process.platform, process.arch);
    const buffer = fs.readFileSync(makeArchive(root, artifact));
    const sha = redirects(5, (index) => `https://example.test/hop${index}.sha256`);
    const { result, binary } = runInstaller(root, buffer, sha256(buffer), { sha });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(fs.readFileSync(binary, "utf8"), "executable fixture");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("installer entrypoint exits non-zero on a non-200 response", () => {
  installerFails({ archive: [{ status: 404 }] }, undefined, [
    /download failed \(HTTP 404\)/,
    /URL: https:\/\/github\.com\/.*\.(tar\.xz|zip)$/m,
    /Install manually/,
  ]);
});

test("installer entrypoint rejects a malformed checksum file", () => {
  installerFails({}, "not-a-sha256", [/malformed checksum file at https:\/\/.*\.sha256/, /Install manually/]);
});

test("installer entrypoint exits non-zero on an unsupported platform", () => {
  installerFails({ platform: "plan9" }, undefined, [
    /unsupported platform plan9-/,
    /Supported: /,
    /Install manually/,
  ]);
});

test("launcher re-raises the signal that terminated the child", { skip: process.platform === "win32" }, () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-launcher-"));
  try {
    const binary = artifactFor(process.platform, process.arch).binary;
    fs.mkdirSync(path.join(root, "bin"));
    fs.copyFileSync(process.execPath, path.join(root, "bin", binary));
    fs.chmodSync(path.join(root, "bin", binary), 0o755);
    fs.copyFileSync(path.join(__dirname, "../run.js"), path.join(root, "run.js"));
    const result = spawnSync(process.execPath, [path.join(root, "run.js"), "-e", "process.kill(process.pid, 'SIGTERM')"]);
    assert.equal(result.signal, "SIGTERM");
    assert.equal(result.status, null);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

// Spawn run.js with a child that traps SIGTERM, send SIGTERM to the launcher,
// and report what the child saw. `platform` is forced with a preload.
function signalChild(platform) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-launcher-"));
  const binary = platform === "win32" ? "hallouminate.exe" : "hallouminate";
  fs.mkdirSync(path.join(root, "bin"));
  fs.copyFileSync(process.execPath, path.join(root, "bin", binary));
  fs.chmodSync(path.join(root, "bin", binary), 0o755);
  fs.copyFileSync(path.join(__dirname, "../run.js"), path.join(root, "run.js"));
  const preload = path.join(root, "force-platform.js");
  fs.writeFileSync(preload, `Object.defineProperty(process, "platform", { value: ${JSON.stringify(platform)} });`);
  const childScript = [
    "process.on('SIGTERM', () => { console.log('child-got-sigterm'); process.exit(42); });",
    "console.log('child-ready');",
    "setTimeout(() => process.exit(7), 1500);",
  ].join("\n");
  return new Promise((resolve, reject) => {
    const launcher = spawn(process.execPath, ["-r", preload, path.join(root, "run.js"), "-e", childScript], { windowsHide: true });
    let stdout = "";
    let signalled = false;
    launcher.stdout.on("data", (chunk) => {
      stdout += chunk;
      if (!signalled && stdout.includes("child-ready")) {
        signalled = true;
        launcher.kill("SIGTERM");
      }
    });
    launcher.on("error", reject);
    launcher.on("close", (status, signal) => resolve({ status, signal, stdout }));
  }).finally(() => fs.rmSync(root, { recursive: true, force: true }));
}

test("launcher forwards SIGTERM to the child off Windows", { skip: process.platform === "win32" }, async () => {
  const outcome = await signalChild("linux");
  assert.match(outcome.stdout, /child-got-sigterm/);
  assert.equal(outcome.status, 42);
});

test("launcher installs no signal forwarding on win32", { skip: process.platform === "win32" }, async () => {
  const outcome = await signalChild("win32");
  assert.doesNotMatch(outcome.stdout, /child-got-sigterm/);
  assert.equal(outcome.signal, null);
  assert.equal(outcome.status, 7);
});

test("AC-13 package version and release runners", () => {
  const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "../package.json"), "utf8"));
  const cargo = fs.readFileSync(path.join(__dirname, "../../Cargo.toml"), "utf8");
  const workspaceVersion = cargo.match(/^version = "([^"]+)"/m)[1];
  assert.equal(pkg.version, workspaceVersion);
  const dist = fs.readFileSync(path.join(__dirname, "../../dist-workspace.toml"), "utf8");
  assert.match(dist, /^aarch64-apple-darwin = "macos-latest"$/m);
  assert.match(dist, /^x86_64-pc-windows-msvc = "windows-2025"$/m);
});

test("AC-20 Windows CI runners and timeout", () => {
  // Windows checkouts may convert ci.yml to CRLF; the job regex expects LF.
  const ci = fs.readFileSync(path.join(__dirname, "../../.github/workflows/ci.yml"), "utf8").replace(/\r\n/g, "\n");
  const jobBody = (name) => ci.match(new RegExp(`^  ${name}:\\n((?:    .*\\n|\\n)+)`, "m"))[1];
  const windowsJob = jobBody("windows");
  assert.match(windowsJob, /^    runs-on: windows-2025$/m);
  assert.match(windowsJob, /^    timeout-minutes: 90$/m);
  assert.match(jobBody("npm-installer"), /os: \[[^\]]*windows-2025[^\]]*\]/);
  assert.match(jobBody("verification-lease"), /os: \[[^\]]*windows-2025[^\]]*\]/);
  assert.equal(ci.includes("windows-latest"), false);
});

function buildGate() {
  const ci = fs.readFileSync(path.join(__dirname, "../../.github/workflows/ci.yml"), "utf8").replace(/\r\n/g, "\n");
  return ci.match(/^  build-test:\n((?:    .*\n|\n)+)/m)[1];
}

test("AC-20 required build gate depends on every gated job", () => {
  const gate = buildGate();
  const needs = gate.match(/^    needs: \[([^\]]*)\]$/m)[1].split(",").map((name) => name.trim()).sort();
  assert.deepEqual(needs, ["build-test-matrix", "npm-installer", "setup", "verification-lease", "windows"]);
  // always(), not !cancelled(): a cancelled run must report a failure, never a skip.
  assert.match(gate, /^    if: always\(\)$/m);
});

// Runs the gate's real shell script. A skip passes only when `setup` succeeded
// and chose it; every other non-success result fails the required check.
test("AC-20 required build gate passes only success or a chosen skip", { skip: process.platform === "win32" }, () => {
  const block = buildGate().match(/^        run: \|\n((?:          .*\n|\n)+)/m)[1];
  const script = block.replace(/^ {10}/gm, "");
  const ok = { SETUP: "success", BUILD_TEST: "success", WINDOWS: "success", WANT_WINDOWS: "true", LEASE: "success", WANT_LEASE: "true", NPM: "success", WANT_NPM: "true" };
  const passes = (overrides) => spawnSync("bash", ["-c", script], { env: { ...process.env, ...ok, ...overrides } }).status === 0;
  const skipped = { WINDOWS: "skipped", LEASE: "skipped", NPM: "skipped" };
  assert.equal(passes({}), true);
  assert.equal(passes({ ...skipped, WANT_WINDOWS: "false", WANT_LEASE: "false", WANT_NPM: "false" }), true);
  assert.equal(passes({ WINDOWS: "failure" }), false);
  assert.equal(passes({ WINDOWS: "cancelled" }), false);
  assert.equal(passes({ WINDOWS: "skipped", WANT_WINDOWS: "true" }), false);
  assert.equal(passes({ NPM: "failure" }), false);
  assert.equal(passes({ LEASE: "cancelled" }), false);
  assert.equal(passes({ BUILD_TEST: "skipped" }), false);
  assert.equal(passes({ SETUP: "failure", BUILD_TEST: "skipped", ...skipped, WANT_WINDOWS: "", WANT_LEASE: "", WANT_NPM: "" }), false);
  assert.equal(passes({ SETUP: "cancelled", BUILD_TEST: "skipped", ...skipped, WANT_WINDOWS: "false", WANT_LEASE: "false", WANT_NPM: "false" }), false);
});

const CI_YML = path.join(__dirname, "../../.github/workflows/ci.yml");

// Commits `before`, then `after`, and runs the real `setup` filter script on
// that diff. A null file is absent. Returns the outputs of the step.
// `lostBlob` names a file whose first version Git cannot read. `shallow` runs
// the script in a depth 2 clone, like the CI checkout.
function pickJobs(before, after, { event = "pull_request", beforeSha, lostBlob, shallow = false } = {}) {
  const ci = fs.readFileSync(CI_YML, "utf8").replace(/\r\n/g, "\n");
  const block = ci.match(/^      - id: pick\n[\s\S]*?^        run: \|\n((?:          .*\n|\n)+)/m)[1];
  const script = block.replace(/^ {10}/gm, "");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "hallouminate-pick-"));
  try {
    const repo = path.join(root, "repo");
    const output = path.join(root, "output");
    fs.mkdirSync(repo);
    const git = (...args) => run("git", ["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args], { cwd: repo }).trim();
    const commit = (files) => {
      for (const [name, text] of Object.entries(files)) {
        const file = path.join(repo, name);
        fs.rmSync(file, { force: true });
        if (text === null) continue;
        fs.mkdirSync(path.dirname(file), { recursive: true });
        fs.writeFileSync(file, text);
      }
      git("add", "-A");
      git("commit", "--quiet", "--allow-empty", "--no-verify", "-m", "change");
      return git("rev-parse", "HEAD");
    };
    git("init", "--quiet");
    const first = commit({ "seed.txt": "seed\n", ...before });
    for (const files of [after].flat()) commit(files);
    if (lostBlob) {
      const blob = git("rev-parse", `${first}:${lostBlob}`);
      fs.rmSync(path.join(repo, ".git/objects", blob.slice(0, 2), blob.slice(2)));
    }
    const checkout = shallow ? path.join(root, "shallow") : repo;
    if (shallow) git("clone", "--quiet", "--depth=2", `file://${repo}`, checkout);
    run("bash", ["-c", script], {
      cwd: checkout,
      env: { ...process.env, EVENT_NAME: event, BEFORE: beforeSha ?? first, LABELS: "[]", GITHUB_OUTPUT: output },
    });
    return Object.fromEntries(fs.readFileSync(output, "utf8").trim().split("\n").map((line) => line.split(/=(.*)/s)));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const RUST = `use std::path::Path;

pub fn shared() -> u32 {
    let first = 1;
    let second = 2;
    let third = 3;
    let fourth = 4;
    first + second + third + fourth
}

pub fn sync(path: &Path) -> bool {
    let ready = path.exists();
    #[cfg(windows)]
    let ready = ready && path.is_dir();
    let first = 1;
    let second = 2;
    let third = 3;
    let fourth = 4;
    ready && first + second + third + fourth == 10
}
`;

test("Windows job runs for Windows-affected changes", { skip: process.platform === "win32" }, () => {
  const lib = "crates/hallouminate/src/lib.rs";
  const ci = fs.readFileSync(CI_YML, "utf8").replace(/\r\n/g, "\n");
  const cases = {
    "function with platform code": [{ [lib]: RUST }, { [lib]: RUST.replace("== 10", "== 11") }],
    "platform code removed": [{ [lib]: RUST }, { [lib]: RUST.replace(/^ +#\[cfg\(windows\)\]\n.*\n/m, "") }],
    "platform code added": [{ [lib]: RUST }, { [lib]: `${RUST}\n#[cfg(unix)]\nfn only_unix() {}\n` }],
    "new file with platform code": [{}, { [lib]: RUST }],
    "function with a wrapped platform attribute": [RUST, RUST.replace("== 10", "== 11")].map((text) => ({ [lib]: text.replace("#[cfg(windows)]", "#[cfg(any(\n        windows,\n        miri\n    ))]") })),
    "Rust file with a NUL byte": [{ [lib]: `${RUST}// \0\n` }, { [lib]: `${RUST.replace("== 10", "== 11")}// \0\n` }],
    "Rust files marked as binary": [{ ".gitattributes": "*.rs -diff\n", [lib]: RUST }, { [lib]: RUST.replace("== 10", "== 11") }],
    "file name that Git quotes": [{}, { 'crates/a/src/quote".rs': RUST }],
    "Windows module": [{ "crates/a/src/transport/windows.rs": "fn pipe() {}\n" }, { "crates/a/src/transport/windows.rs": "fn pipe() { }\n" }],
    "Windows module renamed": [{ "crates/a/src/windows.rs": "fn pipe() {}\n" }, { "crates/a/src/windows.rs": null, "crates/a/src/pipe.rs": "fn pipe() {}\n" }],
    "Windows job": [{ ".github/workflows/ci.yml": ci }, { ".github/workflows/ci.yml": ci.replace("timeout-minutes: 90", "timeout-minutes: 91") }],
    "Windows job after a comment": ["90", "91"].map((limit) => ({ ".github/workflows/ci.yml": ci.replace(/^    timeout-minutes: 90$/m, `  # comment\n    timeout-minutes: ${limit}`) })),
    "workflow environment": [{ ".github/workflows/ci.yml": ci }, { ".github/workflows/ci.yml": ci.replace(/^  CARGO_TERM_COLOR: always$/m, "  CARGO_TERM_COLOR: never") }],
    "workflow permissions": [{ ".github/workflows/ci.yml": ci }, { ".github/workflows/ci.yml": ci.replace(/^  contents: read$/m, "  contents: none") }],
    "affected file after an unaffected file": [{ "README.md": "a\n" }, { "README.md": "b\n", "rust-toolchain.toml": "[toolchain]\n" }],
  };
  for (const file of ["Cargo.toml", "Cargo.lock", "crates/a/Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml", "justfile", "scripts/verify.py", "tests/bdd/tokenizer.toml", ".gitattributes"]) {
    cases[file] = [{}, { [file]: "\n" }];
  }
  // Each line is the only platform code in the changed function.
  for (const code of [
    "#[cfg(unix)]",
    "#[cfg_attr(windows, allow(unused))]",
    "let ready = ready && cfg!(windows);",
    '#[cfg(target_os = "linux")]',
    '#[cfg(target_family = "wasm")]',
    '#[cfg(target_env = "msvc")]',
    "use std::os::fd::AsFd;",
    "windows_sys::call();",
    "winapi_util::call();",
    "let separator = std::path::MAIN_SEPARATOR;",
  ]) {
    cases[code] = [RUST, RUST.replace("== 10", "== 11")].map((text) => ({ [lib]: text.replace("#[cfg(windows)]", code) }));
  }
  for (const [name, [before, after]] of Object.entries(cases)) {
    for (const event of ["pull_request", "push"]) {
      assert.equal(pickJobs(before, after, { event }).windows, "true", `${name} on ${event}`);
    }
  }
});

test("Windows job is skipped for other changes", { skip: process.platform === "win32" }, () => {
  const lib = "crates/hallouminate/src/lib.rs";
  const ci = fs.readFileSync(CI_YML, "utf8").replace(/\r\n/g, "\n");
  const cases = {
    "function without platform code": [{ [lib]: RUST }, { [lib]: RUST.replace("first = 1", "first = 5") }],
    "new file without platform code": [{}, { [lib]: "pub fn shared() {}\n" }],
    "pin bump in another job": [{ ".github/workflows/ci.yml": ci }, { ".github/workflows/ci.yml": ci.replace(/nextest@[0-9.]+/, "nextest@9.9.9") }],
    "workflow schedule": [{ ".github/workflows/ci.yml": ci }, { ".github/workflows/ci.yml": ci.replace(/cron: "[^"]*"/, 'cron: "1 1 * * *"') }],
    "npm launcher": [{}, { "npm/run.js": "\n" }],
    "plugin and docs": [{}, { "plugins/hallouminate/plugin.json": "{}\n", "README.md": "a\n" }],
    "fuzz target": [{}, { "fuzz/Cargo.toml": "\n", "fuzz/fuzz_targets/a.rs": RUST }],
  };
  for (const [name, [before, after]] of Object.entries(cases)) {
    for (const event of ["pull_request", "push"]) {
      assert.equal(pickJobs(before, after, { event }).windows, "false", `${name} on ${event}`);
    }
  }
});

test("Windows job covers whole pushes and fails open", { skip: process.platform === "win32" }, () => {
  const docs = { "README.md": "a\n" };
  const lib = "crates/hallouminate/src/lib.rs";
  assert.equal(pickJobs({}, [{ "Cargo.lock": "version = 4\n" }, docs], { event: "push" }).windows, "true");
  assert.equal(pickJobs({}, docs, { event: "push", beforeSha: "0".repeat(40) }).windows, "true");
  assert.equal(pickJobs({}, {}).windows, "true");
  // Git can list this file, but it cannot print the patch.
  assert.equal(pickJobs({ [lib]: "fn a() {}\n" }, { [lib]: "fn b() {}\n" }, { lostBlob: lib }).windows, "true");
  // The previous commit is not in a depth 2 checkout, so the script fetches it.
  const pushes = [docs, { "README.md": "b\n" }, { "README.md": "c\n" }];
  assert.equal(pickJobs({}, pushes, { event: "push", shallow: true }).windows, "false");
  assert.equal(pickJobs({}, [{ "Cargo.lock": "version = 4\n" }, ...pushes], { event: "push", shallow: true }).windows, "true");
  for (const event of ["schedule", "workflow_dispatch"]) {
    assert.deepEqual(pickJobs({}, docs, { event }), { os: '["ubuntu-latest","macos-latest"]', windows: "true", npm: "true", lease: "true" });
  }
  // A push to main still runs the npm installer and verification lease jobs.
  assert.deepEqual(pickJobs({}, docs, { event: "push" }), { os: '["ubuntu-latest","macos-latest"]', windows: "false", npm: "true", lease: "true" });
  assert.deepEqual(pickJobs({}, docs), { os: '["ubuntu-latest"]', windows: "false", npm: "false", lease: "false" });
});
