//! Who owned each audio track of a replay session, over session time.
//!
//! A replay's encoder always writes the mix plus [`REPLAY_SLOTS`] reserve
//! tracks. [`TrackLog`] turns what the audio session reports (the mix is used
//! while sources are planned, slot owners change, see
//! [`clipper_audio::live`]) into the [`TrackTimeline`] every snapshot carries,
//! so that a saved clip contains only the tracks that were used during it and
//! names them after their sources. Track 1 is the mix, track `slot + 2` is
//! reserve slot `slot`.
//!
//! Every track is set explicitly at session time 0: a track the timeline has
//! no entry for would keep its layout label and be written to every clip,
//! even when nobody ever fed it.
//!
//! Times are session time, the time base of the encoder's audio packets: the
//! mixer's output position (`TimelineMixer::position_ticks`), unchanged by a
//! skipped stall and by the start of the video timeline.

use clipper_audio::live::{REPLAY_SLOTS, SlotChange, SlotOwner};
use clipper_replay::{Ticks, TrackOwner, TrackTimeline};

/// Audio tracks of a replay layout: the mix plus the reserve slots.
pub const REPLAY_AUDIO_TRACKS: usize = 1 + REPLAY_SLOTS;

/// Timeline track of the mix (layout track 1; track 0 is the video).
pub const MIX_TRACK: u8 = 1;

/// Names of the audio tracks in the layout. Never written to a clip: the
/// timeline names or drops every track.
pub const REPLAY_AUDIO_LABELS: [&str; REPLAY_AUDIO_TRACKS] =
    ["Mix", "Audio 2", "Audio 3", "Audio 4", "Audio 5"];

/// Timeline track of reserve slot `slot` (0-based).
pub fn slot_track(slot: usize) -> u8 {
    u8::try_from(slot + 2).unwrap_or(u8::MAX)
}

fn mix_owner() -> TrackOwner {
    TrackOwner::new("mix", "Mix")
}

fn owner_of(owner: &SlotOwner) -> TrackOwner {
    TrackOwner::new(owner.key.clone(), owner.label.clone())
}

/// Footage older than the buffer's oldest keyframe that a clip may still
/// need: the video end the buffer is measured from runs slightly ahead of what
/// the buffer holds.
pub const PRUNE_SLACK: Ticks = 2 * clipper_replay::TICKS_PER_SECOND;

/// Session time before which no clip can start: the video end minus what the
/// buffer holds minus [`PRUNE_SLACK`]. Entries in effect at that time are
/// kept by `prune`, so every clip interval at or after the aligned clip start
/// (never before the oldest buffered keyframe) resolves as without pruning.
pub fn prune_before(video_end: Ticks, buffered: std::time::Duration) -> Ticks {
    let buffered = Ticks::try_from(buffered.as_nanos() / 100).unwrap_or(Ticks::MAX);
    video_end
        .saturating_sub(buffered)
        .saturating_sub(PRUNE_SLACK)
        .max(0)
}

#[derive(Clone, Debug)]
pub struct TrackLog {
    timeline: TrackTimeline,
    /// The mix is a used track right now.
    mix: bool,
}

impl TrackLog {
    /// The log of a session that starts with `mix` used and `initial` slot
    /// owners (the changes [`clipper_audio::live::LiveRouting::replay`]
    /// reports). Every track is set at time 0, unused ones to nobody.
    pub fn new(mix: bool, initial: &[SlotChange]) -> Self {
        let mut timeline = TrackTimeline::new();
        timeline.set(MIX_TRACK, 0, mix.then(mix_owner));
        for slot in 0..REPLAY_SLOTS {
            timeline.set(slot_track(slot), 0, None);
        }
        let mut log = Self { timeline, mix };
        log.apply(initial);
        log
    }

    /// Records slot ownership changes.
    pub fn apply(&mut self, changes: &[SlotChange]) {
        for change in changes {
            if change.slot < REPLAY_SLOTS {
                self.timeline.set(
                    slot_track(change.slot),
                    change.at,
                    change.owner.as_ref().map(owner_of),
                );
            }
        }
    }

    /// The mix follows the planned sources: used from the moment one is
    /// planned (`at`), unused from the moment none is planned and nothing of
    /// the removed sources is left to render (`drained`).
    pub fn sync_mix(&mut self, planned: bool, drained: bool, at: Ticks) {
        let wanted = planned || (self.mix && !drained);
        if wanted != self.mix {
            self.mix = wanted;
            self.timeline.set(MIX_TRACK, at, wanted.then(mix_owner));
        }
    }

    /// What every snapshot carries (a cheap shared clone).
    pub fn timeline(&self) -> TrackTimeline {
        self.timeline.clone()
    }

    /// Drops entries older than the footage that is still buffered.
    pub fn prune(&mut self, before: Ticks) {
        self.timeline.prune(before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipper_audio::live::{LiveRouting, TrackBackend};
    use clipper_audio::mixer::TimelineMixer;
    use clipper_audio::routing::{PlannedTrack, plan};
    use clipper_audio::{
        AudioCapabilities, AudioError, AudioSelection, MicrophoneChoice, ProcessTarget,
        SourceRequest, SourceRequestKind,
    };
    use clipper_replay::TrackUse;

    const SECOND: Ticks = 10_000_000;

    fn named(name: &str) -> TrackUse {
        TrackUse::Named(name.to_owned())
    }

    fn change(slot: usize, at: Ticks, source: u32, label: &str) -> SlotChange {
        SlotChange {
            slot,
            owner: Some(SlotOwner {
                source,
                key: format!("{source}:{label}"),
                label: label.to_owned(),
            }),
            at,
        }
    }

    fn uses(log: &TrackLog, start: Ticks, end: Ticks) -> Vec<TrackUse> {
        let timeline = log.timeline();
        (1..=REPLAY_AUDIO_TRACKS as u8)
            .map(|track| timeline.resolve(track, start, end))
            .collect()
    }

    /// A track the timeline knows nothing about would be written with its
    /// layout label: every track must have an entry from the start.
    #[test]
    fn no_track_is_ever_static() {
        for mix in [false, true] {
            let log = TrackLog::new(mix, &[]);
            for track in 1..=REPLAY_AUDIO_TRACKS as u8 {
                assert_ne!(
                    log.timeline().resolve(track, 0, 10 * SECOND),
                    TrackUse::Static,
                    "track {track}"
                );
            }
        }
        // Also after pruning everything but what is in effect.
        let mut log = TrackLog::new(true, &[change(1, 4 * SECOND, 1, "A")]);
        log.prune(1000 * SECOND);
        for track in 1..=REPLAY_AUDIO_TRACKS as u8 {
            assert_ne!(
                log.timeline().resolve(track, 1000 * SECOND, 1001 * SECOND),
                TrackUse::Static
            );
        }
    }

    #[test]
    fn a_session_without_sources_writes_no_audio_track() {
        let log = TrackLog::new(false, &[]);
        assert!(
            uses(&log, 0, 30 * SECOND)
                .iter()
                .all(|u| *u == TrackUse::Unused)
        );
    }

    #[test]
    fn mix_only_session_names_just_the_mix() {
        // Separate tracks off: sources are planned but own no slot.
        let log = TrackLog::new(true, &[]);
        assert_eq!(
            uses(&log, 0, 30 * SECOND),
            [
                named("Mix"),
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused
            ]
        );
    }

    #[test]
    fn slot_changes_land_on_their_layout_track() {
        let mut log = TrackLog::new(true, &[change(0, 0, 1, "Desktop")]);
        log.apply(&[change(2, 5 * SECOND, 3, "Discord")]);
        assert_eq!(
            uses(&log, 0, 4 * SECOND),
            [
                named("Mix"),
                named("Desktop"),
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused
            ]
        );
        // Track numbering: slot 2 is layout track 4.
        assert_eq!(log.timeline().resolve(4, 0, 4 * SECOND), TrackUse::Unused);
        assert_eq!(log.timeline().resolve(4, 0, 6 * SECOND), named("Discord"));
        assert_eq!(
            log.timeline().resolve(4, 5 * SECOND, 6 * SECOND),
            named("Discord")
        );
    }

    #[test]
    fn the_mix_follows_planned_sources_and_waits_for_the_tail() {
        let mut log = TrackLog::new(false, &[]);
        log.sync_mix(true, true, 2 * SECOND);
        // Last source removed at 6 s, its tail is rendered until 6.1 s.
        log.sync_mix(false, false, 6 * SECOND);
        log.sync_mix(false, true, 6 * SECOND + SECOND / 10);
        let timeline = log.timeline();
        assert_eq!(timeline.resolve(1, 0, 2 * SECOND), TrackUse::Unused);
        assert_eq!(timeline.resolve(1, 2 * SECOND, 3 * SECOND), named("Mix"));
        assert_eq!(
            timeline.resolve(1, 6 * SECOND, 6 * SECOND + 1),
            named("Mix")
        );
        assert_eq!(
            timeline.resolve(1, 6 * SECOND + SECOND / 10, 9 * SECOND),
            TrackUse::Unused
        );
        // Unchanged state changes nothing.
        let before = log.timeline().entry_count(1);
        log.sync_mix(false, true, 8 * SECOND);
        assert_eq!(log.timeline().entry_count(1), before);
    }

    /// Pruning against the buffer start never changes how a clip that starts
    /// at or after the oldest buffered keyframe resolves, and the prune point
    /// is never later than that keyframe.
    #[test]
    fn pruning_against_the_buffer_start_keeps_every_possible_clip() {
        use std::time::Duration;
        let mut log = TrackLog::new(true, &[change(0, 0, 1, "A")]);
        log.apply(&[change(0, 20 * SECOND, 2, "B")]);
        log.apply(&[change(0, 50 * SECOND, 3, "C")]);
        log.sync_mix(false, true, 80 * SECOND);
        // 100 s of video, 30 s buffered: the oldest keyframe is at 70 s.
        let (video_end, buffered) = (100 * SECOND, Duration::from_secs(30));
        let before = prune_before(video_end, buffered);
        assert!(before <= 70 * SECOND, "{before}");
        let full = log.timeline();
        log.prune(before);
        let pruned = log.timeline();
        for start in [70, 72, 80, 95] {
            for track in 1..=REPLAY_AUDIO_TRACKS as u8 {
                assert_eq!(
                    pruned.resolve(track, start * SECOND, 100 * SECOND),
                    full.resolve(track, start * SECOND, 100 * SECOND),
                    "track {track} from {start} s"
                );
            }
        }
        assert!(pruned.entry_count(2) < full.entry_count(2));
        // Short sessions and huge buffers never go negative.
        assert_eq!(prune_before(SECOND, Duration::from_secs(60)), 0);
        assert_eq!(prune_before(0, Duration::MAX), 0);
    }

    #[test]
    fn the_snapshot_copy_is_not_changed_by_later_changes() {
        let mut log = TrackLog::new(true, &[change(0, 0, 1, "A")]);
        let early = log.timeline();
        log.apply(&[change(0, 10 * SECOND, 2, "B")]);
        assert_eq!(early.resolve(2, 0, 20 * SECOND), named("A"));
        assert_eq!(log.timeline().resolve(2, 0, 20 * SECOND), named("A / B"));
    }

    // ----- a session driven through the real routing and mixer -------------

    #[derive(Default)]
    struct Fake {
        next: usize,
        refuse: Vec<u32>,
    }

    impl TrackBackend for Fake {
        fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
            if self.refuse.contains(&planned.source) {
                return Err(AudioError::Os("refused".into()));
            }
            self.next += 1;
            Ok(self.next - 1)
        }

        fn remove_track(&mut self, _: usize) -> bool {
            true
        }
    }

    fn mic(id: u32) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Microphone(MicrophoneChoice::Device(format!("mic-{id}"))),
        }
    }

    fn app(id: u32, exe: &str) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Process(ProcessTarget::Executable(exe.into())),
        }
    }

    /// What a replay session does with the log, minus the capture devices.
    struct Session {
        fake: Fake,
        live: LiveRouting,
        mixer: TimelineMixer,
        log: TrackLog,
        planned: bool,
    }

    impl Session {
        fn start() -> Self {
            let live = LiveRouting::replay(Vec::new(), true);
            Self {
                fake: Fake::default(),
                mixer: TimelineMixer::with_outputs(0, live.outputs()),
                live,
                log: TrackLog::new(false, &[]),
                planned: false,
            }
        }

        fn change(&mut self, sources: &[SourceRequest], separate: bool) {
            let routing = plan(
                &AudioSelection {
                    sources: sources.to_vec(),
                },
                AudioCapabilities {
                    process_loopback: true,
                },
            );
            self.planned = !routing.tracks.is_empty();
            self.live.update(
                &routing,
                separate,
                &mut self.fake,
                &mut self.mixer,
                |_| 1.0,
                |_| Ok(()),
            );
            self.settle();
        }

        fn settle(&mut self) {
            self.live.settle(&mut self.mixer);
            self.log.apply(&self.live.take_changes());
            self.log.sync_mix(
                self.planned,
                self.mixer.source_count() == 0,
                self.mixer.position_ticks(),
            );
        }

        /// Renders `seconds` of session time in 20 ms steps.
        fn run(&mut self, seconds: i64) {
            let end = self.mixer.position_ticks() + seconds * SECOND;
            while self.mixer.position_ticks() < end {
                let step = self.mixer.position_ticks() + SECOND / 50;
                self.mixer
                    .render_until(step, |_, _, _| Ok::<_, ()>(()))
                    .unwrap();
                self.settle();
            }
        }
    }

    /// Start with no sources; add A; add B; remove A; add C; separate tracks
    /// off and on; with the clip intervals a save would resolve.
    #[test]
    fn a_session_of_changes_names_every_clip_by_what_it_contains() {
        let mut s = Session::start();
        s.run(10);
        // 0-10 s: nothing planned.
        assert!(
            uses(&s.log, 0, 10 * SECOND)
                .iter()
                .all(|u| *u == TrackUse::Unused)
        );
        s.change(&[mic(1)], true);
        s.run(10);
        s.change(&[mic(1), app(2, "b.exe")], true);
        s.run(10);
        s.change(&[app(2, "b.exe")], true);
        s.run(10);
        s.change(&[app(2, "b.exe"), mic(3)], true);
        s.run(10);
        // 40 s: separate tracks off, 50 s: on again.
        s.change(&[app(2, "b.exe"), mic(3)], false);
        s.run(10);
        s.change(&[app(2, "b.exe"), mic(3)], true);
        s.run(10);
        let at = |from: i64, to: i64| uses(&s.log, from * SECOND, to * SECOND);
        // A clip after the first change only: mix + the microphone.
        assert_eq!(
            at(11, 19),
            [
                named("Mix"),
                named("Microphone"),
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused
            ]
        );
        // After B joined: B in the next slot.
        assert_eq!(at(21, 29)[2], named("b.exe"));
        // A left at 20 s... slot 1 (track 2) held "Microphone" until 30 s.
        assert_eq!(at(31, 39)[1], TrackUse::Unused);
        // C took the never used slot (track 4) at 40 s: slot 1 had been
        // released, but the never used one comes first.
        assert_eq!(at(41, 49)[3], named("Microphone"));
        // Separate tracks off from 50 s: only the mix remains for a clip
        // inside that time.
        assert_eq!(
            at(52, 58),
            [
                named("Mix"),
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused,
                TrackUse::Unused
            ]
        );
        // On again at 60 s: the sources are back in their former slots.
        assert_eq!(at(61, 69)[2], named("b.exe"));
        assert_eq!(at(61, 69)[3], named("Microphone"));
        // A clip spanning several changes names the track by all its owners.
        assert_eq!(at(0, 70)[2], named("b.exe"));
        // A failed add owns nothing.
        s.fake.refuse.push(9);
        let before = s.log.timeline().entry_count(5);
        s.change(&[app(2, "b.exe"), mic(3), mic(9)], true);
        s.run(1);
        assert_eq!(s.log.timeline().entry_count(5), before);
        assert_eq!(
            s.log.timeline().resolve(5, 70 * SECOND, 72 * SECOND),
            TrackUse::Unused
        );
    }
}
