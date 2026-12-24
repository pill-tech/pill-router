//! Freed memory goes back to the system while the process is idle.
//! `scripts/memory-soak.py` measures the same on a whole router.
#![cfg(target_os = "linux")]

// Links the crate, and with it the allocator the router runs on.
use pill_router as _;

use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;

/// Resident memory of this process, in bytes.
fn resident() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<usize>().ok())
        .expect("VmRSS");
    kb * 1024
}

/// Short-lived threads each fill 16 MiB of request-sized buffers and leave
/// one small allocation behind, above them (what a cache entry or a session
/// does). glibc's malloc keeps all of it for as long as those live.
#[test]
fn freed_memory_is_returned_while_idle() {
    let before = resident();
    let threads: Vec<_> = (0..24)
        .map(|_| {
            std::thread::spawn(|| {
                // Freeing a large block makes glibc take later ones from its
                // arenas, as it does in any router that has served a while.
                drop(std::hint::black_box(vec![1u8; 8 * MIB]));
                let buffers: Vec<Vec<u8>> = (0..32).map(|_| vec![1u8; MIB / 2]).collect();
                let kept = Box::new([1u8; 64]);
                let peak = resident();
                drop(std::hint::black_box(buffers));
                (kept, peak)
            })
        })
        .collect();
    let (kept, peaks): (Vec<_>, Vec<_>) = threads.into_iter().map(|t| t.join().unwrap()).unzip();
    let peak = peaks.into_iter().max().unwrap();
    assert!(peak > before + 16 * MIB, "the load never became resident");

    // Nothing below allocates more than the text of a small file.
    let limit = before + 48 * MIB;
    let started = Instant::now();
    let mut now = resident();
    while now > limit && started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_secs(1));
        now = resident();
    }
    assert!(
        now <= limit,
        "{} MiB still resident {} s after the load ({} MiB before it)",
        now / MIB,
        started.elapsed().as_secs(),
        before / MIB
    );
    drop(kept);
}
