//! The capture clock: `CLOCK_MONOTONIC` in 100 ns ticks.
//!
//! The Windows backend stamps frames with QPC-based "system relative time" in
//! 100 ns ticks, and the audio capture reads the same clock with
//! `qpc_now_ticks()`. On Linux the equivalent is `CLOCK_MONOTONIC`, which is
//! also what `std::time::Instant` uses and what PipeWire stamps buffers with.
//! Keeping the 100 ns unit makes `FramePacer` and the muxer timeline code work
//! unchanged.

use std::time::{Duration, Instant};

use rustix::time::{ClockId, clock_gettime};

/// Ticks per second of the capture clock (100 ns units).
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// Current `CLOCK_MONOTONIC` time in 100 ns ticks (the Linux counterpart of
/// `clipper_audio::windows::qpc_now_ticks`).
pub fn monotonic_now_ticks() -> i64 {
    ticks_from_ns(monotonic_now_ns())
}

pub(super) fn monotonic_now_ns() -> u64 {
    let ts = clock_gettime(ClockId::Monotonic);
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

pub(super) fn ticks_from_ns(ns: u64) -> i64 {
    (ns / 100) as i64
}

/// Converts a capture timestamp to an `Instant` (accurate to the few
/// microseconds between the two clock reads). Timestamps in the future map to
/// now.
pub fn instant_from_ticks(ticks: i64) -> Instant {
    let age = monotonic_now_ticks().saturating_sub(ticks).max(0);
    let age = Duration::from_nanos(age as u64 * 100);
    Instant::now().checked_sub(age).unwrap_or_else(Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_ticks_advance_in_100ns_units() {
        let a = monotonic_now_ticks();
        std::thread::sleep(Duration::from_millis(20));
        let b = monotonic_now_ticks();
        let elapsed_ms = (b - a) / (TICKS_PER_SECOND / 1000);
        assert!((20..200).contains(&elapsed_ms), "{elapsed_ms} ms");
    }

    #[test]
    fn instant_from_ticks_round_trips() {
        let past = monotonic_now_ticks() - 5 * TICKS_PER_SECOND / 10;
        let age = instant_from_ticks(past).elapsed();
        assert!(
            age >= Duration::from_millis(499) && age < Duration::from_millis(700),
            "{age:?}"
        );
        // The future clamps to now.
        let future = instant_from_ticks(monotonic_now_ticks() + 10 * TICKS_PER_SECOND);
        assert!(future.elapsed() < Duration::from_millis(50));
    }
}
