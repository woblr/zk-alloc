//! Changing the cache ceiling while the program runs.
//!
//! In its own test binary because the ceiling is global.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;

use zk_alloc::{cache_ceiling, cached_bytes, set_cache_ceiling, ZkAlloc};

const ALLOC: ZkAlloc = ZkAlloc::new();
const MB: usize = 1024 * 1024;

/// Allocate `count` regions of `size` bytes at once, then free them all.
fn churn(count: usize, size: usize) {
    let layout = Layout::from_size_align(size, 64).unwrap();
    let live: Vec<_> = (0..count).map(|_| unsafe { ALLOC.alloc(layout) }).collect();
    for p in live {
        assert!(!p.is_null());
        unsafe { ALLOC.dealloc(p, layout) };
    }
}

#[test]
fn ceiling_can_change_at_any_time() {
    // The environment only provides the initial value.
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", "32M");
    assert_eq!(cache_ceiling(), 32 * MB);
    churn(64, MB);
    assert_eq!(cached_bytes(), 32 * MB);

    // Raising it makes room, lowering it takes effect at once.
    set_cache_ceiling(64 * MB);
    assert_eq!(cache_ceiling(), 64 * MB);
    churn(64, MB);
    assert_eq!(cached_bytes(), 64 * MB);
    set_cache_ceiling(10 * MB);
    assert_eq!(cached_bytes(), 10 * MB);
    set_cache_ceiling(0);
    assert_eq!(cached_bytes(), 0);
    churn(4, MB);
    assert_eq!(cached_bytes(), 0);

    // While other threads use the cache.
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        for t in 0..6 {
            let stop = &stop;
            s.spawn(move || {
                while !stop.load(Relaxed) {
                    churn(4, (1 + t % 3) * 64 * 1024);
                }
            });
        }
        for i in 0..2000 {
            set_cache_ceiling([0, MB, 64 * MB][i % 3]);
        }
        stop.store(true, Relaxed);
    });
    set_cache_ceiling(0);
    assert_eq!(cached_bytes(), 0);

    // No part of the ceiling got lost along the way.
    set_cache_ceiling(64 * MB);
    churn(80, MB);
    assert_eq!(cached_bytes(), 64 * MB);
}
