# zk-alloc

High-performance Linux allocator for ZK provers — keeps large buffers resident across proof rounds to eliminate page-fault overhead.

[![Website](https://img.shields.io/badge/website-zkmem.com-blue)](https://zkmem.com/zk-alloc)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

<p align="center">
  <img src="docs/hero-r4.jpg" alt="zk-alloc: glibc malloc vs zk-alloc hot cache comparison" width="760">
</p>

General-purpose allocators are built for long-lived, mixed workloads. A prover
is the opposite. A few worker threads churn through enormous, short-lived,
power-of-two buffers — FFT/NTT coefficient vectors, MSM bucket arrays, trace
columns — allocating and freeing gigabytes on every proof round. The default
allocator returns those freed pages to the kernel, so the next round faults and
zeroes them all over again: a page-fault storm sitting right on the critical
path.

zk-alloc keeps them instead.

## How it works

- **Large allocations are cached, resident, by size class.** Anything from
  64 KiB up is rounded to a size class and parked in a pool of live mappings.
  The next request of that class reuses an already-faulted region — no syscall,
  no re-zeroing. This is where the speedup comes from.
- **The cache is sharded per thread**, so concurrent provers rarely contend,
  and regions are fungible: a buffer freed on one thread can be reused on any
  other: a thread with nothing cached takes from another shard before it asks
  the kernel.
- **Regions are advised for transparent huge pages** (`madvise(MADV_HUGEPAGE)`)
  to cut TLB pressure on the big arrays. No hugetlb pool setup is required, but
  the host's THP must be enabled (`madvise` or `always` in
  `/sys/kernel/mm/transparent_hugepage/enabled`); where it is disabled — some
  VMs and containers — this is simply a no-op, not an error.
- **Growing a buffer moves pages instead of copying them.** When a large `Vec`
  outgrows its size class and no warm region of the next one is cached, the
  pages are remapped with `mremap`, and only the added tail is faulted in.
- **Small allocations go to the system allocator**, which already handles a
  `Box<T>` or a short `String` well — there's nothing to gain by reimplementing
  it, so we don't.

Classification is free: `dealloc` is handed the same `Layout` it was allocated
with, so the size class is recomputed directly from the size. There is no
per-allocation header and no global address table on the path.

## Benchmarks

Synthetic patterns drawn from real prover code (`benches/zk_patterns.rs`), each
allocator installed globally and measured head-to-head on a 6-core/12-thread
Intel i7-10750H laptop, Linux 7.0, THP set to `madvise`. These are
micro-benchmarks of the allocation pattern, not a full prover — treat them as
indicative. Median times; lower is better.

| Pattern | glibc | jemalloc | mimalloc | zk-alloc |
|---------|------:|---------:|---------:|---------:|
| FFT round, 8 MB               | 206 µs  | 2.63 ms | 198 µs  | **196 µs** |
| FFT round, 32 MB              | 10.4 ms | 10.7 ms | 793 µs  | **776 µs** |
| FFT round, 128 MB             | 41.5 ms | 42.9 ms | 3.16 ms | **3.11 ms** |
| MSM buckets, 1.5 MB × 19      | 7.8 ms  | 7.8 ms  | **1.39 ms** | 1.43 ms |
| MSM buckets, 6 MB × 16        | 25.7 ms | 28.0 ms | 8.2 ms  | **5.7 ms** |
| `Vec` pushed to 64 MB         | 22 ms   | 37 ms   | **11 ms** | **11 ms** |
| `Vec` pushed to 512 MB        | 172 ms  | 336 ms  | **95–116 ms** | 97–204 ms |
| Phase burst, barely touched   | 566 µs  | **63 µs** | 2.04 ms | 1.93 ms |

An FFT round allocates a coefficient vector, fills it and frees it. MSM buckets
are zeroed arrays in which every bucket is then written. The phase burst
allocates 16 zeroed buffers of 2–6 MB, writes two words in each, and frees them
together. The 512 MB row varied between runs, so it is given as a range.

What the numbers say:

- **When buffers are filled, zk-alloc and mimalloc are far ahead of glibc and
  jemalloc** — about 13× on 32–128 MB FFT buffers — because both keep regions
  resident instead of paying the kernel's fault-and-zero cost every round.
- **Against mimalloc it is mostly a tie.** zk-alloc is ahead on multi-megabyte
  zeroed buffers, where it lets the kernel zero each huge page just before it is
  used instead of clearing the whole buffer up front.
- **jemalloc wins when zeroed buffers are barely touched.** With huge pages, the
  first write to a page zeroes 2 MB. With THP off, zk-alloc matches jemalloc
  here (63 µs), but the 6 MB MSM row rises to 25 ms: huge pages are the better
  trade for a prover.

Reproduce (one allocator per build, chosen by feature):

```sh
cargo bench --bench zk_patterns                            # glibc
cargo bench --features bench-jemalloc --bench zk_patterns  # jemalloc
cargo bench --features bench-mimalloc --bench zk_patterns  # mimalloc
cargo bench --features bench-global   --bench zk_patterns  # zk-alloc
```

### Scaling under parallelism

Provers are parallel (rayon), so the question is how an allocator behaves when
many cores allocate large buffers at once. Each thread repeatedly allocates a
**64 MB** buffer (above glibc's mmap threshold, so glibc and jemalloc both
`munmap` and re-fault it), touches every page, and frees it. Aggregate
throughput, GB/s, higher is better:

| threads | glibc | jemalloc | mimalloc | zk-alloc |
|--------:|------:|---------:|---------:|---------:|
| 1       | 3.4   | 3.4      | 15.4     | 15.4     |
| 4       | 10.7  | 11.3     | 14.3     | 14.3     |
| 12      | 14.0  | 15.5     | 11.4     | 11.4     |

One thread that reuses resident regions already saturates this laptop's memory
bandwidth, so adding threads cannot help zk-alloc or mimalloc, and at 12 threads
glibc and jemalloc are ahead. A server with more memory channels has more
headroom; measure on the machine you prove on.

```sh
cargo run --release --example contention --features bench-jemalloc -- 64 3
cargo run --release --example contention --features bench-global   -- 64 3
```

### On a real prover — read this before you expect a speedup

The numbers above isolate the *allocation* cost. A real proof also does a lot of
arithmetic, and when proving is **compute-bound the allocator is not the
bottleneck**. Proving a ~2^17 plonky2 circuit (repeated squaring) on a 16-core
box, best of 6 rounds (measured with 1.0.0, not repeated since):

| Allocator | Prove time | Peak RSS |
|-----------|-----------:|---------:|
| glibc     | 7.52 s     | 4.7 GB   |
| jemalloc  | 7.52 s     | 4.7 GB   |
| zk-alloc | 7.44 s     | 5.9 GB   |

All three are within noise. The FFTs and Poseidon hashing dominate; the cache
hits 73% but saves time that is lost in the arithmetic. zk-alloc holds ~1 GB
more resident (its cache) for no real gain here.

So be honest with yourself about your workload:

- **Allocation/fault-bound** (very large circuits whose buffers dwarf the
  compute, memory-constrained boxes that are paging, repeated proving of huge
  FFTs, or a profile that shows real time in page faults / `madvise`): this is
  where the gains above show up.
- **Compute-bound** (a typical mid-size proof): expect parity. Use zk-alloc for
  its arena and witness tooling, not for a speedup that isn't there.

Measure your own prover with `stats()` and a profiler before switching. The
honest default ceiling (below) makes zk-alloc *do no harm* if it doesn't help.

## Usage

### As a global allocator

```rust
use zk_alloc::ZkAlloc;

#[global_allocator]
static GLOBAL: ZkAlloc = ZkAlloc::new();
```

Put this in your **binary or benchmark, not in a library**. A library that sets
`#[global_allocator]` forces the choice on everything downstream, and the global
allocator can only be set once per build. (This is also why halo2, plonky2, and
friends leave it to the final binary.)

### Scoped arena

For a phase whose scratch buffers all die together — witness generation, a
commitment round — an [`Arena`] bump-allocates and frees everything at once in
O(1):

```rust
use zk_alloc::Arena;

let arena = Arena::with_capacity(256 * 1024 * 1024)?;
let scratch = arena.alloc_array::<u64>(1 << 20);
// ... use scratch for the phase ...
unsafe { arena.reset() };   // O(1); all pointers from the arena are now invalid
# Ok::<(), zk_alloc::MapFailed>(())
```

### Secret witness data

[`SecretBuf`] is a swap-locked (`mlock`), guard-fenced, wipe-on-drop buffer for
private inputs, left out of core dumps:

```rust
use zk_alloc::SecretBuf;

let mut witness = SecretBuf::new(4096)?;
witness.as_mut_slice()[0] = 42;
// ... wiped with explicit_bzero when dropped ...
# Ok::<(), zk_alloc::MapFailed>(())
```

It protects the buffer, not copies you make elsewhere: a value read into a local
lives in registers and on the stack, beyond its reach.

## Tuning

- The cache holds up to **`min(RAM/8, 1 GiB)`** by default — deliberately
  conservative so it never balloons RSS on a workload it doesn't help. Override
  with `ZK_ALLOC_CACHE_BYTES` (in bytes); raise it when proving is genuinely
  allocation-bound and you have the memory. This is the lever between proving
  speed (a bigger cache stays warmer) and resident footprint.
- `zk_alloc::stats()` reports the cache hit rate — useful for confirming the
  cache is actually being reused for your workload.
- `zk_alloc::soften_cache()` hints the cached regions reclaimable under memory
  pressure (`MADV_FREE`) while keeping them warm; `zk_alloc::release_cache()`
  hands the address space back outright. Call one between unrelated jobs.

## Memory footprint

zk-alloc trades resident memory for speed: a warm cache *is* held memory. If
you are memory-bound rather than latency-bound, lower `ZK_ALLOC_CACHE_BYTES`,
or call `soften_cache()` / `release_cache()` when a prover goes idle.

## Platform

Linux only. The allocator depends on `mmap`/`madvise` semantics
(`MADV_HUGEPAGE`, `MADV_FREE`) with no portable equivalent. Other platforms are
out of scope for now.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at
your option.
