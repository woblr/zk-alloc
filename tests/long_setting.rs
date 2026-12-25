//! Reading `ZK_ALLOC_CACHE_BYTES` allocates. If the value is long enough, that
//! allocation goes through the cache being configured.
//!
//! In its own test binary because the setting is read once per process.

use zk_alloc::ZkAlloc;

#[global_allocator]
static GLOBAL: ZkAlloc = ZkAlloc::new();

const SETTING: &str = "ZK_ALLOC_CACHE_BYTES";

#[test]
fn a_long_setting_does_not_hang() {
    if std::env::var_os(SETTING).is_some_and(|v| v.len() > 100_000) {
        // The child: the setting must also have been understood. Copies of the
        // setting itself are cached too.
        drop(vec![1u8; 1 << 20]);
        drop(vec![1u8; 16 << 20]);
        let cached = zk_alloc::cached_bytes();
        assert!((1 << 20..=8 << 20).contains(&cached), "{cached} cached");
        return;
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .env(SETTING, " ".repeat(100_000) + "8388608")
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    panic!("the child hangs");
}
