//! Nanoseconds the threads spend blocked, by cause, and in each phase.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

pub static WAITS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
pub const SAVED: usize = 0;
pub const ROWS: usize = 1;
pub const FRAME: usize = 2;
pub const IDLE: usize = 3;
pub const CALLER: usize = 4;
pub const PARSE: usize = 5;
pub const REST: usize = 6;
pub const PUBLISH: usize = 7;
pub const BLOCKED: usize = 8;
pub const RUN: usize = 9;

pub fn timed<T>(which: usize, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let done = f();
    if let Some(w) = WAITS.get(which) {
        w.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
    }
    done
}
