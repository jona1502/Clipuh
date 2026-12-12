//! The timebase of the Linux engine and the timestamps of its packets.
//!
//! Packet times are `CLOCK_MONOTONIC` in 100 ns ticks (the unit the Windows
//! engine reports QPC in, so `timeline` and `mixer` need no change). It is the
//! clock PipeWire stamps its graph cycles with and the one screen-cast video
//! frames carry, so audio and video share one origin.

use rustix::time::{ClockId, clock_gettime};

use crate::timeline::frames_to_ticks;

const NANOS_PER_TICK: i64 = 100;

/// `CLOCK_MONOTONIC` now, in 100 ns ticks.
pub fn monotonic_now_ticks() -> i64 {
    let now = clock_gettime(ClockId::Monotonic);
    now.tv_sec * 10_000_000 + now.tv_nsec / NANOS_PER_TICK
}

/// The Windows engine's name for [`monotonic_now_ticks`]; the recorder calls
/// it for the shared timeline origin.
pub fn qpc_now_ticks() -> i64 {
    monotonic_now_ticks()
}

/// Nanoseconds to 100 ns ticks.
pub fn ns_to_ticks(ns: i64) -> i64 {
    ns / NANOS_PER_TICK
}

/// A packet whose measured time is further than this from where the previous
/// packet ended starts a new run (an xrun, or audio after an idle stretch).
const REANCHOR_TICKS: i64 = 200_000; // 20 ms

/// Largest correction of one packet's timestamp towards its measured time.
const MAX_SLEW_TICKS: i64 = 500; // 50 us

/// Turns the measured start time of each packet into the timestamp it is
/// delivered with.
///
/// PipeWire hands over contiguous samples, but the cycle times it measures
/// jitter (a few hundred microseconds). The mixer places a packet by its
/// timestamp only when that differs from the end of the previous packet by
/// more than 2 ms, so raw measurements would be harmless on a quiet machine
/// and a pop per hiccup on a busy one. Instead a run of packets is chained
/// (each starts where the previous ended) and only slowly steered towards the
/// measurements, which is how clock drift against `CLOCK_MONOTONIC` shows up
/// at the mixer: as a smooth offset that crosses its 2 ms tolerance rarely.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StampChain {
    next: Option<i64>,
}

impl StampChain {
    /// `measured`: ticks at which the first sample of the packet was
    /// captured. Returns the timestamp to deliver and whether the packet
    /// starts a new run (`discontinuity`).
    pub fn stamp(&mut self, measured: i64, frames: u32) -> (i64, bool) {
        let (stamp, discontinuity) = match self.next {
            None => (measured, false),
            Some(next) => {
                let diff = measured - next;
                if diff.abs() > REANCHOR_TICKS {
                    (measured, true)
                } else {
                    (
                        next + (diff / 8).clamp(-MAX_SLEW_TICKS, MAX_SLEW_TICKS),
                        false,
                    )
                }
            }
        };
        self.next = Some(stamp.saturating_add(frames_to_ticks(i64::from(frames))));
        (stamp, discontinuity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: u32 = 1024; // 21.33 ms

    #[test]
    fn the_clock_is_monotonic_and_in_ticks() {
        let a = monotonic_now_ticks();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = monotonic_now_ticks();
        let elapsed = b - a;
        assert!((150_000..2_000_000).contains(&elapsed), "{elapsed}");
        assert!(qpc_now_ticks() >= b);
        assert_eq!(ns_to_ticks(1_000_000), 10_000);
    }

    #[test]
    fn jitter_is_smoothed_into_a_chain() {
        let mut chain = StampChain::default();
        let step = frames_to_ticks(i64::from(PACKET));
        let (first, d) = chain.stamp(1_000_000, PACKET);
        assert_eq!((first, d), (1_000_000, false));
        // Measured times wobble by +-0.4 ms; the chain moves by at most the
        // slew per packet and never flags a discontinuity.
        let mut previous = first;
        for (i, wobble) in [4_000, -4_000, 3_000, -2_000, 4_000]
            .into_iter()
            .enumerate()
        {
            let measured = 1_000_000 + step * (i as i64 + 1) + wobble;
            let (stamp, disc) = chain.stamp(measured, PACKET);
            assert!(!disc);
            let advance = stamp - previous;
            assert!(
                (advance - step).abs() <= MAX_SLEW_TICKS,
                "advance {advance} vs {step}"
            );
            previous = stamp;
        }
    }

    #[test]
    fn a_steady_drift_is_followed() {
        let mut chain = StampChain::default();
        let step = frames_to_ticks(i64::from(PACKET));
        chain.stamp(0, PACKET);
        // The device clock runs 100 ppm slow against the monotonic clock:
        // each packet is measured 2 ticks later than its chain position.
        let mut stamp = 0;
        for i in 1..=2000i64 {
            let measured = i * (step + 2);
            stamp = chain.stamp(measured, PACKET).0;
        }
        let measured = 2000 * (step + 2);
        assert!((measured - stamp).abs() < 100, "{}", measured - stamp);
    }

    #[test]
    fn a_gap_starts_a_new_run() {
        let mut chain = StampChain::default();
        chain.stamp(0, PACKET);
        // The stream was idle for 5 s.
        let (stamp, disc) = chain.stamp(50_000_000, PACKET);
        assert_eq!((stamp, disc), (50_000_000, true));
    }
}
