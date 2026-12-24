//! Parts of the recorder worker that do not depend on the operating system:
//! the completion forwarder of clip exports, the live setting changes an
//! automatic restart keeps, and shared texts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use clipper_core::recording::{
    MAX_AUDIO_GAIN_PERCENT, RecorderCommand, RecorderEvent, ReplayOptions,
};

use crate::logic::valid_replay_duration;

/// Delivers export results to the UI on its own thread. The export thread only
/// queues them here, so a slow or stalled UI never holds up the export thread
/// and the saves queued behind it. At most one pending event per accepted job.
pub(crate) struct Completions {
    sender: Option<Sender<RecorderEvent>>,
    thread: Option<JoinHandle<()>>,
}

impl Completions {
    pub(crate) fn spawn(
        events: async_channel::Sender<RecorderEvent>,
        shutting_down: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<RecorderEvent>();
        let thread = std::thread::Builder::new()
            .name("clipper-replay-events".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    send_without_hanging(&events, event, &shutting_down);
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            thread: Some(thread),
        })
    }

    pub(crate) fn sender(&self) -> Option<Sender<RecorderEvent>> {
        self.sender.clone()
    }
}

impl Drop for Completions {
    fn drop(&mut self) {
        // The thread ends once every sender clone is gone (the exporter that
        // holds the jobs is dropped first) and gives up on a full queue once
        // `shutting_down` is set.
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Delivers a completion event from the export thread. Waits for room in the
/// UI queue in short steps and gives up as soon as the worker is shutting
/// down, so joining the exporter can never hang on a queue nobody drains.
fn send_without_hanging(
    events: &async_channel::Sender<RecorderEvent>,
    mut event: RecorderEvent,
    shutting_down: &AtomicBool,
) {
    loop {
        match events.try_send(event) {
            Ok(()) | Err(async_channel::TrySendError::Closed(_)) => return,
            Err(async_channel::TrySendError::Full(back)) => {
                if shutting_down.load(Ordering::Acquire) {
                    return;
                }
                event = back;
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Applies a live setting change to the options an automatic replay restart
/// will use, so the restart keeps what the user changed since the start. Only
/// settings change, never the capture source; unknown ids and invalid values
/// are ignored like in the live path.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn update_replay_options(options: &mut ReplayOptions, command: &RecorderCommand) {
    let audio = &mut options.recording.audio;
    match command {
        RecorderCommand::SetAudioSources(sources) => audio.clone_from(sources),
        RecorderCommand::SetAudioGain {
            source,
            gain_percent,
        } => {
            if let Some(entry) = audio.sources.iter_mut().find(|s| s.id == *source) {
                entry.gain_percent = (*gain_percent).min(MAX_AUDIO_GAIN_PERCENT);
            }
        }
        RecorderCommand::SetAudioNoiseGate { source, settings } => {
            if let Some(entry) = audio.sources.iter_mut().find(|s| s.id == *source) {
                entry.noise_gate = *settings;
            }
        }
        RecorderCommand::SetReplayDuration(duration) if valid_replay_duration(*duration) => {
            options.duration = *duration;
        }
        RecorderCommand::SetReplayGames(games) => options.games.clone_from(games),
        _ => {}
    }
}

pub(crate) const STOP_REPLAY_FIRST: &str = "Stop instant replay first.";
/// A save while the replay has waited for a game since it started. Names the
/// setting, because it is on by default.
pub(crate) const WAITING_FOR_GAME_HINT: &str = "Nothing was recorded yet: Instant Replay is waiting for a game. To clip the desktop or a game in a window, turn off \"Only record while a game is in the foreground\" in Settings > Replay.";

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use clipper_core::recording::{
        AudioSourceTarget, NoiseGateSettings, QualityProfile, RecordingAudioOptions,
        RecordingAudioSource, RecordingOptions,
    };

    fn audio_source(id: u32, gain_percent: u16) -> RecordingAudioSource {
        RecordingAudioSource {
            id,
            target: AudioSourceTarget::Desktop(None),
            gain_percent,
            noise_gate: NoiseGateSettings::default(),
        }
    }

    fn replay_options() -> ReplayOptions {
        ReplayOptions {
            recording: RecordingOptions {
                audio: RecordingAudioOptions {
                    sources: vec![audio_source(1, 100), audio_source(2, 80)],
                    separate_tracks: true,
                },
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_mbps: 16,
                profile: QualityProfile::Quality,
                output_directory: PathBuf::from("clips"),
                capture_token: None,
            },
            duration: Duration::from_secs(60),
            memory_limit_bytes: 1 << 30,
            cache_directory: None,
            disk_limit_bytes: 0,
            games: Default::default(),
        }
    }

    #[test]
    fn replay_restart_options_follow_live_setting_changes() {
        let mut options = replay_options();
        let original = options.clone();
        let gain = |source, gain_percent| RecorderCommand::SetAudioGain {
            source,
            gain_percent,
        };

        update_replay_options(&mut options, &gain(2, 150));
        assert_eq!(options.recording.audio.sources[1].gain_percent, 150);
        update_replay_options(&mut options, &gain(1, u16::MAX));
        assert_eq!(
            options.recording.audio.sources[0].gain_percent,
            MAX_AUDIO_GAIN_PERCENT
        );
        let before = options.clone();
        update_replay_options(&mut options, &gain(99, 10));
        assert_eq!(options, before, "unknown id is ignored");

        let gate = NoiseGateSettings {
            enabled: true,
            threshold_db: -30.0,
            ..NoiseGateSettings::default()
        };
        update_replay_options(
            &mut options,
            &RecorderCommand::SetAudioNoiseGate {
                source: 2,
                settings: gate,
            },
        );
        assert_eq!(options.recording.audio.sources[1].noise_gate, gate);
        assert_eq!(
            options.recording.audio.sources[0].noise_gate,
            NoiseGateSettings::default()
        );
        let before = options.clone();
        update_replay_options(
            &mut options,
            &RecorderCommand::SetAudioNoiseGate {
                source: 99,
                settings: gate,
            },
        );
        assert_eq!(options, before, "unknown id is ignored");

        update_replay_options(
            &mut options,
            &RecorderCommand::SetReplayDuration(Duration::from_secs(120)),
        );
        assert_eq!(options.duration, Duration::from_secs(120));
        for invalid in [Duration::ZERO, Duration::from_secs(3601)] {
            update_replay_options(&mut options, &RecorderCommand::SetReplayDuration(invalid));
            assert_eq!(options.duration, Duration::from_secs(120));
        }

        // Game detection follows the live change too, list included.
        let games = clipper_core::recording::GameSettings {
            games_only: true,
            announce: false,
            executables: vec!["game.exe".to_owned()],
        };
        update_replay_options(
            &mut options,
            &RecorderCommand::SetReplayGames(games.clone()),
        );
        assert_eq!(options.games, games);

        // A source change replaces the list, keeping everything else.
        let replacement = RecordingAudioOptions {
            sources: vec![audio_source(7, 40)],
            separate_tracks: false,
        };
        update_replay_options(
            &mut options,
            &RecorderCommand::SetAudioSources(replacement.clone()),
        );
        assert_eq!(options.recording.audio, replacement);
        assert_eq!(options.recording.width, original.recording.width);
        assert_eq!(options.memory_limit_bytes, original.memory_limit_bytes);

        // Other commands change nothing.
        let before = options.clone();
        update_replay_options(&mut options, &RecorderCommand::SaveReplay);
        update_replay_options(&mut options, &RecorderCommand::StopReplay);
        assert_eq!(options, before);
    }

    /// The separate-tracks toggle is part of what an automatic restart starts
    /// with: flipping it alone (no source change) is stored like any change.
    #[test]
    fn replay_restart_options_keep_the_separate_tracks_toggle() {
        let mut options = replay_options();
        assert!(options.recording.audio.separate_tracks);
        let mut audio = options.recording.audio.clone();
        audio.separate_tracks = false;
        update_replay_options(
            &mut options,
            &RecorderCommand::SetAudioSources(audio.clone()),
        );
        assert!(!options.recording.audio.separate_tracks);
        assert_eq!(options.recording.audio.sources, audio.sources);
        // A gain change later keeps the toggle.
        update_replay_options(
            &mut options,
            &RecorderCommand::SetAudioGain {
                source: 1,
                gain_percent: 50,
            },
        );
        assert!(!options.recording.audio.separate_tracks);
        assert_eq!(options.recording.audio.sources[0].gain_percent, 50);
    }

    fn failed(index: usize) -> RecorderEvent {
        RecorderEvent::ReplaySaveFailed {
            message: index.to_string(),
        }
    }

    #[test]
    fn completions_never_block_the_export_thread_and_keep_order() {
        // A UI queue of one that nobody reads yet: the export side must still
        // hand over every result immediately.
        let (events, ui) = async_channel::bounded(1);
        let completions = Completions::spawn(events, Arc::new(AtomicBool::new(false))).unwrap();
        let sender = completions.sender().unwrap();
        for index in 0..5 {
            sender.send(failed(index)).unwrap();
        }
        let delivered: Vec<_> = (0..5).map(|_| ui.recv_blocking().unwrap()).collect();
        assert_eq!(delivered, (0..5).map(failed).collect::<Vec<_>>());
        drop(sender);
        drop(completions);
    }

    #[test]
    fn completions_give_up_on_a_stalled_queue_at_shutdown() {
        let (events, ui) = async_channel::bounded(1);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let completions = Completions::spawn(events, Arc::clone(&shutting_down)).unwrap();
        let sender = completions.sender().unwrap();
        for index in 0..3 {
            sender.send(failed(index)).unwrap();
        }
        drop(sender);
        shutting_down.store(true, Ordering::Release);
        let (joined, done) = mpsc::channel();
        std::thread::spawn(move || {
            drop(completions);
            joined.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(10))
            .expect("joining the forwarder hung on a full UI queue");
        drop(ui);
    }
}
