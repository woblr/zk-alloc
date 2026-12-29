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
- **The cache follows the working set.** When it is full, sizes that are no
  longer used are evicted to make room for the ones that are.
- **Growing a buffer moves pages instead of copying them.** When a large `Vec`
  outgrows its size class and no warm region of the next one is cached, the
  pages are remapped with `mremap`, and only the added tail is faulted in.
- **Shrinking a buffer cuts off its tail.** `shrink_to_fit` on a large `Vec` copies
  nothing when more than half of it is kept.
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
| MSM buckets, 6 MB × 16        | 25.7 ms | 28.0 ms | 8.4 ms  | **8.1 ms** |
| `Vec` pushed to 64 MB         | 22 ms   | 37 ms   | **11 ms** | **11 ms** |
| `Vec` pushed to 512 MB        | 172 ms  | 336 ms  | 92–116 ms | 68–204 ms |
| Phase burst, barely touched   | 566 µs  | **63 µs** | 2.04 ms | 1.93 ms |

An FFT round allocates a coefficient vector, fills it and frees it. MSM buckets
are zeroed arrays in which every bucket is then written. The phase burst
allocates 16 zeroed buffers of 2–6 MB, writes two words in each, and frees them
together. The 512 MB row varied between runs, so it is given as a range.

What the numbers say:

- **When buffers are filled, zk-alloc and mimalloc are far ahead of glibc and
  jemalloc** — about 13× on 32–128 MB FFT buffers — because both keep regions
  resident instead of paying the kernel's fault-and-zero cost every round.
- **Against mimalloc it is a tie** on these patterns.
- **jemalloc and glibc win when zeroed buffers are barely touched.** zk-alloc
  overwrites a reused buffer when asked for zeroes, touched or not. That is the
  right trade for the provers below, which fill what they allocate.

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

A real proof also does a lot of arithmetic, so the gains are far smaller than
above. `prover-bench/` proves the same statement repeatedly with
[Plonky3](https://github.com/Plonky3/Plonky3) (BabyBear, Poseidon2, 96 columns)
and arkworks Groth16 (BN254), on the same laptop with all 12 threads. Median
proving time over interleaved runs; differences under about 3% are noise:

| Prover | glibc | jemalloc | mimalloc | zk-alloc |
|--------|------:|---------:|---------:|---------:|
| Plonky3, 2^20 rows             | 2659 ms | 2836 ms | 2537 ms | **2500 ms** |
| Plonky3, 2^18 rows             | 642 ms  | 694 ms  | **619 ms** | **620 ms** |
| Plonky3, 2^18 rows, THP off    | 632 ms  | 699 ms  | 668 ms  | **612 ms** |
| Groth16, 2^17 constraints      | 1552 ms | 1450 ms | 1409 ms | 1386 ms |

What happens underneath, for Plonky3 with 2^20 rows, per proof:

| | glibc | jemalloc | mimalloc | zk-alloc |
|--|------:|---------:|---------:|---------:|
| Kernel time (CPU) | 695 ms  | 886 ms  | 385 ms | **245 ms** |
| Page faults       | 355,000 | 521,000 | 3,300  | **420** |
| Peak memory       | 1413 MB | 1419 MB | 1466 MB | 1414 MB |

So be honest with yourself about your workload:

- **Large proofs** gain the most: about 6% over glibc and 12% over jemalloc at
  2^20 rows. Against mimalloc the difference is within noise.
- **Groth16** varied more between runs than between allocators. Treat it as a tie.
- **Mid-size proofs** are close to parity with glibc and mimalloc, and the cache
  costs memory: at 2^18 rows zk-alloc peaked at 453 MB against glibc's 357 MB.
- **The ceiling trades memory for robustness.** On this 16 GB machine, with
  huge pages on, `ZK_ALLOC_CACHE_BYTES=268435456` (256 MiB) proved as fast as the
  default 1 GiB, and brought the peak at 2^18 rows down to glibc's 358 MB. With
  huge pages off it caused 8× the page faults and twice the kernel time.
  Ceilings above the default did not help.

Measure your own prover before switching:

```sh
cd prover-bench
export RUSTFLAGS="-C target-cpu=native"
cargo run --release -- plonky3 20 3                      # system allocator
cargo run --release --features zk-alloc -- plonky3 20 3  # or jemalloc, mimalloc
```

## Installation

```toml
[dependencies]
zk-alloc = { git = "https://github.com/woblr/zk-alloc", tag = "v1.2.0" }
```

This project is not on crates.io. The crate published there as `zk-alloc` is a
different allocator for provers by another author, so `cargo add zk-alloc` does
not install this one.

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

let mut arena = Arena::with_capacity(256 * 1024 * 1024)?;
for round in 0..10u64 {
    // `None` when the arena is full.
    let scratch = arena.alloc_slice(1 << 20, 0u64).expect("arena too small");
    scratch[0] = round;
    // ... use scratch for the phase ...
    arena.clear(); // O(1); the compiler checks that no slice is still in use
}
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

- The cache holds up to **an eighth of the available memory, at most 1 GiB**, by
  default — deliberately conservative so it never balloons RSS on a workload it
  doesn't help. In a container or systemd unit, "available" is its memory limit
  (cgroup v1 or v2). Override
  with the `ZK_ALLOC_CACHE_BYTES` environment variable (`2G`, `256M` or a plain
  number of bytes) or from code with `zk_alloc::set_cache_ceiling(bytes)`;
  `zk_alloc::cache_ceiling()` returns the value in effect. Raise it when proving is genuinely
  allocation-bound and you have the memory. This is the lever between proving
  speed (a bigger cache stays warmer) and resident footprint.
- **Buffers over 256 MiB** are cached only if they fit in a quarter of the ceiling,
  which the default never allows. With a ceiling of `4G`, allocating, filling and
  freeing 1 GiB over and over took 72 ms per round instead of 600. It is no free
  win: Plonky3 at 2^20 rows was no faster with that ceiling, and peaked at 1797 MB
  instead of 1414 MB.
- `zk_alloc::stats()` reports the cache hit rate — useful for confirming the
  cache is actually being reused for your workload.
- `zk_alloc::soften_cache()` hints the cached regions reclaimable under memory
  pressure (`MADV_FREE`) while keeping them warm; `zk_alloc::release_cache()`
  hands the address space back outright. Call one between unrelated jobs.

## Memory footprint

zk-alloc trades resident memory for speed: a warm cache *is* held memory. It gives
way when memory runs out:

- While the process keeps mapping new memory, cached regions of 256 KiB and more
  are marked as reclaimable (`MADV_FREE`). At a container's memory limit, the
  kernel takes them back instead of killing the process. Some cached memory stays
  unmarked, and growth in small allocations alone does not trigger this.
- If the kernel refuses an allocation, the whole cache is released before the
  allocation is allowed to fail.

If you are memory-bound rather than latency-bound, lower `ZK_ALLOC_CACHE_BYTES`,
or call `soften_cache()` / `release_cache()` when a prover goes idle.

## Platform

Linux only. The allocator depends on `mmap`/`madvise` semantics
(`MADV_HUGEPAGE`, `MADV_FREE`) with no portable equivalent. Other platforms are
out of scope for now.

CI runs the tests on x86-64 and aarch64 with glibc, on x86-64 with musl, and on
32-bit x86. On a 32-bit system, address space is scarce: consider a lower cache
ceiling.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at
your option.
