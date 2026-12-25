//! A child forked while other threads use the allocator must be able to use it.
//!
//! In its own test binary so that no other test's threads are running.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use zk_alloc::ZkAlloc;

const ALLOC: ZkAlloc = ZkAlloc::new();

fn churn(layout: Layout) {
    unsafe {
        let p = ALLOC.alloc(layout);
        assert!(!p.is_null());
        ALLOC.dealloc(p, layout);
    }
}

#[test]
fn forked_child_can_allocate() {
    let layout = Layout::from_size_align(64 * 1024, 64).unwrap();
    let done = AtomicBool::new(false);

    let stuck = thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    churn(layout);
                }
            });
        }
        let stuck = (0..300).any(|_| !child_finishes(layout));
        done.store(true, Ordering::Relaxed);
        stuck
    });
    assert!(!stuck, "a forked child deadlocked or crashed");
}

/// Fork a child that visits every shard, and report whether it exits by itself.
fn child_finishes(layout: Layout) -> bool {
    unsafe {
        let pid = libc::fork();
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            churn(layout);
            zk_alloc::release_cache();
            libc::_exit(0);
        }
        let start = Instant::now();
        let mut status = 0;
        while libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 {
            if start.elapsed() > Duration::from_secs(5) {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
                return false;
            }
            thread::sleep(Duration::from_micros(100));
        }
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }
}
