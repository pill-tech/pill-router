//! The process's allocator on Linux: jemalloc, with its background threads on.
//!
//! glibc's malloc keeps freed memory in up to eight arenas per CPU, and hands
//! it back only from the top of each arena's heaps: after a burst of large
//! requests an idle router held gigabytes nothing used. jemalloc returns
//! unused pages after about ten seconds, and its background threads do so in
//! a process that has gone idle and no longer calls the allocator.
//!
//! macOS keeps the system allocator. `scripts/memory-soak.py` measures all
//! this against a release build.

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
