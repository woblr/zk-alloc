//! When a program moves on to other buffer sizes, the cache has to follow.
//!
//! In its own test binary because the ceiling is read once per process and the
//! counters are process-global.

use std::alloc::{GlobalAlloc, Layout};

use zk_alloc::{cached_bytes, stats, ZkAlloc};

const ALLOC: ZkAlloc = ZkAlloc::new();
const MB: usize = 1024 * 1024;
const CEILING: usize = 32 * MB;

/// Hold `count` buffers of `size` bytes at once, then free them.
fn round(size: usize, count: usize) {
    let layout = Layout::from_size_align(size, 64).unwrap();
    let live: Vec<_> = (0..count).map(|_| unsafe { ALLOC.alloc(layout) }).collect();
    for p in live {
        assert!(!p.is_null());
        unsafe { ALLOC.dealloc(p, layout) };
    }
}

#[test]
fn cache_follows_the_working_set() {
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", CEILING.to_string());

    // Phase one, on a thread that then exits: 4 MB buffers fill the cache.
    std::thread::spawn(|| (0..10).for_each(|_| round(4 * MB, 8)))
        .join()
        .unwrap();
    assert_eq!(cached_bytes(), CEILING);

    // Phase two only uses 6 MB buffers, which fit under the ceiling.
    (0..50).for_each(|_| round(6 * MB, 4));
    let before = stats();
    (0..50).for_each(|_| round(6 * MB, 4));
    let after = stats();

    assert_eq!(after.cache_misses, before.cache_misses, "still missing");
    assert_eq!(after.cache_hits - before.cache_hits, 200);
    assert!(cached_bytes() <= CEILING);
}
