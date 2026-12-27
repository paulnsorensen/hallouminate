---
status: draft
last_verified: 2026-12-27
confidence: high
sources:
  - https://sourceware.org/bugzilla/show_bug.cgi?id=30769
  - https://support.microsoft.com/help/3073576
  - https://github.com/lance-format/lance/issues/7242
---
# Daemon memory limits

A busy daemon on Linux used 6 to 10 GB although it needed about 1 GB. Two
causes add up: the memory allocator kept freed memory, and the LanceDB caches
kept entries of files that no longer existed. The daemon now limits the caches
of each store on every platform, uses jemalloc on Linux, and asks macOS to take
freed memory back. No user has to set a limit. None of this is a hard limit for
the whole process.

## Cause 1: the allocator keeps freed memory

The memory allocator of the operating system does not return all freed memory
of the hallouminate daemon. glibc creates up to eight heaps for each CPU, which
is 192 on a machine with 24 CPUs. Each heap keeps the freed memory of one search
or index run for later use. This is why the same work used 6.3 GB with 24 CPUs
and 2.8 GB with 4 CPUs. Users of Lance reported the same growth, and Lance
closed the report without a fix.[^lance-issue]

- Linux with glibc: the `hallouminate` binary uses jemalloc as its global
  allocator.[^allocator] The feature `unprefixed_malloc_on_supported_platforms`
  also replaces `malloc` for ONNX Runtime, which is C++ code.[^features]
  `background_threads` returns freed memory while the daemon is idle.
- macOS: the daemon calls `malloc_zone_pressure_relief` every 30 seconds, which
  asks the system allocator to return freed memory.[^release]
- Windows and musl Linux: nothing. Windows does not need it, and no release uses
  musl.

## Cause 2: the LanceDB caches keep entries of replaced files

In the hallouminate daemon, LanceDB caches index and metadata parts for each
file, and its default limits are 6 GiB and 1 GiB. Each write replaces index
files. The entries of the old files stay in the cache until the limit evicts
them, so in a daemon that indexes all day the caches grow far beyond the size
of the store.

The adapter opens LanceDB with its own `Session`, which limits the index cache
to 512 MB and the metadata cache to 128 MB.[^caches] The limits apply to each
store. A daemon that serves more than one `ground_dir` has one set of caches
for each.

## One of the two fixes is not enough on Linux

On Linux the hallouminate daemon needs both jemalloc and the LanceDB cache
limits to keep its memory low. With only the cache limits, glibc still keeps
freed memory. With only jemalloc, the caches still grow: a replay with 400
rounds reached 2.1 GB and was still rising.

## Measurements

The memory of the hallouminate daemon was measured with a replay. One replay
round is 16 searches, 4 at a time, and one file edit that the daemon reindexes.

Linux x86-64 with 24 CPUs, both daemons at the same time, 1,000 rounds:

| Build | Memory at the end | After 30 s idle | Mean search |
|---|---|---|---|
| Before | 8289 MB, still rising | 8318 MB | 218 ms |
| jemalloc and cache limits | 1293 to 2012 MB, flat | 1154 MB | 192 ms |

GitHub runners with 3 or 4 CPUs, one daemon after the other, 750 rounds, in
MB:[^replay]

| System | Moment | v0.15.0 | Cache limits only | With the allocator fix |
|---|---|---|---|---|
| Linux x86-64 | highest under load | 3018 | 2766 | 1520 |
| Linux x86-64 | 120 s idle | 3017 | 2718 | 984 |
| Linux ARM | highest under load | 2978 | 2686 | 1947 |
| Linux ARM | 120 s idle | 2971 | 2651 | 1080 |
| macOS ARM | highest under load | 2504 | 2680 | 2899 |
| macOS ARM | 120 s idle | 2264 | 1767 | 928 |
| Windows x86-64 | highest under load | 1461 | 1020 | 1082 |
| Windows x86-64 | 120 s idle | 1343 | 836 | 759 |

- macOS: the call lowers only the memory of an idle daemon. Under load all three
  builds move between 0.4 and 2.9 GB. An earlier run with 250 rounds gave the
  same idle result: 2099, 1427 and 753 MB.
- Windows: the cache limits bring almost the whole gain, so the daemon has only
  these limits. The last column includes a rejected call, see below.
- Memory can rise for a short time after the load ends. Linux x86-64 with the
  allocator fix used 1644 MB after 30 s idle, and 984 MB after 120 s.
- Do not compare the mean search time of single runs on these runners. It
  depends mostly on how long the daemon indexes during the run.

Count the memory that belongs to the process alone: `RssAnon` plus `VmSwap` in
`/proc/<pid>/status` on Linux, `footprint <pid>` on macOS, and private bytes on
Windows.

## Rejected alternatives

Other ways to limit the memory of the hallouminate daemon were measured and
rejected. The Linux figures are the memory after 250 replay rounds (200 for
`malloc_trim`) with 24 CPUs and the LanceDB cache limits, where jemalloc used
1.0 to 1.2 GB:

- `MALLOC_ARENA_MAX`, set by each user: the default must work without setup.
- A built-in limit of 16 glibc heaps: 2.4 GB.
- mimalloc: 3.5 to 4.6 GB.
- `malloc_trim` every 30 seconds: 2.7 GB. Before glibc 2.44 it does not return
  the memory of every heap.[^trim]

On Windows, `HeapSetInformation` with `HeapOptimizeResources` every 30
seconds[^heap-optimize] was measured in the 750-round replay above. It saved at
most 80 MB more than the cache limits alone in an idle daemon, and under load
there was no clear difference. That gain does not justify the unsafe code.

## Related

- [[ort-arena-retention]]: the ONNX Runtime arena, an earlier cause of the same
  symptom.
- [[lancedb-adapter-notes]]: how the adapter uses LanceDB.

[^allocator]: `ALLOCATOR` in `crates/hallouminate/src/main.rs`.
[^features]: `tikv-jemallocator` in `crates/hallouminate/Cargo.toml`.
[^release]: `crates/hallouminate-daemon/src/memory_release.rs`.
[^heap-optimize]: <https://support.microsoft.com/help/3073576> describes the retention and the call.
[^lance-issue]: <https://github.com/lance-format/lance/issues/7242>, closed as not planned. It reports the glibc heaps of the Python package.
[^caches]: `INDEX_CACHE_BYTES` and `METADATA_CACHE_BYTES` in `crates/hallouminate-adapters/src/lance.rs`.
[^replay]: Workflow run <https://github.com/paulnsorensen/hallouminate/actions/runs/52085336991> of PR #1012. The script is `.github/temp/memory_replay.py` at commit `76318611`; it was deleted before the merge.
[^trim]: <https://sourceware.org/bugzilla/show_bug.cgi?id=30769>.
