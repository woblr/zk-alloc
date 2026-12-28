//! Buffers with an alignment beyond what their size class guarantees must be reused
//! like any other, not pile up in the cache.

use std::alloc::{dealloc, Layout};
use std::hint::black_box;

use zk_alloc::{cached_bytes, stats, ZkAlloc};

#[global_allocator]
static GLOBAL: ZkAlloc = ZkAlloc::new();

const KB: usize = 1024;
const MB: usize = 1024 * KB;

/// The compiler would otherwise remove an allocation that is not used.
unsafe fn alloc(layout: Layout) -> *mut u8 {
    black_box(std::alloc::alloc(layout))
}

/// Allocate and free such a buffer over and over.
fn churn(size: usize, align: usize) {
    const ROUNDS: usize = 200;
    let layout = Layout::from_size_align(size, align).unwrap();
    let (before, cached) = (stats(), cached_bytes());
    for _ in 0..ROUNDS {
        unsafe {
            let p = alloc(layout);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "{size} bytes aligned to {align}");
            p.write_bytes(1, size);
            dealloc(p, layout);
        }
    }
    let mapped = stats().regions_mapped - before.regions_mapped;
    let grown = cached_bytes().saturating_sub(cached);
    println!("{size} aligned to {align}: {mapped} mapped, cache +{grown}");
    assert!(mapped <= 1, "{mapped} regions mapped");
    assert!(grown <= size, "cache grew by {grown} bytes");
}

#[test]
fn over_aligned_buffers_are_reused() {
    churn(256 * KB, 4 * KB);
    churn(256 * KB, 64 * KB);
    churn(MB, 2 * MB);
    churn(4 * MB, 8 * MB);

    // Regions that do not meet the alignment are in the way, but not many: the
    // search goes past them.
    let plain = Layout::from_size_align(512 * KB, 8).unwrap();
    let regions: Vec<_> = (0..4).map(|_| unsafe { alloc(plain) }).collect();
    let aligned = Layout::from_size_align(512 * KB, 64 * MB).unwrap();
    unsafe {
        let p = alloc(aligned);
        assert!(regions.iter().all(|&r| r as usize % (64 * MB) != 0));
        dealloc(p, aligned);
        for &r in &regions {
            dealloc(r, plain);
        }
        let mapped = stats().regions_mapped;
        let q = alloc(aligned);
        assert_eq!(p, q);
        assert_eq!(q as usize % (64 * MB), 0);
        assert_eq!(stats().regions_mapped, mapped, "did not find the region");
        dealloc(q, aligned);
        // The others are all still there.
        let again: Vec<_> = (0..5).map(|_| alloc(plain)).collect();
        assert_eq!(stats().regions_mapped, mapped, "lost a cached region");
        for r in again {
            dealloc(r, plain);
        }
    }
}
