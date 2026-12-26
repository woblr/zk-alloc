//! Thin wrappers over the Linux virtual-memory syscalls we rely on.
//!
//! Everything here is anonymous private memory. The interesting policy choices
//! live in the callers; this module just makes the syscalls safe to call and
//! reports failure as a null pointer or a `bool` rather than an errno.

use crate::config::{page_size, HUGE_PAGE, PAGE};

/// Map `len` bytes of fresh anonymous memory aligned to `align`.
///
/// `align` must be a power of two. Up to the page size, the kernel's own
/// page-alignment is enough and we map exactly `len`. For larger alignment we
/// over-map, carve out an aligned window, and unmap the slack — the standard
/// trick, since `mmap` only promises page alignment.
///
/// Regions aligned to a huge page are advised `MADV_HUGEPAGE` so the kernel can
/// fault them in as transparent huge pages, cutting TLB pressure on the big
/// FFT/MSM buffers that dominate a prover's footprint.
///
/// Returns a null pointer on failure.
pub fn map(len: usize, align: usize) -> *mut u8 {
    debug_assert!(align.is_power_of_two());
    debug_assert!(len % PAGE == 0);

    if align <= page_size() {
        return raw_map(len);
    }

    // The slack is trimmed at `aligned + len`, which must be a page boundary.
    let len = match round_up(len, page_size()) {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };

    // Over-map by one alignment so an aligned start is guaranteed to fit.
    // Use checked arithmetic: if len + align would wrap, the request is
    // pathologically large and we treat it as OOM.
    let over = match len.checked_add(align) {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    let base = raw_map(over);
    if base.is_null() {
        return std::ptr::null_mut();
    }

    let addr = base as usize;
    let aligned = (addr + align - 1) & !(align - 1);
    let head = aligned - addr;
    if head > 0 {
        unsafe { libc::munmap(base as *mut libc::c_void, head) };
    }
    let tail = over - head - len;
    // SAFETY: aligned + len is within the over-mapped region (head + len + tail == over).
    if tail > 0 {
        unsafe { libc::munmap((aligned + len) as *mut libc::c_void, tail) };
    }

    let p = aligned as *mut u8;
    if align >= HUGE_PAGE {
        advise_hugepage(p, len);
    }
    p
}

/// Move the pages of `old` onto the start of the mapping at `new`, replacing it
/// with one mapping of `new_len` bytes. The bytes past `old_len` read as zero.
/// `old` is gone afterwards.
///
/// Returns false if the kernel refused. `old` is then intact, but whether `new`
/// is still mapped is unspecified.
///
/// # Safety
/// Both ranges must be whole mappings owned by the caller, must not overlap, and
/// `new_len >= old_len`. Nothing may reference `new`.
pub unsafe fn move_into(old: *mut u8, old_len: usize, new: *mut u8, new_len: usize) -> bool {
    let p = libc::mremap(
        old as *mut libc::c_void,
        old_len,
        new_len,
        libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
        new as *mut libc::c_void,
    );
    p != libc::MAP_FAILED
}

/// Unmap a region previously returned by [`map`].
///
/// The kernel can refuse: it merges neighbouring mappings, so this may have to
/// split one, and a process can only have `vm.max_map_count` of them. The region
/// then stays mapped, but its memory is given back, and this returns false.
pub fn unmap(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() {
        return true;
    }
    #[cfg(test)]
    let refused = REFUSE_UNMAP.with(|r| r.get());
    #[cfg(not(test))]
    let refused = false;
    unsafe {
        if !refused && libc::munmap(ptr.cast(), len) == 0 {
            return true;
        }
        libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED);
    }
    false
}

#[cfg(test)]
thread_local! {
    /// Makes [`unmap`] behave as if the kernel refused, on this thread.
    pub static REFUSE_UNMAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Unmap everything in a mapping of `len` bytes past the first `keep`, rounded up
/// to a page. Returns false, with the mapping intact, if the kernel refused.
///
/// # Safety
/// `ptr` must be a whole mapping of `len` bytes owned by the caller, `keep <= len`,
/// and nothing may reference the tail.
pub unsafe fn trim(ptr: *mut u8, len: usize, keep: usize) -> bool {
    match round_up(keep, page_size()) {
        Some(keep) if keep < len => libc::munmap(ptr.add(keep).cast(), len - keep) == 0,
        _ => true,
    }
}

#[inline]
fn raw_map(len: usize) -> *mut u8 {
    // MAP_NORESERVE: don't account swap up front. The cache reserves a lot of
    // address space it may never touch; physical pages arrive on first write.
    // Huge-page backing comes from THP (madvise) in `map`, not MAP_HUGETLB —
    // it needs no reserved pool and can't SIGBUS on fault.
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;

    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            flags,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        std::ptr::null_mut()
    } else {
        p as *mut u8
    }
}

#[inline]
fn advise_hugepage(ptr: *mut u8, len: usize) {
    unsafe {
        libc::madvise(ptr as *mut libc::c_void, len, libc::MADV_HUGEPAGE);
    }
}

/// Hint that a cached region's pages may be reclaimed under memory pressure,
/// without dropping RSS immediately. If the region is reused before the kernel
/// reclaims, the hint is cancelled on the first write and no re-zeroing or
/// re-faulting happens — the "warm" tier between resident and released.
#[inline]
pub fn advise_free(ptr: *mut u8, len: usize) {
    unsafe {
        libc::madvise(ptr as *mut libc::c_void, len, libc::MADV_FREE);
    }
}

/// Leave a range out of core dumps.
#[inline]
pub fn exclude_from_dumps(ptr: *mut u8, len: usize) -> bool {
    unsafe { libc::madvise(ptr as *mut libc::c_void, len, libc::MADV_DONTDUMP) == 0 }
}

/// Lock a range into RAM so sensitive data is never written to swap.
#[inline]
pub fn lock(ptr: *mut u8, len: usize) -> bool {
    unsafe { libc::mlock(ptr as *const libc::c_void, len) == 0 }
}

/// Release a lock taken with [`lock`].
#[inline]
pub fn unlock(ptr: *mut u8, len: usize) -> bool {
    unsafe { libc::munlock(ptr as *const libc::c_void, len) == 0 }
}

/// Make a range inaccessible (a guard page). Any access faults.
#[inline]
pub fn protect_none(ptr: *mut u8, len: usize) -> bool {
    unsafe { libc::mprotect(ptr as *mut libc::c_void, len, libc::PROT_NONE) == 0 }
}

/// Round `value` up to the nearest multiple of `to` (which must be a power of
/// two), or `None` if that does not fit in a `usize`.
#[inline]
pub(crate) fn round_up(value: usize, to: usize) -> Option<usize> {
    Some(value.checked_add(to - 1)? & !(to - 1))
}

/// Overwrite `len` bytes at `ptr` with zero in a way the compiler may not elide.
///
/// `explicit_bzero` exists precisely so dead-store elimination cannot drop the
/// wipe of a buffer that is never read again — the situation when clearing
/// secret witness data before the memory is recycled.
///
/// # Safety
/// `ptr` must be valid for writes of `len` bytes.
#[inline]
pub unsafe fn secure_zero(ptr: *mut u8, len: usize) {
    extern "C" {
        fn explicit_bzero(s: *mut libc::c_void, n: libc::size_t);
    }
    explicit_bzero(ptr as *mut libc::c_void, len);
}
