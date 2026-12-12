//! Latest levels of a track and its failure latch, readable lock-free from
//! the recorder while the capture callbacks write them.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::types::AudioLevels;

#[derive(Debug, Default)]
pub(crate) struct LevelCell {
    peak: AtomicU32,
    rms: AtomicU32,
    /// Highest peak since the last [`LevelCell::take_peak`], so a meter read
    /// a few times per second still sees every transient and clip.
    held: AtomicU32,
    source_failed: AtomicU32,
}

impl LevelCell {
    pub fn store(&self, levels: AudioLevels) {
        self.peak.store(levels.peak.to_bits(), Ordering::Relaxed);
        self.rms.store(levels.rms.to_bits(), Ordering::Relaxed);
        // Non-negative f32 bit patterns order like the values, so an integer
        // max is a float max (NaN or negative peaks are dropped).
        let peak = if levels.peak.is_finite() {
            levels.peak.max(0.0)
        } else {
            0.0
        };
        self.held.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }

    /// Highest peak since the previous call; resets it.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.held.swap(0, Ordering::Relaxed))
    }

    /// Latches that the source of this track was lost or failed.
    pub fn mark_failed(&self) {
        self.source_failed.store(1, Ordering::Release);
    }

    pub fn source_failed(&self) -> bool {
        self.source_failed.load(Ordering::Acquire) != 0
    }

    pub fn load(&self) -> AudioLevels {
        AudioLevels {
            peak: f32::from_bits(self.peak.load(Ordering::Relaxed)),
            rms: f32::from_bits(self.rms.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_peak_keeps_the_loudest_packet_until_read() {
        let cell = LevelCell::default();
        let packet = |peak| AudioLevels { peak, rms: 0.0 };
        for peak in [0.2, 0.9, 0.1, f32::NAN, -1.0] {
            cell.store(packet(peak));
        }
        assert_eq!(cell.take_peak(), 0.9);
        assert_eq!(cell.take_peak(), 0.0);
        cell.store(packet(1.4));
        assert_eq!(cell.take_peak(), 1.4);
    }

    #[test]
    fn the_failure_latch_sticks() {
        let cell = LevelCell::default();
        assert!(!cell.source_failed());
        cell.mark_failed();
        assert!(cell.source_failed());
    }
}
