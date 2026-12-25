//! The [`ZkAlloc`] global allocator.
//!
//! It is a thin router. Small requests go to the system allocator, which is
//! already good at them and which we never out-think on a `Box<u8>`. Large
//! requests — the prover's FFT coefficient vectors, MSM bucket arrays, trace
//! columns — go to the resident size-class cache in [`crate::cache`], where the
//! real speedup lives.
//!
//! Routing is by `layout.size()` alone, and `dealloc` sees the same layout it
//! was allocated with, so a freed pointer is classified without any lookup.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr::copy_nonoverlapping;

use crate::cache;
use crate::config::LARGE_THRESHOLD;
use crate::size_class::class_of;

/// A `#[global_allocator]` tuned for zero-knowledge provers on Linux.
///
/// ```no_run
/// use zk_alloc::ZkAlloc;
///
/// #[global_allocator]
/// static GLOBAL: ZkAlloc = ZkAlloc::new();
/// ```
///
/// Set this in your **binary or benchmark**, never in a library: a crate that
/// sets `#[global_allocator]` forces the choice on everything that depends on
/// it, and the allocator can only be set once in a build.
#[derive(Clone, Copy, Debug, Default)]
pub struct ZkAlloc;

impl ZkAlloc {
    /// Construct the allocator. `const`, so it can initialize a `static`.
    #[must_use]
    pub const fn new() -> Self {
        ZkAlloc
    }
}

/// Run a small allocation; if it fails, release the cache and try once more.
#[inline]
fn or_reclaim(allocate: impl Fn() -> *mut u8) -> *mut u8 {
    #[cold]
    fn reclaim() -> bool {
        cache::release_all() > 0
    }
    let p = allocate();
    if p.is_null() && reclaim() {
        return allocate();
    }
    p
}

unsafe impl GlobalAlloc for ZkAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= LARGE_THRESHOLD {
            cache::alloc(layout.size(), layout.align())
        } else {
            or_reclaim(|| System.alloc(layout))
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() >= LARGE_THRESHOLD {
            cache::dealloc(ptr, layout.size(), layout.align());
        } else {
            System.dealloc(ptr, layout);
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= LARGE_THRESHOLD {
            cache::alloc_zeroed(layout.size(), layout.align())
        } else {
            or_reclaim(|| System.alloc_zeroed(layout))
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size();

        // Both sides small: System may grow in place, so let it try.
        if old_size < LARGE_THRESHOLD && new_size < LARGE_THRESHOLD {
            return or_reclaim(|| System.realloc(ptr, layout, new_size));
        }

        // Both sides large and in the same size class: the existing region
        // already spans the new request, so hand the same pointer back.
        if old_size >= LARGE_THRESHOLD
            && new_size >= LARGE_THRESHOLD
            && class_of(old_size).total == class_of(new_size).total
        {
            return ptr;
        }

        // Growing within the large path: may be able to move the pages instead of
        // copying them.
        if old_size >= LARGE_THRESHOLD && new_size > old_size {
            let new_ptr = cache::grow(ptr, old_size, new_size, layout.align());
            if !new_ptr.is_null() {
                return new_ptr;
            }
        }

        // Shrinking within the large path: may be able to just cut off the tail.
        if new_size >= LARGE_THRESHOLD && new_size < old_size {
            return cache::shrink(ptr, old_size, new_size, layout.align());
        }

        // Anything else (crossing the threshold, or growth that failed): allocate fresh, copy the overlap, free the old block.
        let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
        let new_ptr = self.alloc(new_layout);
        if !new_ptr.is_null() {
            copy_nonoverlapping(ptr, new_ptr, old_size.min(new_size));
            self.dealloc(ptr, layout);
        }
        new_ptr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the allocator directly without installing it globally, so the
    // test process keeps its normal allocator. The cache is process-global and
    // tests run in parallel, so tests that expect a region back use a size class
    // of their own.
    const ALLOC: ZkAlloc = ZkAlloc::new();

    #[test]
    fn small_roundtrip() {
        let layout = Layout::from_size_align(128, 16).unwrap();
        unsafe {
            let p = ALLOC.alloc(layout);
            assert!(!p.is_null());
            p.write_bytes(0xA5, 128);
            assert_eq!(p.read(), 0xA5);
            ALLOC.dealloc(p, layout);
        }
    }

    #[test]
    fn large_roundtrip_and_reuse() {
        let layout = Layout::from_size_align(2 * 1024 * 1024, 64).unwrap();
        unsafe {
            let a = ALLOC.alloc(layout);
            assert!(!a.is_null());
            assert_eq!(a as usize % 64, 0);
            *a = 1;
            *a.add(layout.size() - 1) = 2;
            ALLOC.dealloc(a, layout);

            // The next same-class request should reuse the very region we freed.
            let b = ALLOC.alloc(layout);
            assert_eq!(a, b, "large free should be cached and reused");
            ALLOC.dealloc(b, layout);
        }
    }

    #[test]
    fn large_alloc_zeroed_clears_reused_region() {
        let layout = Layout::from_size_align(3 * 1024 * 1024, 64).unwrap();
        unsafe {
            let a = ALLOC.alloc(layout);
            std::ptr::write_bytes(a, 0xFF, layout.size());
            ALLOC.dealloc(a, layout);

            let z = ALLOC.alloc_zeroed(layout);
            assert_eq!(z, a, "should reuse the dirtied region");
            for i in 0..layout.size() {
                assert_eq!(*z.add(i), 0, "byte {i} not zeroed");
            }
            ALLOC.dealloc(z, layout);
        }
    }

    #[test]
    fn alloc_zeroed_clears_locked_pages() {
        // Locked pages cannot be dropped with MADV_DONTNEED, so an allocator that
        // zeroes that way must not rely on it here.
        let layout = Layout::from_size_align(20 * 1024 * 1024, 64).unwrap();
        unsafe {
            let a = ALLOC.alloc(layout);
            std::ptr::write_bytes(a, 0xFF, layout.size());
            if libc::mlock(a.cast(), 4096) != 0 {
                eprintln!("mlock not permitted here, skipping");
                ALLOC.dealloc(a, layout);
                return;
            }
            ALLOC.dealloc(a, layout);

            let z = ALLOC.alloc_zeroed(layout);
            assert_eq!(z, a, "should reuse the locked region");
            let bytes = std::slice::from_raw_parts(z, layout.size());
            assert!(bytes.iter().all(|&b| b == 0), "stale bytes returned");
            libc::munlock(z.cast(), 4096);
            ALLOC.dealloc(z, layout);
        }
    }

    #[test]
    fn region_freed_on_another_thread_is_reused() {
        let layout = Layout::from_size_align(5 * 1024 * 1024, 64).unwrap();
        unsafe {
            let a = ALLOC.alloc(layout) as usize;
            std::thread::spawn(move || ALLOC.dealloc(a as *mut u8, layout))
                .join()
                .unwrap();
            let b = ALLOC.alloc(layout);
            assert_eq!(a, b as usize, "should take the region from its shard");
            ALLOC.dealloc(b, layout);
        }
    }

    /// Grow through several classes and check the contents
    /// and the alignment at every step.
    unsafe fn check_growth(sizes: &[usize], align: usize, prepare: unsafe fn(*mut u8, usize)) {
        let layout = |size| Layout::from_size_align(size, align).unwrap();
        let word = |i: usize| (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut size = sizes[0];
        let mut p = ALLOC.alloc(layout(size));
        assert!(!p.is_null());
        let mut filled = 0;
        for &next in sizes.iter().skip(1).chain([&0]) {
            for i in filled..size / 8 {
                p.cast::<u64>().add(i).write(word(i));
            }
            filled = size / 8;
            for i in 0..filled {
                assert_eq!(p.cast::<u64>().add(i).read(), word(i), "word {i} at {size}");
            }
            if next == 0 {
                break;
            }
            prepare(p, size);
            p = ALLOC.realloc(p, layout(size), next);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0);
            size = next;
        }
        ALLOC.dealloc(p, layout(size));
    }

    const MB: usize = 1024 * 1024;

    #[test]
    fn realloc_growth_keeps_contents() {
        let sizes = [70_000, MB, 7 * MB, 14 * MB, 28 * MB, 300 * MB, 340 * MB];
        unsafe {
            check_growth(&sizes, 8, |_, _| {});
            // Again, now that some of these classes are cached.
            check_growth(&sizes, 8, |_, _| {});
        }
    }

    #[test]
    fn realloc_growth_keeps_large_alignment() {
        unsafe { check_growth(&[6 * MB, 12 * MB, 24 * MB], 8 * MB, |_, _| {}) };
    }

    #[test]
    fn realloc_growth_falls_back_to_copy() {
        // Splitting the mapping makes mremap refuse to grow it.
        unsafe fn split(p: *mut u8, size: usize) {
            let half = (size / 2) & !(MB - 1);
            assert_eq!(libc::madvise(p.cast(), half, libc::MADV_DONTDUMP), 0);
        }
        unsafe { check_growth(&[40 * MB, 80 * MB], 8, split) };
    }

    /// Shrink from `old` to `new` bytes, check what is kept, and return whether
    /// the allocation stayed where it was.
    unsafe fn check_shrink(old: usize, new: usize, align: usize) -> bool {
        let layout = |size| Layout::from_size_align(size, align).unwrap();
        let p = ALLOC.alloc(layout(old));
        assert!(!p.is_null());
        for i in (0..old).step_by(4096) {
            p.add(i).cast::<usize>().write(i);
        }
        let q = ALLOC.realloc(p, layout(old), new);
        assert!(!q.is_null());
        assert_eq!(q as usize % align, 0);
        for i in (0..new).step_by(4096) {
            assert_eq!(q.add(i).cast::<usize>().read(), i);
        }
        q.add(new - 1).write(1);
        ALLOC.dealloc(q, layout(new));
        p == q
    }

    #[test]
    fn realloc_shrink_cuts_off_the_tail() {
        unsafe {
            assert!(check_shrink(224 * MB, 160 * MB, 8));
            // The smaller region was cached at its new size, and is used now.
            assert!(!check_shrink(224 * MB, 160 * MB, 8));
            // From a region too large for the cache, with a large alignment.
            assert!(check_shrink(320 * MB, 192 * MB, 8 * MB));
        }
    }

    #[test]
    fn realloc_shrink_by_a_lot_keeps_the_region_cached() {
        unsafe { assert!(!check_shrink(112 * MB, 10 * MB, 8)) };
    }

    #[test]
    fn realloc_same_class_is_in_place() {
        let layout = Layout::from_size_align(1_000_000, 8).unwrap();
        unsafe {
            let p = ALLOC.alloc(layout);
            // 1_000_000 and 1_010_000 round to the same class.
            let q = ALLOC.realloc(p, layout, 1_010_000);
            assert_eq!(p, q);
            ALLOC.dealloc(q, Layout::from_size_align(1_010_000, 8).unwrap());
        }
    }
}
