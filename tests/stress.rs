//! Random operations from several threads on a shared set of blocks, checking
//! contents, zeroing and alignment throughout.
//!
//! Reproduce a failure with the seed it prints: `ZK_STRESS_SEED=<seed>`. Run for
//! longer with `ZK_STRESS_OPS=<operations per thread>`.
//!
//! In its own test binary to have a cache small enough to overflow constantly.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::Mutex;
use std::thread;

use zk_alloc::ZkAlloc;

const ALLOC: ZkAlloc = ZkAlloc::new();
const THREADS: u64 = 8;
const MB: usize = 1024 * 1024;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }

    /// From 1 KB to 12 MB, every power of two equally likely.
    fn size(&mut self) -> usize {
        let base = 1024 << self.below(13);
        base + self.below(base / 2)
    }

    /// Mostly small alignments, sometimes beyond a page or a huge page.
    fn align(&mut self) -> usize {
        [8, 8, 8, 64, 64, 4096, 64 * 1024, 2 * MB, 4 * MB][self.below(9)]
    }
}

struct Block {
    ptr: *mut u8,
    layout: Layout,
    tag: u8,
}

// Owned by whoever holds it; the slots hand it over under a mutex.
unsafe impl Send for Block {}

/// The offsets that are written and checked: both ends and one per KB.
fn probes(len: usize) -> impl Iterator<Item = usize> {
    (0..len).step_by(1021).chain([len - 1])
}

impl Block {
    fn new(rng: &mut Rng) -> Block {
        let layout = Layout::from_size_align(rng.size(), rng.align()).unwrap();
        let ptr = if rng.below(2) == 0 {
            let ptr = unsafe { ALLOC.alloc_zeroed(layout) };
            assert!(!ptr.is_null());
            for i in probes(layout.size()) {
                assert_eq!(unsafe { *ptr.add(i) }, 0, "byte {i} of {layout:?} not zero");
            }
            ptr
        } else {
            unsafe { ALLOC.alloc(layout) }
        };
        let mut block = Block {
            ptr,
            layout,
            tag: 0,
        };
        block.fill(rng);
        block
    }

    fn fill(&mut self, rng: &mut Rng) {
        assert!(!self.ptr.is_null());
        assert_eq!(self.ptr as usize % self.layout.align(), 0);
        self.tag = 1 + rng.below(255) as u8;
        for i in probes(self.layout.size()) {
            unsafe { *self.ptr.add(i) = self.tag };
        }
    }

    /// Check the first `len` bytes, except for the end marker of a longer block.
    fn check(&self, len: usize) {
        for i in (0..len).step_by(1021) {
            let found = unsafe { *self.ptr.add(i) };
            assert_eq!(found, self.tag, "byte {i} of {:?}", self.layout);
        }
    }

    fn resize(&mut self, rng: &mut Rng) {
        let old = self.layout;
        let size = rng.size();
        self.ptr = unsafe { ALLOC.realloc(self.ptr, old, size) };
        assert!(!self.ptr.is_null());
        self.layout = Layout::from_size_align(size, old.align()).unwrap();
        self.check(old.size().min(size));
        self.fill(rng);
    }

    fn free(self) {
        self.check(self.layout.size());
        unsafe { ALLOC.dealloc(self.ptr, self.layout) };
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().expect(name))
}

#[test]
fn random_operations_keep_contents() {
    std::env::set_var("ZK_ALLOC_CACHE_BYTES", (32 * MB).to_string());
    let seed = setting("ZK_STRESS_SEED", 0x5EED);
    let ops = setting("ZK_STRESS_OPS", 3000);
    println!("ZK_STRESS_SEED={seed}");

    let slots: Vec<Mutex<Option<Block>>> = (0..48).map(|_| Mutex::new(None)).collect();
    thread::scope(|s| {
        for t in 0..THREADS {
            let slots = &slots;
            s.spawn(move || {
                let mut rng = Rng((seed ^ t.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1);
                for _ in 0..ops {
                    let slot = &slots[rng.below(slots.len())];
                    // Work outside the lock, so that threads really overlap.
                    let block = slot.lock().unwrap().take();
                    let block = match (block, rng.below(100)) {
                        (None, _) => Some(Block::new(&mut rng)),
                        (Some(mut block), 0..=39) => {
                            block.resize(&mut rng);
                            Some(block)
                        }
                        (Some(block), 40..=96) => {
                            block.free();
                            None
                        }
                        (Some(block), 97) => {
                            // Also changes how often the cache is offered to the
                            // kernel while the process grows.
                            zk_alloc::set_cache_ceiling([0, 8, 32, 64][rng.below(4)] * MB);
                            Some(block)
                        }
                        (Some(block), 98) => {
                            zk_alloc::release_cache();
                            Some(block)
                        }
                        (Some(block), _) => {
                            zk_alloc::soften_cache();
                            Some(block)
                        }
                    };
                    let displaced = match block {
                        Some(block) => slot.lock().unwrap().replace(block),
                        None => None,
                    };
                    if let Some(displaced) = displaced {
                        displaced.free();
                    }
                }
            });
        }
    });
    for slot in slots {
        if let Some(block) = slot.into_inner().unwrap() {
            block.free();
        }
    }

    let stats = zk_alloc::stats();
    println!("{stats:?}");
    assert!(stats.cache_hits > 0 && stats.regions_unmapped > 0);
    zk_alloc::release_cache();
    assert_eq!(zk_alloc::cached_bytes(), 0);
    // The whole ceiling must be usable again, whatever it was in between.
    zk_alloc::set_cache_ceiling(32 * MB);
    let layout = Layout::from_size_align(MB, 64).unwrap();
    let live: Vec<_> = (0..40).map(|_| unsafe { ALLOC.alloc(layout) }).collect();
    for p in live {
        assert!(!p.is_null());
        unsafe { ALLOC.dealloc(p, layout) };
    }
    assert_eq!(
        zk_alloc::cached_bytes(),
        32 * MB,
        "part of the ceiling lost"
    );
    zk_alloc::release_cache();
    let stats = zk_alloc::stats();
    assert_eq!(
        stats.regions_mapped, stats.regions_unmapped,
        "regions leaked"
    );
}
