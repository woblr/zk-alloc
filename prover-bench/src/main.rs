//! Proves the same statement repeatedly and reports time, kernel time, page
//! faults and peak memory, so that allocators can be compared on real provers.
//!
//! ```text
//! cargo run --release --features zk-alloc -- plonky3 18 5
//! ```
//!
//! Arguments: prover (`plonky3` or `groth16`), log2 of the size, rounds.

mod groth16;
mod plonky3;

use std::time::Instant;

#[cfg(feature = "zk-alloc")]
#[global_allocator]
static GLOBAL: zk_alloc::ZkAlloc = zk_alloc::ZkAlloc::new();

#[cfg(all(feature = "jemalloc", not(feature = "zk-alloc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(
    feature = "mimalloc",
    not(feature = "zk-alloc"),
    not(feature = "jemalloc")
))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn allocator() -> &'static str {
    if cfg!(feature = "zk-alloc") {
        "zk-alloc"
    } else if cfg!(feature = "jemalloc") {
        "jemalloc"
    } else if cfg!(feature = "mimalloc") {
        "mimalloc"
    } else {
        "system"
    }
}

struct Usage {
    kernel_ms: f64,
    faults: i64,
    peak_mb: i64,
}

fn usage() -> Usage {
    // SAFETY: getrusage fills in the zeroed struct.
    let u = unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        u
    };
    Usage {
        kernel_ms: u.ru_stime.tv_sec as f64 * 1e3 + u.ru_stime.tv_usec as f64 / 1e3,
        faults: u.ru_minflt,
        peak_mb: u.ru_maxrss / 1024,
    }
}

/// Run `prove` once to warm up, then `rounds` times measured.
fn measure(name: &str, rounds: usize, mut prove: impl FnMut()) {
    prove();
    let before = usage();
    let mut times: Vec<f64> = (0..rounds)
        .map(|_| {
            let start = Instant::now();
            prove();
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    let after = usage();
    times.sort_by(f64::total_cmp);

    println!(
        "{name:<8} {:<9} best {:>6.0} median {:>6.0} ms | sys {:>5.0} ms/round | faults {:>7}/round | peak {:>5} MB",
        allocator(),
        times[0],
        times[rounds / 2],
        (after.kernel_ms - before.kernel_ms) / rounds as f64,
        (after.faults - before.faults) / rounds as i64,
        after.peak_mb,
    );
    #[cfg(feature = "zk-alloc")]
    println!("{:?}", zk_alloc::stats());
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match args.as_slice() {
        [prover, log_size, rounds] => log_size
            .parse::<usize>()
            .ok()
            .zip(rounds.parse::<usize>().ok().filter(|&n| n > 0))
            .map(|(log_size, rounds)| (prover.as_str(), log_size, rounds)),
        _ => None,
    };
    match parsed {
        Some(("plonky3", log_size, rounds)) => plonky3::run(log_size, rounds),
        Some(("groth16", log_size, rounds)) => groth16::run(log_size, rounds),
        _ => {
            eprintln!("usage: prover-bench <plonky3|groth16> <log2 size> <rounds>");
            std::process::exit(2);
        }
    }
}
