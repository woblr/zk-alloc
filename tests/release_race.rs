//! `release_cache` racing with allocation must not corrupt the byte counter.
//!
//! In its own test binary because it checks the process-global counter exactly.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use zk_alloc::ZkAlloc;

#[test]
fn counter_survives_concurrent_release() {
    const ALLOC: ZkAlloc = ZkAlloc::new();
    let layout = Layout::from_size_align(64 * 1024, 64).unwrap();
    let done = AtomicBool::new(false);

    thread::scope(|s| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    for _ in 0..20_000 {
                        unsafe {
                            let p = ALLOC.alloc(layout);
                            assert!(!p.is_null());
                            ALLOC.dealloc(p, layout);
                        }
                    }
                })
            })
            .collect();
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                zk_alloc::release_cache();
            }
        });
        let results: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
        done.store(true, Ordering::Relaxed);
        for r in results {
            r.unwrap();
        }
    });

    zk_alloc::release_cache();
    assert_eq!(zk_alloc::cached_bytes(), 0, "counter drifted");
}
