"""TEMPORARY: measure the memory of a busy daemon on Linux, macOS and Windows.

Usage: memory_replay.py run LABEL BINARY ROUNDS OUT_DIR
       memory_replay.py summary OUT_DIR

Each round runs 16 searches, 4 at a time, and then edits one file, so that the
daemon reindexes it. The workload is seeded: every binary sees the same one.
"""

import ctypes
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SOURCES = {"wiki": ".hallouminate/wiki", "docs": "docs", "plugins": "plugins"}
SEARCHES = 16
SAMPLE_ROUNDS = 10
MAX_SECONDS = 50 * 60
# Four release intervals of the daemon.
IDLE_SECONDS = (0, 30, 60, 120)
MB = 1024 * 1024


class ProcessMemoryCounters(ctypes.Structure):
    """`PROCESS_MEMORY_COUNTERS_EX` of the Windows API."""

    _fields_ = [
        ("cb", ctypes.c_uint32),
        ("PageFaultCount", ctypes.c_uint32),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


def memory_mb(process):
    """Return the memory that belongs to the process alone."""
    if sys.platform == "win32":
        # Private bytes.
        counters = ProcessMemoryCounters(cb=ctypes.sizeof(ProcessMemoryCounters))
        handle = ctypes.c_void_p(int(process._handle))
        size = ctypes.sizeof(counters)
        if not ctypes.windll.kernel32.K32GetProcessMemoryInfo(handle, ctypes.byref(counters), size):
            raise ctypes.WinError()
        return counters.PrivateUsage / MB
    if sys.platform == "darwin":
        # `ri_phys_footprint` of `rusage_info_v0`: a 16-byte UUID, then u64 fields.
        usage = (ctypes.c_uint64 * 64)()
        if ctypes.CDLL(None, use_errno=True).proc_pid_rusage(process.pid, 0, usage):
            raise OSError(ctypes.get_errno(), "proc_pid_rusage")
        return usage[9] / MB
    kilobytes = 0
    for line in Path(f"/proc/{process.pid}/status").read_text().splitlines():
        if line.startswith(("RssAnon:", "VmSwap:")):
            kilobytes += int(line.split()[1])
    return kilobytes / 1024


def retry(command, env, cwd):
    """Run a command that needs the network, up to five times."""
    for attempt in range(1, 6):
        if subprocess.run(command, check=False, env=env, cwd=cwd).returncode == 0:
            return
        time.sleep(attempt * 20)
    raise SystemExit(f"failed five times: {command}")


def prepare(work, models):
    """Copy the corpora and write the daemon configuration."""
    shutil.rmtree(work, ignore_errors=True)
    files = {}
    config = []
    for name, source in SOURCES.items():
        target = work / "corpora" / name
        for path in sorted((REPO / source).rglob("*.md")):
            copy = target / path.relative_to(REPO / source)
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, copy)
            files.setdefault(name, []).append(copy)
        config += ["[[corpus]]", f'name = "{name}"', f"paths = [{json.dumps(str(target))}]", 'globs = ["**/*.md"]', ""]
    config += [
        "[storage]",
        f"ground_dir = {json.dumps(str(work / 'ground'))}",
        "[embeddings]",
        "enabled = true",
        'model = "snowflake/snowflake-arctic-embed-s"',
        "quantized = false",
        f"cache_dir = {json.dumps(str(models))}",
        "[daemon]",
        "idle_exit_secs = 0",
        "maintenance_interval_secs = 300",
        "defer_bound_secs = 300",
        "debt_soft_fragments = 1000",
        "debt_hard_fragments = 3000",
    ]
    (work / "config.toml").write_text("\n".join(config) + "\n", encoding="utf-8")
    # Stop the search for a repository here.
    (work / ".git").mkdir()
    (work / ".hallouminate").mkdir()
    (work / ".hallouminate/config.toml").write_text("# replay\n")
    return files


def daemon_log(work):
    logs = [work / "output.log", *(work / "state").rglob("daemon.log")]
    return "".join(log.read_text(encoding="utf-8", errors="replace") for log in logs)


def run(label, binary, rounds, out):
    out = out.resolve()
    binary = str(Path(binary).resolve())
    work = out / label
    files = prepare(work, out / "models")
    config = str(work / "config.toml")
    env = dict(
        os.environ,
        # The path of a Unix socket must be short.
        HALLOUMINATE_SOCKET=str(Path(tempfile.mkdtemp()) / "daemon.sock"),
        XDG_STATE_HOME=str(work / "state"),
    )
    retry([binary, "config", "download", "--config", config], env, work)
    with (work / "output.log").open("wb") as sink:
        daemon = subprocess.Popen(
            [binary, "daemon", "--config", config], env=env, cwd=work, stdout=sink, stderr=sink
        )
    try:
        result = replay(label, binary, rounds, env, work, files, daemon)
    except BaseException:
        print(daemon_log(work)[-5000:], flush=True)
        raise
    finally:
        subprocess.run([binary, "daemon", "stop"], check=False, env=env, cwd=work)
        try:
            daemon.wait(60)
        except subprocess.TimeoutExpired:
            daemon.kill()
    (out / f"{label}.json").write_text(json.dumps(result))
    if "cannot return freed memory" in daemon_log(work):
        raise SystemExit("the daemon could not return freed memory")
    if result["failures"]:
        raise SystemExit(f"{result['failures']} searches failed")
    if result["rounds"] < rounds:
        raise SystemExit(f"only {result['rounds']} of {rounds} rounds ran within the time limit")


def replay(label, binary, rounds, env, work, files, daemon):
    deadline = time.monotonic() + 180
    # `daemon status` also succeeds without a daemon. Only a daemon reports its debt.
    status = [binary, "daemon", "status"]
    while b"debt:" not in subprocess.run(status, check=False, env=env, cwd=work, capture_output=True).stdout:
        if daemon.poll() is not None or time.monotonic() > deadline:
            raise SystemExit(f"{label}: the daemon did not start")
        time.sleep(0.5)
    subprocess.run([binary, "index"], env=env, cwd=work, check=True, stdout=subprocess.DEVNULL)

    queries = []
    for name, paths in files.items():
        for path in paths:
            for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
                if line.startswith("#") and len(line) > 12:
                    queries.append((name, line.lstrip("# ")[:120]))

    def ground(query):
        begin = time.monotonic()
        done = subprocess.run(
            [binary, "ground", "--corpus", query[0], "--format", "json", "--", query[1]],
            check=False, env=env, cwd=work, capture_output=True,
        )
        if done.returncode:
            print(query, done.stderr[-500:], flush=True)
        return done.returncode, (time.monotonic() - begin) * 1000

    def sample():
        if daemon.poll() is not None:
            raise SystemExit(f"{label}: the daemon exited with {daemon.returncode}")
        return memory_mb(daemon)

    rng = random.Random(7)
    samples = {}
    latencies = []
    failures = 0
    started = time.monotonic()
    with ThreadPoolExecutor(4) as pool:
        for number in range(rounds + 1):
            if number % SAMPLE_ROUNDS == 0:
                samples[number] = sample()
                elapsed = time.monotonic() - started
                print(f"{label} round {number}: {samples[number]:.0f} MB, {elapsed:.0f} s", flush=True)
                if number == rounds or elapsed > MAX_SECONDS:
                    break
            for code, latency in pool.map(ground, rng.choices(queries, k=SEARCHES)):
                failures += code != 0
                latencies.append(latency)
            path = rng.choice(files[rng.choice(sorted(files))])
            with path.open("a", encoding="utf-8") as handle:
                handle.write(f"\n## Round {number}\n\nEdit {rng.random()} for the watcher.\n")
    idle = {}
    stopped = time.monotonic()
    for seconds in IDLE_SECONDS:
        time.sleep(max(0, stopped + seconds - time.monotonic()))
        idle[seconds] = sample()
        print(f"{label} after {seconds} s idle: {idle[seconds]:.0f} MB", flush=True)
    return {
        "label": label,
        "samples": samples,
        "idle": idle,
        "mean_ms": statistics.fmean(latencies),
        "failures": failures,
        "rounds": number,
    }


def summary(out):
    results = [json.loads(path.read_text()) for path in sorted(out.glob("*.json"))]
    rounds = max((list(result["samples"]) for result in results), key=len)
    print(f"### {sys.platform}, {os.cpu_count()} CPUs: daemon memory in MB\n")
    print("| Round | " + " | ".join(result["label"] for result in results) + " |")
    print("|---|" + "---|" * len(results))
    rows = [(number, [result["samples"].get(number) for result in results]) for number in rounds[::5]]
    for seconds in map(str, IDLE_SECONDS):
        rows.append((f"after {seconds} s idle", [result["idle"][seconds] for result in results]))
    rows.append(("highest", [max(result["samples"].values()) for result in results]))
    rows.append(("mean", [statistics.fmean(result["samples"].values()) for result in results]))
    rows.append(("mean search, ms", [result["mean_ms"] for result in results]))
    rows.append(("failed searches", [result["failures"] for result in results]))
    rows.append(("rounds completed", [result["rounds"] for result in results]))
    for name, values in rows:
        cells = ["" if value is None else f"{value:.0f}" for value in values]
        print(f"| {name} | " + " | ".join(cells) + " |")


if sys.argv[1] == "run":
    run(sys.argv[2], sys.argv[3], int(sys.argv[4]), Path(sys.argv[5]))
else:
    summary(Path(sys.argv[2]))
