//! A scoped bump arena for the "allocate a whole proof phase, then throw it all
//! away" pattern.
//!
//! Unlike the global allocator, an [`Arena`] does not reclaim individual frees —
//! it hands out memory by bumping a cursor and reclaims everything at once with
//! [`Arena::reset`], which is O(1). That is exactly right for a witness-
//! generation or commitment phase whose scratch buffers all die together, and
//! it is the fastest allocation a thread can do: one atomic add.
//!
//! The backing region is one huge-page-advised mapping, so the arena's bytes
//! enjoy the same reduced TLB pressure as the large cache.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::cache;
use crate::config::{HUGE_PAGE, PAGE};
use crate::error::MapFailed;
use crate::sys;
use crate::sys::round_up;

/// A fixed-capacity bump allocator backed by a single mapping.
///
/// Allocation is lock-free and safe to share across threads; resetting is not —
/// it invalidates every outstanding pointer and must happen when no thread is
/// allocating from or using the arena.
pub struct Arena {
    base: *mut u8,
    capacity: usize,
    cursor: AtomicUsize,
    /// How far the cursor had got at any reset since the last wipe. Bytes from
    /// there on have never been handed out, or have been wiped.
    unwiped: AtomicUsize,
}

impl Arena {
    /// Reserve an arena of at least `bytes`, rounded up to a huge-page boundary.
    pub fn with_capacity(bytes: usize) -> Result<Self, MapFailed> {
        let capacity = round_up(bytes.max(PAGE), HUGE_PAGE).ok_or(MapFailed { bytes })?;
        let base = cache::map(capacity, HUGE_PAGE);
        if base.is_null() {
            return Err(MapFailed { bytes: capacity });
        }
        Ok(Self {
            base,
            capacity,
            cursor: AtomicUsize::new(0),
            unwiped: AtomicUsize::new(0),
        })
    }

    /// Carve out `size` bytes aligned to `align` (a power of two). Returns null
    /// when the arena is full — there is no fallback, by design.
    #[inline]
    pub fn alloc(&self, size: usize, align: usize) -> *mut u8 {
        if size == 0 || !align.is_power_of_two() {
            return std::ptr::null_mut();
        }
        let base = self.base as usize;
        loop {
            let off = self.cursor.load(Ordering::Relaxed);
            let start = match base.checked_add(off) {
                Some(v) => v,
                None => return std::ptr::null_mut(),
            };
            let aligned = (start + (align - 1)) & !(align - 1);
            let new_off = match (aligned - base).checked_add(size) {
                Some(v) => v,
                None => return std::ptr::null_mut(),
            };
            if new_off > self.capacity {
                return std::ptr::null_mut();
            }
            if self
                .cursor
                .compare_exchange_weak(off, new_off, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return aligned as *mut u8;
            }
        }
    }

    /// Allocate space for `count` values of `T`, aligned for `T`. The memory is
    /// uninitialized; the caller must write before reading.
    #[inline]
    pub fn alloc_array<T>(&self, count: usize) -> *mut T {
        match count.checked_mul(std::mem::size_of::<T>()) {
            Some(bytes) if bytes > 0 => self.alloc(bytes, std::mem::align_of::<T>()) as *mut T,
            _ => std::ptr::null_mut(),
        }
    }

    /// Allocate a slice of `len` copies of `value`. Returns `None` when the arena
    /// is full.
    ///
    /// The slice borrows the arena, so the compiler rejects any use of it after
    /// [`clear`](Self::clear):
    ///
    /// ```compile_fail,E0502
    /// # let mut arena = zk_alloc::Arena::with_capacity(4096).unwrap();
    /// let scratch = arena.alloc_slice(8, 0u64).unwrap();
    /// arena.clear();
    /// scratch[0] = 1;
    /// ```
    #[inline]
    pub fn alloc_slice<T: Copy>(&self, len: usize, value: T) -> Option<&mut [T]> {
        self.alloc_slice_with(len, |_| value)
    }

    /// Allocate a slice of `len` values, the one at index `i` being `init(i)`.
    /// Returns `None`, without calling `init`, when the arena is full.
    ///
    /// `T` has to be `Copy` because the arena never runs destructors.
    // Each call returns memory that no other call does, so the exclusive borrows
    // never overlap.
    #[allow(clippy::mut_from_ref)]
    pub fn alloc_slice_with<T: Copy>(
        &self,
        len: usize,
        mut init: impl FnMut(usize) -> T,
    ) -> Option<&mut [T]> {
        let bytes = len.checked_mul(std::mem::size_of::<T>())?;
        let data = if bytes == 0 {
            // No memory needed: the slice is empty or `T` is zero-sized.
            NonNull::<T>::dangling().as_ptr()
        } else {
            self.alloc(bytes, std::mem::align_of::<T>()) as *mut T
        };
        if data.is_null() {
            return None;
        }
        // SAFETY: `data` is aligned, valid for `len` values and handed out only
        // once. The slice is created after every value is initialized. It cannot
        // outlive the memory: `clear` and dropping the arena need it to be
        // unborrowed, and callers of the unsafe `reset` promise as much.
        unsafe {
            for i in 0..len {
                data.add(i).write(init(i));
            }
            Some(std::slice::from_raw_parts_mut(data, len))
        }
    }

    /// Free every allocation at once. O(1).
    ///
    /// The safe counterpart of [`reset`](Self::reset): exclusive access proves
    /// that no slice is still borrowed. Raw pointers obtained from
    /// [`alloc`](Self::alloc) are invalidated as well.
    #[inline]
    pub fn clear(&mut self) {
        // SAFETY: `&mut self` rules out live slices and concurrent use.
        unsafe { self.reset() }
    }

    /// Like [`clear`](Self::clear), but wipes the memory first, for arenas that
    /// held secret data. This includes what was allocated before earlier calls to
    /// `clear`, which leave the contents in place.
    #[inline]
    pub fn secure_clear(&mut self) {
        // SAFETY: as in `clear`.
        unsafe { self.secure_reset() }
    }

    /// Drop every allocation at once by rewinding the cursor. O(1).
    ///
    /// Takes `&self`, for arenas shared between threads. With exclusive access,
    /// use the safe [`clear`](Self::clear).
    ///
    /// # Safety
    /// Invalidates all pointers handed out since the last reset. No thread may
    /// be allocating from or referencing arena memory during this call.
    #[inline]
    pub unsafe fn reset(&self) {
        self.unwiped.fetch_max(self.used(), Ordering::Relaxed);
        self.cursor.store(0, Ordering::Release);
    }

    /// Like [`reset`](Self::reset) but first wipes everything handed out since the
    /// last wipe, including before earlier resets, with a compiler-resistant zero
    /// — for arenas that held secret data.
    ///
    /// # Safety
    /// Same as [`reset`](Self::reset).
    #[inline]
    pub unsafe fn secure_reset(&self) {
        let used = self.used().max(self.unwiped.load(Ordering::Relaxed));
        if used > 0 {
            sys::secure_zero(self.base, used);
        }
        self.unwiped.store(0, Ordering::Relaxed);
        self.cursor.store(0, Ordering::Release);
    }

    /// Bytes handed out since the last reset.
    #[inline]
    #[must_use]
    pub fn used(&self) -> usize {
        self.cursor.load(Ordering::Relaxed)
    }

    /// Total capacity in bytes.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Bytes still available before the arena is full.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.capacity - self.used()
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        sys::unmap(self.base, self.capacity);
    }
}

// The cursor is atomic and `base`/`capacity` are immutable after construction.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_and_reset() {
        let arena = Arena::with_capacity(4 * 1024 * 1024).unwrap();
        assert!(arena.capacity() >= 4 * 1024 * 1024);

        let a = arena.alloc(1024, 64);
        assert!(!a.is_null());
        assert_eq!(a as usize % 64, 0);
        assert!(arena.used() >= 1024);

        unsafe { arena.reset() };
        assert_eq!(arena.used(), 0);

        let b = arena.alloc(1024, 64);
        assert_eq!(a, b, "reset should hand back the same memory");
    }

    #[test]
    fn exhaustion_returns_null() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        assert!(!arena.alloc(arena.capacity(), 1).is_null());
        assert!(arena.alloc(1, 1).is_null());
    }

    #[test]
    fn secure_clear_wipes_what_earlier_clears_left() {
        let mut arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        let is_wiped = |arena: &Arena| {
            // SAFETY: the mapping spans `capacity` bytes and nothing borrows it.
            let bytes = unsafe { std::slice::from_raw_parts(arena.base, arena.capacity) };
            bytes.iter().all(|&b| b == 0)
        };
        arena.alloc_slice(100_000, 0xAAu8).unwrap();
        arena.clear();
        arena.alloc_slice(200_000, 0xAAu8).unwrap();
        arena.clear();
        arena.alloc_slice(10, 0xAAu8).unwrap();
        assert!(!is_wiped(&arena));
        arena.secure_clear();
        assert_eq!(arena.used(), 0);
        assert!(is_wiped(&arena), "bytes from before the first clear remain");

        // Starts over: the next round is tracked afresh.
        arena.alloc_slice(300_000, 0xAAu8).unwrap();
        arena.secure_clear();
        assert!(is_wiped(&arena));
    }

    #[test]
    fn slices_are_initialized_and_disjoint() {
        let mut arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        for _ in 0..2 {
            let bytes = arena.alloc_slice(3, 0xAAu8).unwrap();
            let squares = arena.alloc_slice_with(1000, |i| (i * i) as u64).unwrap();
            let zeroes = arena.alloc_slice(1000, 0u64).unwrap();
            zeroes.fill(u64::MAX);
            bytes.fill(0xBB);
            assert!((0..1000).all(|i| squares[i] == (i * i) as u64));
            assert_eq!(squares.as_ptr() as usize % std::mem::align_of::<u64>(), 0);
            arena.clear();
            assert_eq!(arena.used(), 0);
        }
    }

    #[test]
    fn slice_that_does_not_fit_is_none() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        let fits = arena.capacity() / 8;
        let unused = |_| -> u64 { panic!("init called without memory") };
        assert!(arena.alloc_slice_with(fits + 1, unused).is_none());
        assert!(arena.alloc_slice_with(usize::MAX, unused).is_none());
        assert!(arena.alloc_slice(fits, 0u64).is_some());
        assert!(arena.alloc_slice(1, 0u64).is_none());
    }

    #[test]
    fn empty_slices_need_no_memory() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        assert_eq!(arena.alloc_slice(0, 0u64).unwrap().len(), 0);
        assert_eq!(arena.alloc_slice(5, ()).unwrap().len(), 5);
        assert_eq!(arena.used(), 0);
    }

    #[test]
    fn threads_get_disjoint_slices() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let arena = &arena;
                s.spawn(move || {
                    let slices: Vec<_> = (0..100)
                        .map(|i| arena.alloc_slice(32, t << 32 | i).unwrap())
                        .collect();
                    for (i, slice) in slices.iter().enumerate() {
                        assert!(slice.iter().all(|&v| v == t << 32 | i as u64));
                    }
                });
            }
        });
    }

    #[test]
    fn secure_clear_wipes() {
        let mut arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        let p = arena.alloc_slice(512, u64::MAX).unwrap().as_ptr();
        arena.secure_clear();
        let q = arena.alloc_array::<u64>(512);
        assert_eq!(p, q.cast_const());
        assert!((0..512).all(|i| unsafe { *q.add(i) } == 0));
    }

    #[test]
    fn oversized_capacity_is_an_error() {
        assert!(Arena::with_capacity(usize::MAX).is_err());
    }

    #[test]
    fn typed_array() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        let p = arena.alloc_array::<u64>(1000);
        assert!(!p.is_null());
        assert_eq!(p as usize % std::mem::align_of::<u64>(), 0);
        unsafe {
            for i in 0..1000 {
                p.add(i).write(i as u64);
            }
            assert_eq!(p.add(999).read(), 999);
        }
    }

    #[test]
    fn secure_reset_zeroes() {
        let arena = Arena::with_capacity(HUGE_PAGE).unwrap();
        let p = arena.alloc(4096, 8);
        unsafe {
            std::ptr::write_bytes(p, 0xCC, 4096);
            arena.secure_reset();
            // After reset the same bytes are handed back, now zeroed.
            let q = arena.alloc(4096, 8);
            assert_eq!(p, q);
            for i in 0..4096 {
                assert_eq!(*q.add(i), 0);
            }
        }
    }
}
