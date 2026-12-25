//! Lightweight counters for the large-region cache.
//!
//! They exist to answer "is the cache actually being reused?" during tuning, not
//! to be a precise accounting system. Events that already cost a syscall are
//! counted in the global atomics here; hits and cached bytes are counted per
//! shard in [`crate::cache`], so the fast path shares no counter.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) struct Counters {
    pub misses: AtomicU64,
    pub mapped: AtomicU64,
    pub unmapped: AtomicU64,
}

pub(crate) static STATS: Counters = Counters {
    misses: AtomicU64::new(0),
    mapped: AtomicU64::new(0),
    unmapped: AtomicU64::new(0),
};

/// A snapshot of large-region cache activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Large allocations served from a cached, already-resident region.
    pub cache_hits: u64,
    /// Large allocations that had to ask the kernel for a fresh mapping.
    pub cache_misses: u64,
    /// Regions mapped from the kernel over the process lifetime.
    pub regions_mapped: u64,
    /// Regions returned to the kernel over the process lifetime.
    pub regions_unmapped: u64,
    /// Bytes currently held resident in the cache.
    pub bytes_cached: usize,
}

impl Stats {
    /// Fraction of large allocations satisfied without a syscall, in `0.0..=1.0`.
    /// Returns 0.0 before any large allocation has happened.
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let total = self.cache_hits + self.cache_misses;
        if total == 0 {
            0.0
        } else {
            self.cache_hits as f64 / total as f64
        }
    }
}

/// Read the current cache counters. Briefly locks each cache shard in turn, so
/// call it between phases rather than in a hot loop.
#[must_use]
pub fn stats() -> Stats {
    let (cache_hits, bytes_cached) = crate::cache::totals();
    Stats {
        cache_hits,
        cache_misses: STATS.misses.load(Relaxed),
        regions_mapped: STATS.mapped.load(Relaxed),
        regions_unmapped: STATS.unmapped.load(Relaxed),
        bytes_cached,
    }
}
