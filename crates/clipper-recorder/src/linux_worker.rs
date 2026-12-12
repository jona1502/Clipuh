//! Recorder worker on Linux: owns capture, encoder and output file on the one
//! worker thread, like `windows_worker`.
//!
//! Wiring (shared with Windows, see `lib.rs`): [`run`] is the body of the
//! worker thread. It blocks in `endpoint.commands.recv()` while idle and
//! answers with `emit(endpoint, event)` (important events, may block the
//! worker) or `endpoint.events.try_send` (lossy ones such as levels). It
//! returns after `RecorderCommand::Shutdown`; the caller then sends `Stopped`.
//!
//! The pieces it is meant to drive, all through the per-OS facades:
//! * capture: `clipper_capture::os::{list_sources, CaptureSession}`; frames come
//!   from `try_next_frame` after a `CaptureSignal::FrameArrived` wake-up and
//!   carry timestamps in 100 ns ticks;
//! * encoder: `clipper_encoder::backends::gstreamer_vaapi` (H.264 packets on the
//!   `clipper-replay` timeline, MP4 for manual recordings);
//! * audio: `crate::recording_audio::RecordingAudio` on `clipper_audio::os`,
//!   which feeds mixed samples to an `AudioSink`; the Linux encoder implements
//!   `AudioSink` the way `HardwareEncoder`/`PacketEncoder` do on Windows.
// TODO(linux): implement the replay buffer, manual recording and audio test.
// Until then every command that would start something fails with a clear
// message, and idle behaviour matches the Windows worker (see `tests` in
// `lib.rs`).

use clipper_core::recording::{
    REPLAY_NOT_RUNNING, RecorderCommand, RecorderEndpoint, RecorderEvent,
};

use crate::emit;

const NOT_YET_SUPPORTED: &str = "Recording is not yet supported on Linux.";

pub(crate) fn run(endpoint: &RecorderEndpoint) {
    while let Ok(command) = endpoint.commands.recv() {
        match command {
            RecorderCommand::Shutdown => break,
            RecorderCommand::StartRecording { .. } => emit(
                endpoint,
                RecorderEvent::RecordingFailed {
                    message: NOT_YET_SUPPORTED.into(),
                },
            ),
            RecorderCommand::StartReplay { .. } => emit(
                endpoint,
                RecorderEvent::ReplayStopped {
                    error: Some(NOT_YET_SUPPORTED.into()),
                },
            ),
            RecorderCommand::StartAudioTest { .. } => emit(
                endpoint,
                RecorderEvent::AudioTestFinished {
                    path: None,
                    error: Some(NOT_YET_SUPPORTED.into()),
                },
            ),
            RecorderCommand::SaveReplay => {
                let _ = endpoint.events.try_send(RecorderEvent::ReplaySaveFailed {
                    message: REPLAY_NOT_RUNNING.into(),
                });
            }
            RecorderCommand::StopReplay => {
                emit(endpoint, RecorderEvent::ReplayStopped { error: None });
            }
            // Nothing runs, so there is nothing to change.
            RecorderCommand::SetReplayDuration(_)
            | RecorderCommand::SetReplayGames(_)
            | RecorderCommand::SetAudioSources(_)
            | RecorderCommand::SetAudioGain { .. }
            | RecorderCommand::SetAudioNoiseGate { .. } => {}
            RecorderCommand::RefreshSources
            | RecorderCommand::StopAudioTest
            | RecorderCommand::StopRecording => emit(
                endpoint,
                RecorderEvent::Error {
                    message: NOT_YET_SUPPORTED.into(),
                },
            ),
        }
    }
}
