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
of each store on every platform, uses jemalloc on Linux, and asks macOS and
Windows to take freed memory back. No user has to set a limit. None of this is
a hard limit for the whole process.

## Cause 1: the allocator keeps freed memory

The memory allocator of the operating system does not return all freed memory
of the daemon. glibc creates up to eight heaps for each CPU, which is 192 on a
machine with 24 CPUs. Each heap keeps the freed memory of one search or index
run for later use. This is why the same work used 6.3 GB with 24 CPUs and
2.8 GB with 4 CPUs.

- Linux with glibc: the `hallouminate` binary uses jemalloc as its global
  allocator.[^allocator] The feature `unprefixed_malloc_on_supported_platforms`
  also replaces `malloc` for ONNX Runtime, which is C++ code.[^features]
  `background_threads` returns freed memory while the daemon is idle.
- macOS and Windows: the daemon asks the system allocator every 30 seconds to
  return freed memory.[^release] macOS has `malloc_zone_pressure_relief` for
  this, and Windows has `HeapSetInformation` with `HeapOptimizeResources`.
- musl Linux: nothing. No release uses musl.

## Cause 2: the LanceDB caches keep entries of replaced files

LanceDB caches index and metadata parts for each file, and its default limits
are 6 GiB and 1 GiB. Each write replaces index files. The entries of the old
files stay in the cache until the limit evicts them, so in a daemon that
indexes all day the caches grow far beyond the size of the store. Lance has no
plan to change this.[^lance-issue]

The adapter opens LanceDB with its own `Session`, which limits the index cache
to 512 MB and the metadata cache to 128 MB.[^caches] The limits apply to each
store. A daemon that serves more than one `ground_dir` has one set of caches
for each.

## One of the two fixes is not enough

With only the cache limit, glibc still keeps freed memory. With only jemalloc,
the caches still grow: a replay with 400 rounds reached 2.1 GB and was still
rising.

## Measured on Linux

One replay round is 16 searches, 4 at a time, and one file edit that the
daemon reindexes. The machine had 24 CPUs. Both daemons ran at the same time,
for 1,000 rounds.

| Build | Memory at the end | After 30 s idle | Mean search |
|---|---|---|---|
| Before | 8289 MB, still rising | 8318 MB | 218 ms |
| jemalloc and cache limits | 1293 to 2012 MB, flat | 1154 MB | 192 ms |

Count the memory that belongs to the process alone: `RssAnon` plus `VmSwap` in
`/proc/<pid>/status` on Linux, `footprint <pid>` on macOS, and private bytes on
Windows.

## Rejected alternatives

These other fixes for the memory of the daemon were measured on Linux and
rejected:

- `MALLOC_ARENA_MAX`, set by each user: the default must work without setup.
- A built-in limit of 16 glibc heaps: 2.4 GB where jemalloc used 1.2 GB.
- `malloc_trim` every 30 seconds: 2.7 GB. Before glibc 2.44 it does not return
  the memory of every heap.[^trim]
- mimalloc: 3.5 to 4.6 GB.

## Related

- [[ort-arena-retention]]: the ONNX Runtime arena, an earlier cause of the same
  symptom.
- [[lancedb-adapter-notes]]: how the adapter uses LanceDB.

[^allocator]: `ALLOCATOR` in `crates/hallouminate/src/main.rs`.
[^features]: `tikv-jemallocator` in `crates/hallouminate/Cargo.toml`.
[^release]: `crates/hallouminate-daemon/src/memory_release.rs`. Microsoft describes the retention and the call at <https://support.microsoft.com/help/3073576>.
[^lance-issue]: <https://github.com/lance-format/lance/issues/7242>, closed as not planned.
[^caches]: `INDEX_CACHE_BYTES` and `METADATA_CACHE_BYTES` in `crates/hallouminate-adapters/src/lance.rs`.
[^trim]: <https://sourceware.org/bugzilla/show_bug.cgi?id=30769>.
