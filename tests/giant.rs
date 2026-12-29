//! Buffers over 256 MiB are cached if the ceiling leaves enough room for them.
//! The memory is hardly touched, so this needs little of it.

use std::alloc::{GlobalAlloc, Layout};

use zk_alloc::{cached_bytes, set_cache_ceiling, stats, ZkAlloc};

const ALLOC: ZkAlloc = ZkAlloc::new();
const MB: usize = 1 << 20;

#[test]
fn giant_buffers_are_cached_under_a_high_ceiling() {
    let layout = Layout::from_size_align(320 * MB, 64).unwrap();
    let round = || unsafe {
        let p = ALLOC.alloc(layout);
        assert!(!p.is_null());
        p.write(1);
        p.add(layout.size() - 1).write(1);
        ALLOC.dealloc(p, layout);
    };

    set_cache_ceiling(1024 * MB);
    round();
    assert_eq!(cached_bytes(), 0, "takes too much of the ceiling");

    set_cache_ceiling(1280 * MB);
    let mapped = stats().regions_mapped;
    round();
    assert_eq!(cached_bytes(), 320 * MB);
    round();
    assert_eq!(stats().regions_mapped, mapped + 1, "not reused");

    // Still used after the ceiling dropped, but not cached again.
    set_cache_ceiling(512 * MB);
    assert_eq!(cached_bytes(), 320 * MB);
    round();
    assert_eq!(stats().regions_mapped, mapped + 1);
    assert_eq!(cached_bytes(), 0);
    assert_eq!(stats().regions_mapped, stats().regions_unmapped);

    // Beyond the largest class nothing is cached, however high the ceiling.
    #[cfg(target_pointer_width = "64")]
    unsafe {
        set_cache_ceiling(1 << 40);
        let layout = Layout::from_size_align(3585 * MB, 64).unwrap();
        let p = ALLOC.alloc(layout);
        assert!(!p.is_null());
        ALLOC.dealloc(p, layout);
        assert_eq!(cached_bytes(), 0);
    }
}
