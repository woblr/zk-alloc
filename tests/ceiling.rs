//! The cache must respect `ZK_ALLOC_CACHE_BYTES`, whichever threads fill it.
//!
//! In its own test binary because the ceiling is read once per process.

use std::alloc::{GlobalAlloc, Layout};
use std::thread;

use zk_alloc::{cached_bytes, ZkAlloc};

#[test]
fn cache_stays_under_the_ceiling() {
    const ALLOC: ZkAlloc = ZkAlloc::new();
    const CEILING: usize = 8 * 1024 * 1024;
    // First use of the allocator in this process, and no other threads yet.
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", CEILING.to_string());

    for round in 0..50 {
        thread::scope(|s| {
            for t in 0..8usize {
                s.spawn(move || {
                    for step in 0..20 {
                        let live: Vec<_> = (0..8)
                            .map(|i| {
                                let size = 64 * 1024 * (1 + (t + i + step + round) % 12);
                                let layout = Layout::from_size_align(size, 64).unwrap();
                                (unsafe { ALLOC.alloc(layout) }, layout)
                            })
                            .collect();
                        for (p, layout) in live {
                            assert!(!p.is_null());
                            unsafe { ALLOC.dealloc(p, layout) };
                        }
                    }
                });
            }
        });
        // Checked with the threads stopped: the total is summed shard by shard,
        // so a region moving between shards meanwhile could be counted twice.
        assert!(cached_bytes() <= CEILING, "{} cached", cached_bytes());
    }

    // Slack held by idle shards must not keep most of the ceiling unusable.
    assert!(cached_bytes() >= CEILING / 2, "{} cached", cached_bytes());
    let cached = cached_bytes();
    assert_eq!(zk_alloc::release_cache(), cached);
    assert_eq!(cached_bytes(), 0);
}
