//! Tunable parameters and lazily-resolved runtime values.
//!
//! The compile-time constants describe the shape of the large-region cache;
//! the runtime values (shard count, cache ceiling) depend on the machine and
//! are resolved on first use without touching the heap.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// A value computed on first use. Racing threads may each compute it, which is
/// harmless as they get the same answer. Unlike with a `OnceLock`, no thread ever
/// waits for another, so a `fork` in the middle cannot leave the child waiting
/// for a thread it does not have.
struct Lazy(AtomicUsize);

impl Lazy {
    const UNSET: usize = usize::MAX;

    const fn new() -> Self {
        Lazy(AtomicUsize::new(Self::UNSET))
    }

    /// `compute` returns `None` if the value cannot be determined right now; it is
    /// then 0 for this call only.
    #[inline]
    fn get(&self, compute: impl FnOnce() -> Option<usize>) -> usize {
        match self.0.load(Relaxed) {
            Self::UNSET => {
                let Some(value) = compute() else { return 0 };
                let value = value.min(Self::UNSET - 1);
                self.0.store(value, Relaxed);
                value
            }
            value => value,
        }
    }
}

/// Smallest page size Linux uses on the targets we support, and the alignment
/// every mapping is guaranteed to have. Code that must land exactly on a page
/// boundary (guard pages, `madvise` ranges) needs [`page_size`] instead.
pub const PAGE: usize = 4096;

/// The kernel's actual page size: 4 KiB on x86-64, but 16 or 64 KiB on some
/// aarch64 kernels.
pub fn page_size() -> usize {
    static P: Lazy = Lazy::new();
    P.get(|| {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(if page > 0 { page as usize } else { PAGE })
    })
}

/// Transparent-huge-page size (2 MiB). Large regions are aligned to this so the
/// kernel can back them with huge pages after `madvise(MADV_HUGEPAGE)`.
pub const HUGE_PAGE: usize = 2 * 1024 * 1024;

/// Requests of at least this size take the cached large-region path; anything
/// smaller is forwarded to the system allocator. 64 KiB sits below glibc's
/// mmap threshold, so the medium FFT/MSM buffers that the libc allocator would
/// otherwise bounce off `mmap`/`munmap` land in our resident cache instead.
pub const LARGE_THRESHOLD: usize = 64 * 1024;

/// Regions larger than this are mapped and unmapped on demand rather than
/// retained — holding multi-hundred-MB buffers resident rarely pays off and
/// the address space is better returned.
pub const CACHE_MAX_REGION: usize = 256 * 1024 * 1024;

/// Number of size classes between [`LARGE_THRESHOLD`] and [`CACHE_MAX_REGION`].
/// Four classes per power of two from 2^16 up to 2^28 is 52; rounded up for
/// headroom so the index never escapes the fixed shard arrays.
pub const MAX_CLASSES: usize = 56;

/// Upper bound on cache shards. The real count is the CPU count rounded to a
/// power of two, capped here.
pub const MAX_SHARDS: usize = 64;

/// Environment override for the cache ceiling, in bytes.
pub const CACHE_BYTES_ENV: &str = "ZK_ALLOC_CACHE_BYTES";

/// How many shards to spread the cache across — CPU count rounded up to a power
/// of two so a thread can pick its shard with a single mask.
pub fn num_shards() -> usize {
    static N: Lazy = Lazy::new();
    N.get(|| {
        let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        let cpus = if cpus < 1 { 1 } else { cpus as usize };
        Some(cpus.next_power_of_two().min(MAX_SHARDS))
    })
}

/// Hard cap on the default cache ceiling. Kept deliberately conservative: a real
/// prover allocates many different sizes across phases, and an over-eager cache
/// retains all of them, inflating RSS for no speed benefit on compute-bound
/// proofs.
const DEFAULT_CEILING_CAP: usize = 1024 * 1024 * 1024;

/// Total bytes the large-region cache may hold resident before freed regions
/// are returned to the kernel instead of cached. Defaults to an eighth of the
/// memory available to the process, at most 1 GiB; override with
/// `ZK_ALLOC_CACHE_BYTES`.
///
/// The first call allocates, so it must not be made with a shard locked. Should
/// one of those allocations be large enough to end up here again, it sees a
/// ceiling of 0 and bypasses the cache.
pub fn cache_ceiling() -> usize {
    static C: Lazy = Lazy::new();
    thread_local!(static RESOLVING: Cell<bool> = const { Cell::new(false) });
    C.get(|| {
        if RESOLVING.replace(true) {
            return None;
        }
        let ceiling = resolve_ceiling();
        RESOLVING.set(false);
        Some(ceiling)
    })
}

fn resolve_ceiling() -> usize {
    if let Some(v) = std::env::var_os(CACHE_BYTES_ENV) {
        if let Some(bytes) = v.to_str().and_then(|s| s.trim().parse::<usize>().ok()) {
            return bytes;
        }
    }
    let physical = physical_memory().unwrap_or(DEFAULT_CEILING_CAP * 4);
    let limit = cgroup_limit(|path| std::fs::read_to_string(path).ok());
    (physical.min(limit.unwrap_or(usize::MAX)) / 8).min(DEFAULT_CEILING_CAP)
}

fn physical_memory() -> Option<usize> {
    let pages = usize::try_from(unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) }).ok()?;
    (pages > 0).then(|| pages.saturating_mul(page_size()))
}

/// The memory limit of the control group this process runs in, which is how
/// containers and systemd units are limited. The tightest limit on the way up
/// the hierarchy applies. `None` if there is no limit.
///
/// `read` returns the contents of a file. Reading files allocates, but far less
/// than would lead back into the cache.
fn cgroup_limit(read: impl Fn(&str) -> Option<String>) -> Option<usize> {
    let groups = read("/proc/self/cgroup")?;
    let mut tightest = None;
    for line in groups.lines() {
        // `<id>:<controllers>:<path>`, with no controllers listed for cgroup v2.
        let mut fields = line.splitn(3, ':').skip(1);
        let (Some(controllers), Some(path)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (root, file) = if controllers.is_empty() {
            ("/sys/fs/cgroup", "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
        } else {
            continue;
        };
        // Up to and including the root, where a container sees its own limit.
        let mut group = path.trim_end_matches('/');
        loop {
            // "max" means unlimited and does not parse.
            let limit = read(&format!("{root}{group}/{file}"))
                .and_then(|text| text.trim().parse::<usize>().ok());
            tightest = match (tightest, limit) {
                (Some(a), Some(b)) => Some(std::cmp::min(a, b)),
                (a, b) => a.or(b),
            };
            match group.rfind('/') {
                Some(end) => group = &group[..end],
                None => break,
            }
        }
    }
    tightest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(files: &[(&str, &str)]) -> Option<usize> {
        cgroup_limit(|path| {
            let file = files.iter().find(|(name, _)| *name == path)?;
            Some(file.1.to_string())
        })
    }

    #[test]
    fn cgroup_v2_takes_the_tightest_limit() {
        let files = [
            ("/proc/self/cgroup", "1:net_cls:/\n0::/a/b/c\n"),
            ("/sys/fs/cgroup/a/b/c/memory.max", "max\n"),
            ("/sys/fs/cgroup/a/b/memory.max", "1000\n"),
            ("/sys/fs/cgroup/a/memory.max", "2000\n"),
        ];
        assert_eq!(limit(&files), Some(1000));
    }

    #[test]
    fn cgroup_v2_in_a_container() {
        let files = [
            ("/proc/self/cgroup", "0::/\n"),
            ("/sys/fs/cgroup/memory.max", "4096\n"),
        ];
        assert_eq!(limit(&files), Some(4096));
    }

    #[test]
    fn cgroup_v1_in_a_container() {
        // The path is the one on the host, which the container cannot see.
        let files = [
            (
                "/proc/self/cgroup",
                "5:cpu,cpuacct:/docker/x\n4:memory:/docker/x\n",
            ),
            ("/sys/fs/cgroup/memory/memory.limit_in_bytes", "4096\n"),
        ];
        assert_eq!(limit(&files), Some(4096));
    }

    #[test]
    fn no_cgroup_limit() {
        assert_eq!(limit(&[]), None);
        let files = [
            ("/proc/self/cgroup", "0::/a\n"),
            ("/sys/fs/cgroup/a/memory.max", "max\n"),
        ];
        assert_eq!(limit(&files), None);
    }
}
