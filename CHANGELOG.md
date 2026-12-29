# Changelog

All notable changes to `zk-alloc` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- A full cache could get the process killed at a container's memory limit. Cached
  regions are now marked as reclaimable while the process grows, so the kernel can
  take them back first.
- Buffers of at least 64 KiB aligned to more than their size class guarantees (4 KiB
  below 2 MiB, 2 MiB from there on) were never served from the cache. Those aligned
  to at most 2 MiB still went into it, so a loop allocating them filled it up to
  the ceiling with memory it did not reuse.

### Changed

- Buffers over 256 MiB are cached if they take up at most a quarter of the ceiling
  (and 3.5 GiB). They never were before, however high the ceiling. Nothing changes
  with the default ceiling. With one above 1 GiB, peak memory can rise.
- Finding a cached region that another thread freed no longer tries the lock of
  every shard. With 64 shards, as on a large server, this takes about 0.1 µs
  instead of 0.6 µs.

## [1.2.0] - 2026-12-26

Upgrading is recommended if you use `Arena::secure_clear` or `secure_reset`: they
could leave secrets in memory. The public API only grows.

### Added

- `set_cache_ceiling` changes the cache ceiling at run time and `cache_ceiling`
  returns the one in effect.
- `ZK_ALLOC_CACHE_BYTES` accepts units, such as `2G` or `256MiB`. Such values used
  to be ignored silently.

### Changed

- Shrinking a large `Vec` (`shrink_to_fit`, `into_boxed_slice`) unmaps its tail
  instead of copying the rest, if more than half is kept and no cached region of
  the new size is available. Shrinking no longer fails when memory is exhausted,
  as long as the result is at least 64 KiB.

### Fixed

- `Arena::secure_clear` and `secure_reset` also wipe what was allocated before
  earlier calls to `clear` or `reset`. Secrets from then used to stay in memory if
  the last round used less of the arena.
- A region the kernel refuses to unmap, which happens near the limit on the number
  of mappings (`vm.max_map_count`), is no longer leaked: its memory is released and
  its address space reused.
- The crate compiles for 32-bit Linux targets.
- A `ZK_ALLOC_CACHE_BYTES` value of 64 KiB or more, padding included, made the
  program hang on its first large allocation.

## [1.1.0] - 2026-12-25

Fixes several serious bugs in 1.0.0, including memory safety ones; upgrading is
recommended. The public API only grows.

### Added
- Safe `Arena` API: `alloc_slice` and `alloc_slice_with` return initialized
  slices that borrow the arena, and `clear` / `secure_clear` free them all.
- `prover-bench/`: Plonky3 and Groth16 under each allocator. CI proves and
  verifies with both on top of zk-alloc.
- `SecretBuf` is left out of core dumps (`MADV_DONTDUMP`) and implements `Debug`
  without revealing its contents.

### Changed
- `alloc_zeroed` overwrites reused regions instead of dropping their pages with
  `MADV_DONTNEED`. In Plonky3 this cuts kernel time by up to two thirds, and
  proving time by about 7% where huge pages are unavailable. Zeroed buffers that
  are barely touched get slower.
- Growing a large `Vec` moves its pages with `mremap` instead of copying them
  when no cached region of the new size is available.
- Hit and byte counters are kept per shard, so threads reusing small cached
  regions no longer share a cache line.

### Fixed
- **The default cache ceiling respects container memory limits** (cgroup v1 and
  v2). It was based on the RAM of the whole machine, so a process could be
  killed for exceeding its limit because of cached memory.
- **An allocation no longer fails while the cache holds memory.** If the kernel
  refuses a request, the cache is released and the request retried.
- **A full cache follows the program to new buffer sizes.** Regions of sizes no
  longer in use used to occupy it for good, so once the ceiling was reached,
  later phases could go uncached. They are now evicted to make room.
- **A forked child no longer deadlocks** on its first large allocation when
  another thread of the parent was using the cache at the time of the `fork`.
- **Sharding now works.** Every thread was mapped to the same cache shard, so
  all large allocations contended on one lock. Threads are now spread
  round-robin, and a thread whose shard is empty takes a cached region from
  another shard before mapping a new one.
- `alloc_zeroed` could return stale data when `MADV_DONTNEED` failed, as it does
  on locked pages (`mlockall`).
- `release_cache()` racing with other threads could wrap the cached-bytes
  counter and permanently disable caching.
- `SecretBuf::new` and `Arena::with_capacity` return an error for lengths that
  overflow. `SecretBuf` could wrap to a tiny mapping and then allow access out of
  bounds from safe code.
- `SecretBuf::new` returns an error if its guard pages cannot be installed,
  instead of silently continuing without them in release builds.
- `SecretBuf` and `soften_cache()` use the kernel's real page size, for aarch64
  kernels with 16 or 64 KiB pages.
- The crate compiles again. The last commits of 1.0.0 did not.

## [1.0.0] - 2026-06-08

A ground-up rewrite. The 0.2 line was a three-arena bump allocator that never
reclaimed individual frees — as a global allocator it exhausted its arenas and
fell through to the system allocator under any allocate/free churn. 1.0 replaces
that with a design that actually reclaims, and that targets the one thing a
prover does that a general allocator handles poorly: re-acquiring large buffers
round after round.

### Added
- **Large-region cache.** Allocations of 64 KiB and up are rounded to a size
  class and cached resident in sharded, intrusive free lists. Reuse skips the
  kernel page-fault-and-zero cost that dominates large-buffer churn — 4–5×
  faster than glibc and jemalloc on multi-megabyte FFT-round patterns, and on
  par with or ahead of mimalloc, in the bundled benchmarks (which can run each
  allocator head-to-head via the `bench-jemalloc` / `bench-mimalloc` features).
- **Lazy zeroing for `alloc_zeroed`.** A reused region is re-zeroed with
  `MADV_DONTNEED` rather than an eager memset, so untouched pages never fault —
  matching `calloc`'s laziness on sparse, zero-initialized buffers.
- **Transparent huge pages** for large regions via `madvise(MADV_HUGEPAGE)`,
  with no hugetlb pool setup required.
- **`ZkAlloc`** global allocator: routes small allocations to the system
  allocator and large ones to the cache, classifying frees from the layout
  alone (no header, no global table).
- **`Arena`**: a scoped, huge-page-backed bump allocator with O(1) `reset` and a
  secure-wipe variant.
- **`SecretBuf`**: a swap-locked (`mlock`), guard-fenced, wipe-on-drop buffer
  for witness data.
- **Observability and tuning**: `stats()` (cache hit rate), `cached_bytes()`,
  `release_cache()` (return address space), `soften_cache()` (`MADV_FREE` warm
  release), and the `ZK_ALLOC_CACHE_BYTES` environment override (default:
  `min(RAM/8, 1 GiB)`).

### Changed
- **Linux only.** The allocator now depends on `mmap`/`madvise` semantics with
  no portable equivalent; the macOS and Windows backends from 0.2 are dropped.

### Notes
- Verified race-free under ThreadSanitizer (concurrent allocate/free and
  cross-thread free).
