//! Cached memory must not get the process killed: while the process grows, the
//! kernel has to be able to take it back.
//!
//! In its own test binary because it looks at the memory of the whole process.

use std::alloc::{GlobalAlloc, Layout};

use zk_alloc::{cached_bytes, ZkAlloc};

const ALLOC: ZkAlloc = ZkAlloc::new();
const MB: usize = 1024 * 1024;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 64).unwrap()
}

/// Memory the kernel may reclaim without writing it anywhere.
fn reclaimable() -> usize {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let kb = |line: &str| line.split_whitespace().nth(1)?.parse::<usize>().ok();
    let lines = smaps.lines().filter(|l| l.starts_with("LazyFree:"));
    lines.filter_map(kb).sum::<usize>() * 1024
}

/// Hold eight filled buffers of 8 MB, checking them, then free them.
fn phase(tag: u8) {
    let live: Vec<_> = (0..8)
        .map(|_| unsafe { ALLOC.alloc(layout(8 * MB)) })
        .collect();
    for &p in &live {
        assert!(!p.is_null());
        unsafe { p.write_bytes(tag, 8 * MB) };
    }
    for p in live {
        let bytes = unsafe { std::slice::from_raw_parts(p, 8 * MB) };
        assert!(bytes.iter().all(|&b| b == tag));
        unsafe { ALLOC.dealloc(p, layout(8 * MB)) };
    }
}

#[test]
fn growing_offers_the_cache_to_the_kernel() {
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", "64M");
    // The second phase reuses the regions, which does not make the process grow.
    phase(1);
    phase(2);
    assert_eq!(cached_bytes(), 64 * MB);
    assert_eq!(reclaimable(), 0);

    // Other sizes do. A quarter of each region is kept back.
    let new = [(); 2].map(|()| unsafe { ALLOC.alloc(layout(3 * MB)) });
    assert!(new.iter().all(|p| !p.is_null()));
    assert!(reclaimable() >= 40 * MB, "{} bytes", reclaimable());
    assert_eq!(cached_bytes(), 64 * MB, "still cached");

    // Using the regions again takes them back.
    phase(3);
    assert!(reclaimable() < MB, "{} bytes", reclaimable());
    for p in new {
        unsafe { ALLOC.dealloc(p, layout(3 * MB)) };
    }
}
