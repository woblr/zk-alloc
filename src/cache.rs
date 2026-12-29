//! The large-region cache: the piece that wins on prover workloads.
//!
//! Every allocation at or above [`LARGE_THRESHOLD`] is rounded to a size class
//! and served from, or returned to, a cache of resident mappings. Reusing a
//! mapping that is already faulted in is the whole point — it skips the kernel
//! page-fault-and-zero storm that the default allocator pays each time it
//! re-acquires a freed multi-megabyte buffer for the next proof round.
//!
//! ## Layout
//!
//! Free regions are tracked with an intrusive list: while a region sits in the
//! cache, its first bytes hold a [`FreeNode`]. That means the cache needs no
//! heap of its own — important, because this code runs *as* the global
//! allocator and cannot call back into itself for bookkeeping.
//!
//! The lists are split across [`num_shards`] shards, picked per thread, so
//! concurrent provers rarely contend. Regions are fungible: a foreign free just
//! lands in the freeing thread's shard, and a thread whose own shard is empty
//! takes a region from another shard before it asks the kernel for a new one.
//!
//! ## Eviction
//!
//! A full cache turns freed regions away, which is right while everything in it
//! is still being used: evicting would only trade one useful region for another.
//! But when a program moves on to other sizes, the old ones must not occupy the
//! cache for good. Each time a region is turned away the clock [`TURNED_AWAY`]
//! ticks, and size classes a shard has not been given for [`STALE_AFTER`] ticks are
//! evicted to make room.
//!
//! ## Classification
//!
//! `dealloc` is handed the original `Layout`, so the size class is recomputed
//! from `layout.size()` exactly as on `alloc` — no per-allocation header and no
//! global address table. A request below [`LARGE_THRESHOLD`] never reaches this
//! module; it goes to the system allocator.

use std::cell::{Cell, UnsafeCell};
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, TryLockError};

use crate::config::{
    cache_ceiling, num_shards, page_size, worth_caching, HUGE_PAGE, MAX_CLASSES, MAX_SHARDS,
};
use crate::size_class::{class_of, region_align};
use crate::stats::STATS;
use crate::sys;

/// Stored at the base of a region while it is cached. The region is free
/// memory we own, so it is sound to scribble this in and read it back on pop.
#[repr(C)]
struct FreeNode {
    next: *mut FreeNode,
    total: usize,
    /// Whether the kernel may reclaim the region, see [`Shard::soften`].
    softened: bool,
}

/// The cached regions of one size class in one shard.
#[derive(Clone, Copy)]
struct FreeList {
    head: *mut FreeNode,
    /// When a region was last added, by the [`TURNED_AWAY`] clock. Taking one is
    /// not recorded: a region in use comes back, and is recorded then.
    last_used: usize,
}

struct ShardCache {
    lists: [FreeList; MAX_CLASSES],
    /// Bytes on this shard's lists.
    bytes: usize,
    /// This shard's share of the cache ceiling, already counted in [`RESERVED`].
    /// Always at least `bytes`; the excess is slack, so a shard that frees and
    /// reuses small regions does not touch the global counter every time.
    reserved: usize,
    /// Allocations served from this shard.
    hits: u64,
}

/// Sum of every shard's `reserved`. Never stays above the cache ceiling,
/// except that a region being freed while the ceiling is lowered may slip in.
static RESERVED: AtomicUsize = AtomicUsize::new(0);

/// How often the full cache has turned a region away. Every cached free reads
/// this, so it gets a cache line that is not written otherwise.
#[repr(align(128))]
struct Clock(AtomicUsize);
static TURNED_AWAY: Clock = Clock(AtomicUsize::new(0));

/// How many regions must be turned away before an unused class counts as stale.
/// Long enough that a prover comes back to the sizes it still uses.
const STALE_AFTER: usize = 32;

impl ShardCache {
    /// Unlink a region of class `index` aligned to `align` and return it with its
    /// size, or null and 0. Gives back all of the shard's reservation beyond `slack`
    /// unused bytes.
    fn detach(&mut self, index: usize, align: usize, slack: usize) -> (*mut u8, usize) {
        let region = unlink(&mut self.lists[index].head, align);
        if region.is_null() {
            return (ptr::null_mut(), 0);
        }
        // SAFETY: a region we cached, which starts with a FreeNode.
        let total = unsafe { (*region).total };
        self.bytes -= total;
        let excess = (self.reserved - self.bytes).saturating_sub(slack);
        if excess > 0 {
            self.reserved -= excess;
            RESERVED.fetch_sub(excess, Relaxed);
        }
        (region as *mut u8, total)
    }
}

/// How many regions [`unlink`] looks at. Only alignments beyond [`region_align`]
/// ever need more than one. When the search fails, the new region that is mapped
/// goes to the head of a list once freed, where the next search finds it.
const MAX_SEARCH: usize = 16;

/// Take the first region aligned to `align` off a list. Null if there is none
/// among the first [`MAX_SEARCH`].
#[inline]
fn unlink(head: &mut *mut FreeNode, align: usize) -> *mut FreeNode {
    let mut link: *mut *mut FreeNode = head;
    for _ in 0..MAX_SEARCH {
        // SAFETY: `link` is the head or the `next` of a cached region. The lock on
        // the list, which the caller holds, covers both.
        unsafe {
            let node = *link;
            if node.is_null() {
                break;
            }
            if node as usize & (align - 1) == 0 {
                *link = (*node).next;
                return node;
            }
            link = ptr::addr_of_mut!((*node).next);
        }
    }
    ptr::null_mut()
}

// The raw pointers only ever name regions this allocator owns, and every access
// goes through the shard mutex, so sharing across threads is sound.
unsafe impl Send for ShardCache {}

/// Aligned so that no two shards share a cache line (128 covers the adjacent-line
/// prefetcher).
#[repr(align(128))]
struct Shard {
    cache: Mutex<ShardCache>,
    filled: Filled,
}

/// Bit `i` is set while the shard has regions of class `i`. Changed with the shard
/// locked, but read without, so other threads can pass over a shard that has
/// nothing for them. On cache lines of its own to keep them off the lock's.
#[repr(align(128))]
struct Filled(AtomicU64);
const _: () = assert!(MAX_CLASSES <= u64::BITS as usize);

impl Shard {
    const fn new() -> Self {
        Shard {
            cache: Mutex::new(ShardCache {
                lists: [FreeList {
                    head: ptr::null_mut(),
                    last_used: 0,
                }; MAX_CLASSES],
                bytes: 0,
                reserved: 0,
                hits: 0,
            }),
            filled: Filled(AtomicU64::new(0)),
        }
    }

    /// Update `filled` after the list of class `index` changed. Only writes when a
    /// list becomes empty or stops being empty.
    #[inline]
    fn note_filled(&self, cache: &ShardCache, index: usize) {
        let before = self.filled.0.load(Relaxed);
        let bit = 1u64 << index;
        let after = if cache.lists[index].head.is_null() {
            before & !bit
        } else {
            before | bit
        };
        if after != before {
            // Not a read-modify-write: the lock keeps other writers out.
            self.filled.0.store(after, Relaxed);
        }
    }

    fn pop(&self, index: usize, align: usize) -> *mut u8 {
        let slack = max_slack();
        self.take(lock(&self.cache), index, align, slack)
    }

    /// [`pop`](Self::pop) for a thread that does not own this shard: gives up
    /// instead of waiting when the shard is busy.
    fn steal(&self, index: usize, align: usize) -> *mut u8 {
        if self.filled.0.load(Relaxed) & (1 << index) == 0 {
            return ptr::null_mut();
        }
        let slack = max_slack();
        match self.cache.try_lock() {
            Ok(cache) => self.take(cache, index, align, slack),
            Err(TryLockError::Poisoned(p)) => self.take(p.into_inner(), index, align, slack),
            Err(TryLockError::WouldBlock) => ptr::null_mut(),
        }
    }

    /// `slack` is passed in because working it out can allocate, which must not
    /// happen with a shard locked.
    fn take(
        &self,
        mut cache: MutexGuard<'_, ShardCache>,
        index: usize,
        align: usize,
        slack: usize,
    ) -> *mut u8 {
        let (region, _) = cache.detach(index, align, slack);
        if !region.is_null() {
            cache.hits += 1;
            self.note_filled(&cache, index);
        }
        region
    }

    /// Unmap one region of a stale class. Returns its size, or 0 if the shard
    /// has none or is busy.
    fn evict_stale(&self, now: usize) -> usize {
        if self.filled.0.load(Relaxed) == 0 {
            return 0;
        }
        let mut cache = match self.cache.try_lock() {
            Ok(cache) => cache,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return 0,
        };
        let stale = cache.lists.iter().position(|list| {
            !list.head.is_null() && now.saturating_sub(list.last_used) >= STALE_AFTER
        });
        let Some(index) = stale else { return 0 };
        let (region, total) = cache.detach(index, 1, 0);
        self.note_filled(&cache, index);
        drop(cache);
        retire(region, total);
        total
    }

    /// Give up unused reservation, then unmap regions, least recently used classes
    /// first, until all shards together are within `ceiling`.
    fn trim(&self, ceiling: usize) {
        let mut cache = lock(&self.cache);
        let slack = cache.reserved - cache.bytes;
        cache.reserved -= slack;
        RESERVED.fetch_sub(slack, Relaxed);
        while RESERVED.load(Relaxed) > ceiling {
            let oldest = (0..MAX_CLASSES)
                .filter(|&i| !cache.lists[i].head.is_null())
                .min_by_key(|&i| cache.lists[i].last_used);
            let Some(index) = oldest else { return };
            let (region, total) = cache.detach(index, 1, 0);
            self.note_filled(&cache, index);
            retire(region, total);
        }
    }

    /// Cache a region. Returns false, leaving the region with the caller, if
    /// that would push the cache past its ceiling.
    #[must_use]
    fn push(&self, index: usize, region: *mut u8, total: usize) -> bool {
        let node = region as *mut FreeNode;
        let ceiling = cache_ceiling(); // Can allocate, so before locking.
        let mut cache = lock(&self.cache);
        let needed = (cache.bytes + total).saturating_sub(cache.reserved);
        if needed > 0 {
            let before = RESERVED.fetch_add(needed, Relaxed);
            if before.saturating_add(needed) > ceiling {
                RESERVED.fetch_sub(needed, Relaxed);
                return false;
            }
            cache.reserved += needed;
        }
        cache.bytes += total;
        // SAFETY: `region` is ours and at least `total` (>= a FreeNode) bytes.
        unsafe {
            node.write(FreeNode {
                next: cache.lists[index].head,
                total,
                softened: false,
            });
        }
        cache.lists[index].head = node;
        cache.lists[index].last_used = TURNED_AWAY.0.load(Relaxed);
        self.note_filled(&cache, index);
        true
    }

    /// Advise the cached regions of at least `min` bytes as `MADV_FREE`: they stay
    /// in the cache (warm), but the kernel may reclaim their physical pages under
    /// pressure. If a region is reused before that happens, the first write cancels
    /// the advice and no re-fault occurs.
    ///
    /// Each region is advised once per stay in the cache. Regions are added and
    /// taken at the head of a list, so those not advised yet come first.
    fn soften(cache: &mut ShardCache, min: usize) {
        for list in cache.lists.iter() {
            let mut node = list.head;
            while !node.is_null() {
                // SAFETY: a cached region, which starts with a FreeNode. The shard
                // is locked, so nothing else refers to it.
                let region = unsafe { &mut *node };
                if region.softened || region.total < min {
                    break; // All regions of a list have the same size.
                }
                // Leave the first page alone so that the FreeNode is never
                // reclaimed: a zeroed `next` would silently cut off the list. For
                // big regions leave the whole first huge page, to not split it.
                let skip = if region.total >= 4 * HUGE_PAGE {
                    HUGE_PAGE
                } else {
                    page_size()
                };
                if region.total > skip {
                    let data = (node as *mut u8).wrapping_add(skip);
                    sys::advise_free(data, region.total - skip);
                }
                region.softened = true;
                node = region.next;
            }
        }
    }

    /// Unmap everything held in this shard, returning bytes released.
    fn drain(&self) -> usize {
        let mut cache = lock(&self.cache);
        let mut freed = 0usize;
        for list in cache.lists.iter_mut() {
            // Null the slot before walking the list so that a panic inside
            // `unmap` leaves the shard in a consistent empty state rather than
            // holding a dangling pointer to already-freed memory.
            let mut node = std::mem::replace(&mut list.head, ptr::null_mut());
            while !node.is_null() {
                // SAFETY: cached region; read its size and link before unmapping.
                let (next, total) = unsafe { ((*node).next, (*node).total) };
                retire(node as *mut u8, total);
                freed += total;
                node = next;
            }
        }
        self.filled.0.store(0, Relaxed);
        RESERVED.fetch_sub(cache.reserved, Relaxed);
        cache.reserved = 0;
        cache.bytes = 0;
        freed
    }
}

/// How much unused ceiling a shard may hold on to. Small enough that all shards
/// together can never withhold more than an eighth of the ceiling.
#[inline]
fn max_slack() -> usize {
    const MAX: usize = 1024 * 1024;
    (cache_ceiling() / (8 * num_shards())).min(MAX)
}

static SHARDS: [Shard; MAX_SHARDS] = [const { Shard::new() }; MAX_SHARDS];

/// Ignore mutex poisoning: a panic while holding a shard lock must not wedge the
/// global allocator, and the cache invariants survive an unwind.
#[inline]
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Regions the kernel refused to unmap, by size class. They hold no memory apart
/// from the page with the [`FreeNode`], so they do not count towards the ceiling,
/// but their address space can still be used.
struct Spares([*mut FreeNode; MAX_CLASSES]);
// SAFETY: as for `ShardCache`.
unsafe impl Send for Spares {}

/// May be locked with a shard locked, not the other way around.
static SPARES: Mutex<Spares> = Mutex::new(Spares([ptr::null_mut(); MAX_CLASSES]));
/// How many there are. Practically always 0, which saves taking the lock.
static SPARE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Give a region back to the kernel, or keep it as a spare if it is refused.
fn retire(region: *mut u8, total: usize) {
    if sys::unmap(region, total) {
        STATS.unmapped.fetch_add(1, Relaxed);
    } else if class_of(total).index < MAX_CLASSES {
        add_spare(region as *mut FreeNode, total);
    }
    // Larger regions are not reused, and only their address space is lost.
}

#[cold]
fn add_spare(node: *mut FreeNode, total: usize) {
    let mut spares = lock(&SPARES);
    let head = &mut spares.0[class_of(total).index];
    // SAFETY: the region is still mapped and ours.
    unsafe {
        node.write(FreeNode {
            next: *head,
            total,
            softened: false,
        })
    };
    *head = node;
    SPARE_COUNT.fetch_add(1, Relaxed);
}

fn take_spare(index: usize, align: usize) -> *mut u8 {
    if SPARE_COUNT.load(Relaxed) == 0 {
        return ptr::null_mut();
    }
    let mut spares = lock(&SPARES);
    let node = unlink(&mut spares.0[index], align);
    if !node.is_null() {
        SPARE_COUNT.fetch_sub(1, Relaxed);
    }
    node as *mut u8
}

/// Try once more to unmap the spares. The mapping count may have dropped.
fn retire_spares() {
    if SPARE_COUNT.load(Relaxed) == 0 {
        return;
    }
    for index in 0..MAX_CLASSES {
        let mut node = std::mem::replace(&mut lock(&SPARES).0[index], ptr::null_mut());
        while !node.is_null() {
            SPARE_COUNT.fetch_sub(1, Relaxed);
            // SAFETY: taken off the list above, so it is ours alone.
            let (next, total) = unsafe { ((*node).next, (*node).total) };
            retire(node as *mut u8, total);
            node = next;
        }
    }
}

/// Guards held across a `fork`. Slot `i` is only touched by the thread that holds
/// the lock of shard `i`.
struct ForkGuards(UnsafeCell<[Option<MutexGuard<'static, ShardCache>>; MAX_SHARDS]>);
unsafe impl Sync for ForkGuards {}
/// The same for [`SPARES`].
struct SparesGuard(UnsafeCell<Option<MutexGuard<'static, Spares>>>);
unsafe impl Sync for SparesGuard {}
static SPARES_GUARD: SparesGuard = SparesGuard(UnsafeCell::new(None));
static FORK_GUARDS: ForkGuards = ForkGuards(UnsafeCell::new([const { None }; MAX_SHARDS]));

/// Keep the cache usable in a forked child. The child only has the thread that
/// called `fork`, so a shard locked by any other thread at that moment would
/// stay locked there for good. Taking every lock first rules that out.
///
/// Runs when the program is loaded, before it can have threads: installing the
/// handlers on first use would leave a window for a concurrent `fork`.
#[used]
#[link_section = ".init_array"]
static INSTALL_FORK_HANDLERS: extern "C" fn() = install_fork_handlers;

extern "C" fn install_fork_handlers() {
    extern "C" fn lock_all() {
        for (i, shard) in SHARDS.iter().enumerate() {
            let guard = lock(&shard.cache);
            // SAFETY: we hold lock `i`, which gives us slot `i`.
            unsafe {
                FORK_GUARDS
                    .0
                    .get()
                    .cast::<Option<_>>()
                    .add(i)
                    .write(Some(guard))
            };
        }
        let guard = lock(&SPARES);
        // SAFETY: we hold the lock, which gives us its slot.
        unsafe { SPARES_GUARD.0.get().write(Some(guard)) };
    }
    extern "C" fn unlock_all() {
        // SAFETY: this thread took the lock in `lock_all`.
        drop(unsafe { SPARES_GUARD.0.get().replace(None) });
        for i in 0..MAX_SHARDS {
            // SAFETY: this thread took lock `i` in `lock_all`. The slot is
            // emptied before the guard is dropped and the lock released.
            let slot = unsafe {
                FORK_GUARDS
                    .0
                    .get()
                    .cast::<Option<MutexGuard<ShardCache>>>()
                    .add(i)
            };
            drop(unsafe { slot.replace(None) });
        }
    }
    // Failure (out of memory) leaves things as they would be without handlers.
    unsafe { libc::pthread_atfork(Some(lock_all), Some(unlock_all), Some(unlock_all)) };
}

/// This thread's shard index. Threads are numbered round-robin on first use, so
/// they spread evenly. (A thread-local's *address* does not work as an id: thread
/// stacks are mapped at a fixed stride, so its low bits match in every thread.)
///
/// The thread-local is const-initialized and has no destructor, so reading it
/// never allocates and stays valid during thread teardown.
#[inline]
fn shard_index() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static ID: Cell<usize> = const { Cell::new(usize::MAX) });
    let id = ID.with(|id| {
        if id.get() == usize::MAX {
            id.set(NEXT.fetch_add(1, Relaxed) % MAX_SHARDS);
        }
        id.get()
    });
    id & (num_shards() - 1)
}

/// Take a cached region of class `index` aligned to `align`: from this thread's
/// shard if it has one, otherwise from any other shard that is not busy. Null if
/// none is found.
fn take_cached(index: usize, align: usize) -> *mut u8 {
    let own = shard_index();
    let region = SHARDS[own].pop(index, align);
    if !region.is_null() {
        return region;
    }
    let n = num_shards();
    (1..n)
        .map(|i| SHARDS[(own + i) & (n - 1)].steal(index, align))
        .find(|r| !r.is_null())
        .unwrap_or(ptr::null_mut())
}

/// Evict stale regions until at least `wanted` bytes are free, looking in this
/// thread's shard first. Returns false if there were not enough.
#[cold]
fn make_room(wanted: usize) -> bool {
    let now = TURNED_AWAY.0.fetch_add(1, Relaxed) + 1;
    let (own, n) = (shard_index(), num_shards());
    let mut freed = 0;
    for i in 0..n {
        let shard = &SHARDS[(own + i) & (n - 1)];
        while freed < wanted {
            match shard.evict_stale(now) {
                0 => break,
                total => freed += total,
            }
        }
    }
    freed >= wanted
}

/// Serve a large request (`size >= LARGE_THRESHOLD`), reusing a cached region
/// when one of the right class is available. Returns null on OOM.
pub fn alloc(size: usize, align: usize) -> *mut u8 {
    acquire(size, align).0
}

/// Like [`alloc`] but zero-initialized. A freshly mapped region is already zero
/// (the kernel zero-fills anonymous pages on fault), so nothing is done for it.
///
/// A reused region still holds its previous tenant's bytes and is overwritten.
///
/// Dropping its pages with `MADV_DONTNEED` instead would make a buffer that is
/// barely touched cheaper, but real provers fill the buffers they ask for. In
/// Plonky3 the faults that follow cost more kernel time than the write, and far
/// more when the kernel cannot supply huge pages.
pub fn alloc_zeroed(size: usize, align: usize) -> *mut u8 {
    let (ptr, reused) = acquire(size, align);
    if !ptr.is_null() && reused {
        // SAFETY: the region is ours and spans at least `size` bytes.
        unsafe { ptr::write_bytes(ptr, 0, size) };
    }
    ptr
}

/// Returns the region and whether it came from the cache (and so may be dirty).
fn acquire(size: usize, align: usize) -> (*mut u8, bool) {
    let class = class_of(size);

    // Whether one this large would be cached now does not matter: the ceiling may
    // have been higher before.
    if class.index < MAX_CLASSES {
        let mut region = take_cached(class.index, align);
        if region.is_null() {
            region = take_spare(class.index, align);
        }
        if !region.is_null() {
            return (region, true);
        }
    }

    let align = align.max(region_align(class.total));
    (map_fresh(class.total, align), false)
}

/// Grow a large allocation into a bigger size class. Returns null if it could
/// not, in which case the old allocation is untouched.
///
/// If a warm region of the new class is cached, copying into it is cheapest.
/// Otherwise the old pages are moved into a new mapping with `mremap`: nothing
/// is copied, and only the added tail has to be faulted in.
///
/// # Safety
/// `ptr` must be a live allocation from this module of `old_size` bytes and
/// alignment `align`, and `new_size` must be larger.
pub unsafe fn grow(ptr: *mut u8, old_size: usize, new_size: usize, align: usize) -> *mut u8 {
    let old = class_of(old_size);
    let (new_ptr, reused) = acquire(new_size, align);
    if new_ptr.is_null() {
        return new_ptr;
    }

    // Below a huge page, the page-table work costs as much as the copy.
    if !reused && old.total >= HUGE_PAGE {
        let new = class_of(new_size);
        if sys::move_into(ptr, old.total, new_ptr, new.total) {
            STATS.unmapped.fetch_add(1, Relaxed);
            return new_ptr;
        }
        // A failed move may or may not have removed the target mapping, so it
        // can be neither used nor unmapped. Abandon it (at worst this leaks
        // untouched address space) and let the caller copy.
        return ptr::null_mut();
    }

    ptr::copy_nonoverlapping(ptr, new_ptr, old_size);
    dealloc(ptr, old_size);
    new_ptr
}

/// Shrink a large allocation into a smaller size class of the large path.
/// Returns null if it could not, in which case the allocation is untouched.
///
/// Like in [`grow`], a warm region of the new class is preferred. Otherwise, if
/// most of the region is kept, the tail is unmapped and the rest stays where it
/// is, so nothing is copied or faulted in. That costs the cache a warm region of
/// the old class, so when less is kept, copying is the better trade.
///
/// # Safety
/// `ptr` must be a live allocation from this module of `old_size` bytes and
/// alignment `align`, and `new_size` must be of a smaller class.
pub unsafe fn shrink(ptr: *mut u8, old_size: usize, new_size: usize, align: usize) -> *mut u8 {
    let (old, new) = (class_of(old_size), class_of(new_size));
    let trim = || sys::trim(ptr, old.total, new.total);

    let mut target = ptr::null_mut();
    if new.index < MAX_CLASSES {
        target = take_cached(new.index, align);
    }
    if target.is_null() {
        if new.total > old.total / 2 && trim() {
            return ptr;
        }
        target = map_fresh(new.total, align.max(region_align(new.total)));
    }
    if target.is_null() {
        // Out of memory, but giving some back should still work.
        return if trim() { ptr } else { target };
    }
    ptr::copy_nonoverlapping(ptr, target, new_size);
    dealloc(ptr, old_size);
    target
}

/// Return a large region. Caches it for reuse unless that would push the cache
/// past its byte ceiling and nothing stale can make room, in which case the
/// pages go back to the kernel.
pub fn dealloc(ptr: *mut u8, size: usize) {
    let class = class_of(size);

    if class.index < MAX_CLASSES && worth_caching(class.total) {
        let shard = &SHARDS[shard_index()];
        if shard.push(class.index, ptr, class.total)
            || (class.total <= cache_ceiling()
                && make_room(class.total)
                && shard.push(class.index, ptr, class.total))
        {
            return;
        }
    }
    retire(ptr, class.total);
}

/// Cached regions below this size are not worth a system call to
/// [`offer_to_kernel`].
const OFFER_MIN: usize = 256 * 1024;

/// Let the kernel reclaim what is in the cache if it runs short of memory, rather
/// than kill the process. Skips busy shards.
///
/// Called when `len` bytes are about to be mapped, because that is when the process
/// grows. A prover that has warmed up maps nothing new, and so pays nothing for
/// this. For others it is done once per sixteenth of the ceiling mapped, to keep the
/// cost small next to that of the new memory.
fn offer_to_kernel(len: usize) {
    static MAPPED: AtomicUsize = AtomicUsize::new(0);
    let mapped = MAPPED.fetch_add(len, Relaxed).saturating_add(len);
    if mapped < cache_ceiling() / 16 {
        return;
    }
    MAPPED.store(0, Relaxed);
    for shard in SHARDS.iter().take(num_shards()) {
        if shard.filled.0.load(Relaxed) == 0 {
            continue;
        }
        match shard.cache.try_lock() {
            Ok(mut cache) => Shard::soften(&mut cache, OFFER_MIN),
            Err(TryLockError::Poisoned(p)) => Shard::soften(&mut p.into_inner(), OFFER_MIN),
            Err(TryLockError::WouldBlock) => {}
        }
    }
}

/// [`sys::map`], but first offer the cache to the kernel, and if it still refuses,
/// give the whole cache back and try again. Must not be called with a shard locked.
pub fn map(len: usize, align: usize) -> *mut u8 {
    offer_to_kernel(len);
    let p = sys::map(len, align);
    if p.is_null() && release_all() > 0 {
        return sys::map(len, align);
    }
    p
}

#[inline]
fn map_fresh(total: usize, align: usize) -> *mut u8 {
    let p = map(total, align);
    if !p.is_null() {
        STATS.misses.fetch_add(1, Relaxed);
        STATS.mapped.fetch_add(1, Relaxed);
    }
    p
}

/// Drop every cached region, returning the address space to the kernel.
///
/// Useful between unrelated jobs in a long-lived process: it trades the warm
/// cache for a lower resident footprint. Live allocations are untouched.
pub fn release_all() -> usize {
    let freed = SHARDS.iter().take(num_shards()).map(Shard::drain).sum();
    retire_spares();
    freed
}

/// Shrink the cache to its ceiling, after that was lowered.
pub fn enforce_ceiling() {
    let ceiling = cache_ceiling();
    for shard in SHARDS.iter().take(num_shards()) {
        shard.trim(ceiling);
    }
}

/// Advise every cached region reclaimable under memory pressure while keeping
/// it in the cache. Returns bytes softened.
pub fn soften_all() -> usize {
    let soften = |shard: &Shard| {
        let mut cache = lock(&shard.cache);
        Shard::soften(&mut cache, 0);
        cache.bytes
    };
    SHARDS.iter().take(num_shards()).map(soften).sum()
}

/// Total bytes currently parked in the cache.
pub fn cached_bytes() -> usize {
    totals().1
}

/// Cache hits so far and bytes currently cached, summed over the shards. Not a
/// snapshot: a region that moves between shards meanwhile can be counted twice
/// or not at all.
pub fn totals() -> (u64, usize) {
    SHARDS
        .iter()
        .take(num_shards())
        .fold((0, 0), |(hits, bytes), shard| {
            let cache = lock(&shard.cache);
            (hits + cache.hits, bytes + cache.bytes)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With every shard locked: what `filled` says must match the lists.
    #[test]
    fn filled_matches_the_lists() {
        let sizes: Vec<_> = (0..8).map(|i| (64 << 10) << (i % 5)).collect();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..200 {
                        let live: Vec<_> = sizes.iter().map(|&n| (alloc(n, 64), n)).collect();
                        live.into_iter().for_each(|(p, n)| dealloc(p, n));
                    }
                });
            }
            for _ in 0..200 {
                for shard in &SHARDS {
                    let cache = lock(&shard.cache);
                    let filled = shard.filled.0.load(Relaxed);
                    for (i, list) in cache.lists.iter().enumerate() {
                        assert_eq!(filled >> i & 1 == 1, !list.head.is_null(), "class {i}");
                    }
                }
            }
        });
    }

    #[test]
    fn regions_the_kernel_refuses_to_unmap_are_reused() {
        const SIZE: usize = 48 << 20; // No other test uses this class.
        const TOUCHED: usize = 1 << 20;
        let p = alloc(SIZE, 64);
        assert!(!p.is_null());
        // SAFETY: within the region, which stays mapped throughout.
        unsafe { p.add(TOUCHED).write(1) };

        sys::REFUSE_UNMAP.with(|r| r.set(true));
        retire(p, SIZE);
        assert_eq!(SPARE_COUNT.load(Relaxed), 1);
        assert_eq!(unsafe { p.add(TOUCHED).read() }, 0, "memory not released");
        retire_spares();
        assert_eq!(
            SPARE_COUNT.load(Relaxed),
            1,
            "still refused, so still there"
        );

        let q = alloc_zeroed(SIZE, 64);
        assert_eq!(p, q, "address space not reused");
        assert_eq!(SPARE_COUNT.load(Relaxed), 0);
        let start = unsafe { std::slice::from_raw_parts(q, TOUCHED) };
        assert!(start.iter().all(|&b| b == 0), "bookkeeping left behind");

        retire(q, SIZE);
        assert_eq!(SPARE_COUNT.load(Relaxed), 1);
        sys::REFUSE_UNMAP.with(|r| r.set(false));
        let unmapped = STATS.unmapped.load(Relaxed);
        retire_spares();
        assert_eq!(SPARE_COUNT.load(Relaxed), 0);
        assert!(STATS.unmapped.load(Relaxed) > unmapped);
    }

    #[test]
    fn threads_spread_over_shards() {
        // Other tests take thread ids too, so allow for some collisions.
        let n = num_shards();
        let handles: Vec<_> = (0..n).map(|_| std::thread::spawn(shard_index)).collect();
        let used: std::collections::HashSet<_> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(used.len() * 2 >= n, "{} of {n} shards used", used.len());
    }
}
