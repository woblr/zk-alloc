//! When the kernel refuses memory, the cache must be given up before an
//! allocation is allowed to fail.
//!
//! In its own test binary because it limits the address space of the process.

use std::alloc::{GlobalAlloc, Layout};

use zk_alloc::{cached_bytes, Arena, SecretBuf, ZkAlloc};

const ALLOC: ZkAlloc = ZkAlloc::new();
const MB: usize = 1024 * 1024;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 64).unwrap()
}

/// Fill the cache with 16 regions of 16 MB.
fn fill_cache() {
    let live: Vec<_> = (0..16)
        .map(|_| unsafe { ALLOC.alloc(layout(16 * MB)) })
        .collect();
    for p in live {
        assert!(!p.is_null(), "could not even fill the cache");
        unsafe { ALLOC.dealloc(p, layout(16 * MB)) };
    }
    assert_eq!(cached_bytes(), 256 * MB);
}

fn address_space_in_use() -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: usize = statm.split(' ').next().unwrap().parse().unwrap();
    pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize
}

#[test]
fn cache_is_released_before_failing() {
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", (256 * MB).to_string());
    fill_cache();
    // Room for 64 MB more on top of the full cache.
    let limit = (address_space_in_use() + 64 * MB) as libc::rlim_t;
    let limit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);

    let p = unsafe { ALLOC.alloc(layout(128 * MB)) };
    assert!(!p.is_null(), "large allocation failed with a full cache");
    unsafe { ALLOC.dealloc(p, layout(128 * MB)) };
    zk_alloc::release_cache();

    fill_cache();
    drop(Arena::with_capacity(128 * MB).expect("arena failed with a full cache"));

    fill_cache();
    drop(SecretBuf::new(128 * MB).expect("secret buffer failed with a full cache"));

    // Shrinking by a lot copies into a new region, but must not depend on one.
    zk_alloc::release_cache();
    unsafe {
        let p = ALLOC.alloc(layout(256 * MB));
        let filler = ALLOC.alloc(layout(40 * MB));
        assert!(!p.is_null() && !filler.is_null());
        assert!(ALLOC.alloc(layout(96 * MB)).is_null(), "too much room left");
        p.add(96 * MB - 1).write(7);
        let q = ALLOC.realloc(p, layout(256 * MB), 96 * MB);
        assert_eq!(q, p, "should give back the tail");
        assert_eq!(q.add(96 * MB - 1).read(), 7);
        // The tail really is free again.
        let r = ALLOC.alloc(layout(128 * MB));
        assert!(!r.is_null());
        for (p, size) in [(r, 128), (q, 96), (filler, 40)] {
            ALLOC.dealloc(p, layout(size * MB));
        }
    }
    zk_alloc::release_cache();

    // What really does not fit still fails cleanly.
    fill_cache();
    assert!(unsafe { ALLOC.alloc(layout(1024 * MB)) }.is_null());
}
