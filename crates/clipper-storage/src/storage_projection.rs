use std::error::Error;
use std::fmt;

use clipper_core::recording::{AAC_TRACK_BITRATE_BPS, REPLAY_AUDIO_TRACKS};
use clipper_core::storage_estimate::{
    EstimateError, HybridEstimate, estimate_hybrid, estimate_size,
};
use clipper_encoder::codecs::{H264Tuning, RateControl};

use crate::config::{AppConfig, VideoCodec};

/// Storage estimate derived from the active encoder, audio tracks, and replay settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageProjection {
    pub video_bps: u64,
    /// Audio of a saved clip or manual recording: only the tracks that are
    /// written (the mix plus one per planned source with separate tracks).
    pub audio_bps: u64,
    pub audio_tracks: u32,
    /// Audio the replay buffer holds: the mix plus four reserve tracks are
    /// always encoded (silence included), whatever the sources are.
    pub replay_audio_bps: u64,
    pub replay_audio_tracks: u32,
    pub variable_bitrate: bool,
    /// Estimated file sizes for 30, 60, 120, and 300 second recordings.
    pub sizes: [u64; 4],
    pub replay_duration_seconds: u64,
    /// Placement of the whole replay buffer (video plus
    /// [`Self::replay_audio_tracks`] audio tracks) across RAM and SSD.
    pub replay: HybridEstimate,
}

/// Failure while validating a config or estimating its storage use.
#[derive(Debug)]
pub enum StorageProjectionError {
    InvalidConfig(String),
    Estimate(EstimateError),
}

impl fmt::Display for StorageProjectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(formatter, "invalid configuration: {message}"),
            Self::Estimate(error) => write!(formatter, "could not estimate storage: {error}"),
        }
    }
}

impl Error for StorageProjectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidConfig(_) => None,
            Self::Estimate(error) => Some(error),
        }
    }
}

impl AppConfig {
    /// Projects recording storage use without resolving paths or accessing the filesystem.
    /// Uses the profile's own bitrate; see [`Self::storage_projection_for_vendor`].
    pub fn storage_projection(&self) -> Result<StorageProjection, StorageProjectionError> {
        self.storage_projection_for_vendor(None)
    }

    /// Like [`Self::storage_projection`], with the bitrate the hardware encoder
    /// of `vendor` (`VEN_xxxx`, see `clipper_encoder::primary_hardware_vendor`)
    /// is actually configured with ([`H264Tuning::for_vendor`]).
    pub fn storage_projection_for_vendor(
        &self,
        vendor: Option<&str>,
    ) -> Result<StorageProjection, StorageProjectionError> {
        self.validate()
            .map_err(|error| StorageProjectionError::InvalidConfig(error.to_string()))?;

        // Match exhaustively so adding a future codec requires defining its
        // actual rate source instead of silently reusing H.264 assumptions.
        let tuning = match self.video.codec {
            VideoCodec::H264 => {
                let profile = self.recording.quality.into();
                H264Tuning::new(profile, self.video.bitrate_mbps, self.video.fps)
                    .for_vendor(profile, vendor)
            }
        };
        let video_bps = u64::from(tuning.bitrate_bps);
        let audio_tracks = self.audio.recording_options().encoded_track_count();
        let audio_bps = u64::from(audio_tracks) * u64::from(AAC_TRACK_BITRATE_BPS);
        // The replay buffer encodes all its audio tracks all the time.
        let replay_audio_bps = u64::from(REPLAY_AUDIO_TRACKS) * u64::from(AAC_TRACK_BITRATE_BPS);
        // Current MP4 estimates exclude container overhead until it is measured.
        const CONTAINER_OVERHEAD_BASIS_POINTS: u16 = 0;

        let mut sizes = [0; 4];
        for (size, seconds) in sizes.iter_mut().zip([30, 60, 120, 300]) {
            *size = estimate_size(
                video_bps,
                audio_bps,
                seconds,
                CONTAINER_OVERHEAD_BASIS_POINTS,
            )
            .map_err(StorageProjectionError::Estimate)?
            .total_bytes;
        }

        let replay_duration_seconds = u64::from(self.replay.duration_seconds);
        let replay_total_bytes = estimate_size(
            video_bps,
            replay_audio_bps,
            replay_duration_seconds,
            CONTAINER_OVERHEAD_BASIS_POINTS,
        )
        .map_err(StorageProjectionError::Estimate)?
        .total_bytes;
        let ram_budget_bytes = u64::from(self.replay.memory_limit_megabytes) * 1_048_576;

        Ok(StorageProjection {
            video_bps,
            audio_bps,
            audio_tracks,
            replay_audio_bps,
            replay_audio_tracks: REPLAY_AUDIO_TRACKS,
            variable_bitrate: tuning.rate_control == RateControl::PeakConstrainedVbr,
            sizes,
            replay_duration_seconds,
            replay: estimate_hybrid(replay_total_bytes, ram_budget_bytes),
        })
    }
}
