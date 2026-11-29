//! Live audio source changes of a running session (instant replay).
//!
//! The running capture keeps one track per planned stream. When the user
//! adds, removes, enables, disables or retargets a source, the new
//! [`RoutingPlan`] is compared with what runs ([`routing::diff`]) and only
//! the difference is applied: unchanged tracks keep capturing without a gap,
//! changed ones are stopped and started anew, and the mixer gains or retires
//! the matching sources. Video capture, the encoder and the replay buffer are
//! never touched.
//!
//! Two layouts of the encoder's isolated outputs exist:
//!
//! * Fixed ([`LiveRouting::new`], manual recordings and the audio test): the
//!   outputs (the mix plus, with separate tracks, one isolated track per
//!   source planned at session start) cannot change while the session runs,
//!   because an MP4 stream cannot gain tracks midway. Each isolated output
//!   stays owned by the source it was created for. A source added later feeds
//!   the mix only (its own track starts with the next session) unless it owned
//!   an output at start; a removed source leaves its output silent.
//! * Slots ([`LiveRouting::replay`], instant replay): the encoder always has
//!   [`REPLAY_SLOTS`] reserve outputs, and which source feeds a slot changes
//!   while the session runs. With separate tracks on, every running source
//!   owns one slot (see below); switching them off and on again moves the
//!   running sources between their slots and the mix-only state without
//!   restarting any capture ([`LiveRouting::set_separate`]). Every change of
//!   who owns a slot is reported as a [`SlotChange`] on the session timeline,
//!   so that exported clips name their tracks after what they contain.
//!
//! Slot rules. A source takes (1) the slot it owned last, if that is free,
//! else (2) a slot that was never used, else (3) the one released longest ago
//! (a slot that still carries a tail is the last choice). A kept track never
//! changes slots, whatever else changes; a track that is stopped and started
//! again for the same source (another device, other exclusions, another
//! application) is again the source's former slot. A failed start claims no
//! slot.
//!
//! Tails. A removed or replaced track stops capturing at once, but samples it
//! already delivered are still rendered for a short time (about the mixer's
//! 80 ms jitter headroom), and an output that moves fades out over one block.
//! Neither may end up in the next owner's isolated track, nor be cut off, nor
//! be left out of the timeline. A slot therefore counts as released only once
//! the mixer no longer renders anything into it
//! ([`TimelineMixer::output_in_use`]); a source that has to take a slot that
//! still carries a tail owns it right away, but is attached to its output
//! only after the tail ended (until then it is in the mix only), and the slot
//! changes owner on the timeline at that moment. [`LiveRouting::settle`]
//! performs this after every rendering step. Prefering another free slot
//! avoids the wait; only when all other slots are taken (a source replaced
//! while four run) is it unavoidable.
//!
//! Platform independent: the capture backend is a trait, so the logic is
//! tested with a fake backend and the real [`TimelineMixer`].

use crate::mixer::TimelineMixer;
use crate::routing::{self, PlannedTrack, RoutingPlan};
use crate::types::AudioError;

/// Isolated reserve outputs ("slots") of a replay session: the encoder's
/// audio layout is the mix plus this many tracks, whatever runs.
pub const REPLAY_SLOTS: usize = 4;

/// Starts and stops capture tracks. Implemented by the WASAPI engine.
pub trait TrackBackend {
    /// Starts `planned` and returns its index (unique within the capture,
    /// never reused). Must not block on the OS stream opening.
    fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError>;
    /// Stops track `index` without waiting; `false` if unknown.
    fn remove_track(&mut self, index: usize) -> bool;
}

/// A running capture track and the plan it was started for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTrack {
    /// Capture and mixer source index.
    pub index: usize,
    pub planned: PlannedTrack,
}

/// What one [`LiveRouting::apply`] changed.
#[derive(Debug, Default)]
pub struct Change {
    pub added: Vec<LiveTrack>,
    pub removed: Vec<LiveTrack>,
    /// Sources that could not be started: `(source id, reason)`.
    pub failed: Vec<(u32, String)>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.failed.is_empty()
    }
}

/// The source that feeds a slot, as the session timeline names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotOwner {
    /// Mixer source id.
    pub source: u32,
    /// What the source captures ([`PlannedTrack::owner_key`]).
    pub key: String,
    /// Track name ([`TrackContent::label`](crate::types::TrackContent::label)).
    pub label: String,
}

impl SlotOwner {
    fn of(track: &LiveTrack) -> Self {
        Self {
            source: track.planned.source,
            key: track.planned.owner_key(),
            label: track.planned.content.label(),
        }
    }
}

/// From `at` on, isolated slot `slot` (0-based) is fed by `owner`, or by
/// nobody. `at` is session time ([`TimelineMixer::position_ticks`]): the time
/// of the first output sample the change applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotChange {
    pub slot: usize,
    pub owner: Option<SlotOwner>,
    pub at: i64,
}

/// One reserve slot of a replay session.
#[derive(Clone, Debug, Default)]
struct SlotState {
    /// Running track (mixer source index) that owns the slot.
    holder: Option<usize>,
    /// The holder's mixer output is this slot. `false` while a tail of the
    /// slot's previous owner is still being rendered.
    attached: bool,
    /// What the timeline says right now.
    published: Option<SlotOwner>,
    /// Source that owned the slot last.
    last_source: Option<u32>,
    /// Counter value when the slot was last released; 0 = never used.
    released: u64,
}

/// A slot without a holder, as the choice of a slot sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Candidate {
    slot: usize,
    last_source: Option<u32>,
    released: u64,
    /// Still renders a tail or a fade.
    busy: bool,
}

/// The slot `source` takes: its former one, else a never used one, else the
/// one released longest ago, slots with a tail last. Pure.
fn pick_slot(candidates: &[Candidate], source: u32) -> Option<usize> {
    candidates
        .iter()
        .min_by_key(|c| {
            if c.last_source == Some(source) {
                // The most recently released one if it owned several.
                (0, false, u64::MAX - c.released, c.slot)
            } else if c.released == 0 {
                (1, false, 0, c.slot)
            } else {
                (2, c.busy, c.released, c.slot)
            }
        })
        .map(|c| c.slot)
}

#[derive(Clone, Debug)]
struct Slots {
    /// Separate tracks are on: every running source owns a slot.
    separate: bool,
    slots: [SlotState; REPLAY_SLOTS],
    /// Release counter (`SlotState::released`).
    clock: u64,
    changes: Vec<SlotChange>,
}

impl Slots {
    fn new(separate: bool) -> Self {
        Self {
            separate,
            slots: Default::default(),
            clock: 0,
            changes: Vec::new(),
        }
    }

    fn slot_of_track(&self, index: usize) -> Option<usize> {
        self.slots.iter().position(|s| s.holder == Some(index))
    }

    fn candidates(&self, mixer: &TimelineMixer) -> Vec<Candidate> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.holder.is_none())
            .map(|(slot, s)| Candidate {
                slot,
                last_source: s.last_source,
                released: s.released,
                busy: mixer.output_in_use(slot),
            })
            .collect()
    }

    /// Gives `track` a slot. The mixer output is set right away when nothing
    /// renders into the slot any more, else later by `settle`. Returns the
    /// output to create the mixer source with.
    fn claim(&mut self, track: &LiveTrack, mixer: &TimelineMixer) -> Option<usize> {
        if !self.separate {
            return None;
        }
        let slot = pick_slot(&self.candidates(mixer), track.planned.source)?;
        let free = !mixer.output_in_use(slot);
        let state = &mut self.slots[slot];
        state.holder = Some(track.index);
        state.attached = free;
        free.then_some(slot)
    }

    /// The holder of `slot` gives it up (its track is stopped or switched to
    /// the mix only).
    fn release(&mut self, slot: usize, source: u32) {
        self.clock += 1;
        let state = &mut self.slots[slot];
        state.holder = None;
        state.attached = false;
        state.last_source = Some(source);
        state.released = self.clock;
    }
}

/// Running tracks of a session and what feeds the isolated outputs.
#[derive(Clone, Debug, Default)]
pub struct LiveRouting {
    tracks: Vec<LiveTrack>,
    layout: Layout,
}

#[derive(Clone, Debug)]
enum Layout {
    /// Source id owning each isolated output, fixed at session start.
    Fixed(Vec<u32>),
    Slots(Box<Slots>),
}

impl Default for Layout {
    fn default() -> Self {
        Self::Fixed(Vec::new())
    }
}

impl LiveRouting {
    /// The tracks a session with fixed outputs started with. With `separate`
    /// each owns the isolated output of its position (encoder stream
    /// `position + 1`).
    pub fn new(tracks: Vec<LiveTrack>, separate: bool) -> Self {
        let outputs = if separate {
            tracks.iter().map(|t| t.planned.source).collect()
        } else {
            Vec::new()
        };
        Self {
            tracks,
            layout: Layout::Fixed(outputs),
        }
    }

    /// The tracks a replay session started with, on [`REPLAY_SLOTS`] slots.
    /// With `separate` the first tracks own the slots in order (as the first
    /// [`SlotChange`]s, at time 0, report). More tracks than slots cannot be
    /// planned; any surplus feeds the mix only.
    pub fn replay(tracks: Vec<LiveTrack>, separate: bool) -> Self {
        let mut slots = Slots::new(separate);
        if separate {
            for (slot, track) in tracks.iter().take(REPLAY_SLOTS).enumerate() {
                let owner = SlotOwner::of(track);
                let state = &mut slots.slots[slot];
                state.holder = Some(track.index);
                state.attached = true;
                state.published = Some(owner.clone());
                slots.changes.push(SlotChange {
                    slot,
                    owner: Some(owner),
                    at: 0,
                });
            }
        }
        Self {
            tracks,
            layout: Layout::Slots(Box::new(slots)),
        }
    }

    pub fn tracks(&self) -> &[LiveTrack] {
        &self.tracks
    }

    /// Isolated output (0-based) `source` feeds, or is about to feed once a
    /// tail has ended; `None` while it is in the mix only.
    pub fn output_of(&self, source: u32) -> Option<usize> {
        match &self.layout {
            Layout::Fixed(outputs) => outputs.iter().position(|s| *s == source),
            Layout::Slots(slots) => {
                let track = self.tracks.iter().find(|t| t.planned.source == source)?;
                slots.slot_of_track(track.index)
            }
        }
    }

    /// Isolated outputs of the session (fixed).
    pub fn outputs(&self) -> usize {
        match &self.layout {
            Layout::Fixed(outputs) => outputs.len(),
            Layout::Slots(_) => REPLAY_SLOTS,
        }
    }

    /// Whether the outputs are fixed at session start (manual recordings) and
    /// not reassigned while it runs (replay slots).
    pub fn has_fixed_outputs(&self) -> bool {
        matches!(self.layout, Layout::Fixed(_))
    }

    /// Whether separate tracks are on (for fixed outputs: were at the start).
    pub fn separate(&self) -> bool {
        match &self.layout {
            Layout::Fixed(outputs) => !outputs.is_empty(),
            Layout::Slots(slots) => slots.separate,
        }
    }

    /// Slot ownership changes since the last call, oldest first. Empty for
    /// fixed outputs.
    pub fn take_changes(&mut self) -> Vec<SlotChange> {
        match &mut self.layout {
            Layout::Fixed(_) => Vec::new(),
            Layout::Slots(slots) => std::mem::take(&mut slots.changes),
        }
    }

    /// Switches separate tracks on or off for the running sources of a slot
    /// layout (no effect on fixed outputs). Off releases every slot (the
    /// isolated send of each source fades out, the capture, gain, gate and the
    /// mix are untouched). On gives each running source a slot: returning
    /// sources their former slot first, then the others by the usual rules.
    pub fn set_separate(&mut self, on: bool, mixer: &mut TimelineMixer) {
        let Self { tracks, layout } = self;
        let Layout::Slots(slots) = layout else {
            return;
        };
        if slots.separate == on {
            return;
        }
        slots.separate = on;
        if !on {
            for slot in 0..REPLAY_SLOTS {
                let Some(index) = slots.slots[slot].holder else {
                    continue;
                };
                if let Some(track) = tracks.iter().find(|t| t.index == index) {
                    slots.release(slot, track.planned.source);
                }
                mixer.set_output(index, None);
            }
        } else {
            // Returning sources first, so a newcomer never takes the former
            // slot of a source that is switched on in the same step.
            for returning in [true, false] {
                for track in tracks.iter() {
                    if slots.slot_of_track(track.index).is_some() {
                        continue;
                    }
                    let source = track.planned.source;
                    let has_former = slots
                        .slots
                        .iter()
                        .any(|s| s.holder.is_none() && s.last_source == Some(source));
                    if has_former != returning {
                        continue;
                    }
                    let Some(slot) = pick_slot(&slots.candidates(mixer), source) else {
                        continue;
                    };
                    let free = !mixer.output_in_use_by_other(slot, track.index);
                    let state = &mut slots.slots[slot];
                    state.holder = Some(track.index);
                    state.attached = free;
                    if free {
                        mixer.set_output(track.index, Some(slot));
                    }
                }
            }
        }
        self.settle(mixer);
    }

    /// Reports what ended and attaches what waited: a slot whose tail is
    /// rendered is released on the timeline, a source that took a slot behind
    /// a tail is attached to it and becomes its owner. Call after every
    /// rendering step (and it runs after every change). Cheap.
    pub fn settle(&mut self, mixer: &mut TimelineMixer) {
        let Self { tracks, layout } = self;
        let Layout::Slots(slots) = layout else {
            return;
        };
        let at = mixer.position_ticks();
        for slot in 0..REPLAY_SLOTS {
            let state = &mut slots.slots[slot];
            let holder = state
                .holder
                .and_then(|index| tracks.iter().find(|t| t.index == index));
            match holder {
                Some(track) => {
                    if !state.attached && !mixer.output_in_use_by_other(slot, track.index) {
                        mixer.set_output(track.index, Some(slot));
                        state.attached = true;
                    }
                    let owner = SlotOwner::of(track);
                    if state.attached && state.published.as_ref() != Some(&owner) {
                        state.published = Some(owner.clone());
                        slots.changes.push(SlotChange {
                            slot,
                            owner: Some(owner),
                            at,
                        });
                    }
                }
                None => {
                    if state.published.is_some() && !mixer.output_in_use(slot) {
                        state.published = None;
                        slots.changes.push(SlotChange {
                            slot,
                            owner: None,
                            at,
                        });
                    }
                }
            }
        }
    }

    /// [`Self::apply`] for the plan `next` with separate tracks `separate`:
    /// switching them off takes effect before the changes (nobody is given a
    /// slot), switching them on after (every running source, new ones
    /// included, gets one, returning sources their former slot).
    pub fn update(
        &mut self,
        next: &RoutingPlan,
        separate: bool,
        backend: &mut dyn TrackBackend,
        mixer: &mut TimelineMixer,
        gain_of: impl Fn(u32) -> f32,
        admit: impl Fn(&PlannedTrack) -> Result<(), String>,
    ) -> Change {
        if !separate {
            self.set_separate(false, mixer);
        }
        let change = self.apply(next, backend, mixer, gain_of, admit);
        if separate {
            self.set_separate(true, mixer);
        }
        change
    }

    /// Moves the running capture to `next`. `gain_of(source)` is the linear
    /// gain of a new mixer source; `admit` may refuse a track before it is
    /// started (e.g. its device is gone). Removals happen first, so a
    /// replaced stream of one source never runs twice at once (no doubled
    /// audio; the affected source alone has a short gap while the new stream
    /// opens). Stopped tracks keep their already captured tail; new tracks
    /// contribute from their first packet on, on the session's QPC timeline.
    /// With slots, new tracks claim one if separate tracks are on (see the
    /// module documentation); kept tracks never change slots.
    pub fn apply(
        &mut self,
        next: &RoutingPlan,
        backend: &mut dyn TrackBackend,
        mixer: &mut TimelineMixer,
        gain_of: impl Fn(u32) -> f32,
        admit: impl Fn(&PlannedTrack) -> Result<(), String>,
    ) -> Change {
        let running: Vec<PlannedTrack> = self.tracks.iter().map(|t| t.planned.clone()).collect();
        let diff = routing::diff(&running, next);
        let mut change = Change::default();
        for &position in diff.remove.iter().rev() {
            let track = self.tracks.remove(position);
            backend.remove_track(track.index);
            mixer.retire_source(track.index);
            if let Layout::Slots(slots) = &mut self.layout
                && let Some(slot) = slots.slot_of_track(track.index)
            {
                slots.release(slot, track.planned.source);
            }
            change.removed.push(track);
        }
        change.removed.reverse();
        for planned in diff.add {
            if let Err(reason) = admit(&planned) {
                change.failed.push((planned.source, reason));
                continue;
            }
            match backend.add_track(&planned) {
                Ok(index) => {
                    let track = LiveTrack { index, planned };
                    let output = match &mut self.layout {
                        Layout::Fixed(outputs) => {
                            outputs.iter().position(|s| *s == track.planned.source)
                        }
                        Layout::Slots(slots) => slots.claim(&track, mixer),
                    };
                    mixer.add_source(index, gain_of(track.planned.source), output);
                    self.tracks.push(track.clone());
                    change.added.push(track);
                }
                Err(error) => change.failed.push((planned.source, error.to_string())),
            }
        }
        // Plan order, so statuses and meters list sources predictably.
        self.tracks.sort_by_key(|t| {
            next.tracks
                .iter()
                .position(|p| *p == t.planned)
                .unwrap_or(usize::MAX)
        });
        self.settle(mixer);
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::plan;
    use crate::types::{
        AudioCapabilities, AudioSelection, MicrophoneChoice, ProcessTarget, SourceRequest,
        SourceRequestKind, TICKS_PER_SECOND,
    };

    const CAPS: AudioCapabilities = AudioCapabilities {
        process_loopback: true,
    };

    /// Fake capture engine: records starts/stops, hands out unique indexes,
    /// can refuse specific sources and refuses everything once stopped.
    #[derive(Default)]
    struct Fake {
        next: usize,
        running: Vec<(usize, PlannedTrack)>,
        started: Vec<usize>,
        stopped: Vec<usize>,
        refuse: Vec<u32>,
        shut_down: bool,
    }

    impl TrackBackend for Fake {
        fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
            if self.shut_down {
                return Err(AudioError::SourceUnavailable("capture stopped".into()));
            }
            if self.refuse.contains(&planned.source) {
                return Err(AudioError::Os("activation failed".into()));
            }
            let index = self.next;
            self.next += 1;
            self.running.push((index, planned.clone()));
            self.started.push(index);
            Ok(index)
        }

        fn remove_track(&mut self, index: usize) -> bool {
            let before = self.running.len();
            self.running.retain(|(i, _)| *i != index);
            self.stopped.push(index);
            before != self.running.len()
        }
    }

    fn desktop(id: u32) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Desktop { device: None },
        }
    }

    fn app(id: u32, exe: &str) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Process(ProcessTarget::Executable(exe.into())),
        }
    }

    fn mic(id: u32, choice: MicrophoneChoice) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Microphone(choice),
        }
    }

    fn routed(sources: Vec<SourceRequest>) -> RoutingPlan {
        plan(&AudioSelection { sources }, CAPS)
    }

    /// Starts a session like the recorder does: every planned track through
    /// the backend, one mixer source per track.
    fn session(
        initial: &RoutingPlan,
        separate: bool,
        fake: &mut Fake,
    ) -> (LiveRouting, TimelineMixer) {
        let tracks: Vec<LiveTrack> = initial
            .tracks
            .iter()
            .map(|p| LiveTrack {
                index: fake.add_track(p).unwrap(),
                planned: p.clone(),
            })
            .collect();
        let gains = vec![1.0; tracks.len()];
        let mixer = TimelineMixer::new(0, gains, separate);
        (LiveRouting::new(tracks, separate), mixer)
    }

    fn apply(
        live: &mut LiveRouting,
        next: &RoutingPlan,
        fake: &mut Fake,
        mixer: &mut TimelineMixer,
    ) -> Change {
        live.apply(next, fake, mixer, |_| 1.0, |_| Ok(()))
    }

    fn sources(live: &LiveRouting) -> Vec<u32> {
        live.tracks().iter().map(|t| t.planned.source).collect()
    }

    fn candidate(slot: usize, last: Option<u32>, released: u64, busy: bool) -> Candidate {
        Candidate {
            slot,
            last_source: last,
            released,
            busy,
        }
    }

    /// The slot choice: former slot, then never used, then released longest
    /// ago, slots that still carry a tail last, and nothing when full.
    #[test]
    fn pick_slot_follows_the_documented_order() {
        let free = [
            candidate(0, Some(7), 3, false),
            candidate(1, Some(8), 1, false),
            candidate(2, None, 0, false),
            candidate(3, Some(9), 2, false),
        ];
        assert_eq!(pick_slot(&free, 8), Some(1), "former slot");
        assert_eq!(pick_slot(&free, 5), Some(2), "never used first");
        let used = [free[0], free[1], free[3]];
        assert_eq!(pick_slot(&used, 5), Some(1), "released longest ago");
        let busy_oldest = [
            candidate(0, Some(7), 3, false),
            candidate(1, Some(8), 1, true),
        ];
        assert_eq!(
            pick_slot(&busy_oldest, 5),
            Some(0),
            "a tail is the last choice"
        );
        let only_busy = [candidate(1, Some(8), 1, true)];
        assert_eq!(pick_slot(&only_busy, 5), Some(1), "unavoidable reuse");
        assert_eq!(pick_slot(&only_busy, 8), Some(1));
        assert_eq!(pick_slot(&[], 5), None);
        // Several former slots: the most recently released one.
        let twice = [
            candidate(0, Some(5), 2, false),
            candidate(1, Some(5), 6, false),
        ];
        assert_eq!(pick_slot(&twice, 5), Some(1));
    }

    const MS: i64 = TICKS_PER_SECOND / 1000;

    /// Renders `[from, to)` ms and returns (stream, time, first sample).
    fn render(mixer: &mut TimelineMixer, to_ms: i64) -> Vec<(usize, i64, f32)> {
        let mut out = Vec::new();
        mixer
            .render_until(to_ms * MS, |stream, time, samples| {
                out.push((stream, time, samples[0]));
                Ok::<_, ()>(())
            })
            .unwrap();
        out
    }

    /// TEST E (Bug 2 regression): adding a source while the session runs
    /// starts exactly that capture and registers its mixer source; nothing
    /// else restarts.
    #[test]
    fn add_source_during_session_starts_only_that_track() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        let change = apply(
            &mut live,
            &routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]),
            &mut fake,
            &mut mixer,
        );
        assert_eq!(change.added.len(), 1);
        assert!(change.removed.is_empty());
        assert_eq!(fake.stopped, Vec::<usize>::new());
        assert_eq!(fake.started, [0, 1]);
        assert!(mixer.has_source(0) && mixer.has_source(1));
        assert_eq!(sources(&live), [1, 2]);
    }

    /// TEST F: removing a source stops only its capture and retires its
    /// mixer source after its tail.
    #[test]
    fn remove_source_during_session_stops_only_that_track() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(
            &routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]),
            false,
            &mut fake,
        );
        mixer.push(1, 0, 1, &[0.5; 480]);
        let change = apply(&mut live, &routed(vec![desktop(1)]), &mut fake, &mut mixer);
        assert_eq!(change.removed.len(), 1);
        assert_eq!(fake.stopped, [1]);
        assert_eq!(sources(&live), [1]);
        // The tail captured before the removal is still rendered...
        let out = render(&mut mixer, 10);
        assert_eq!(out[0], (0, 0, 0.5));
        // ...then the source is gone, the desktop stays.
        assert!(!mixer.has_source(1));
        assert!(mixer.has_source(0));
    }

    /// TEST G: disable then re-enable creates exactly one new worker and one
    /// mixer source; no duplicates.
    #[test]
    fn disable_and_re_enable_never_duplicates() {
        let mut fake = Fake::default();
        let both = routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]);
        let (mut live, mut mixer) = session(&both, false, &mut fake);
        apply(&mut live, &routed(vec![desktop(1)]), &mut fake, &mut mixer);
        apply(&mut live, &both, &mut fake, &mut mixer);
        apply(&mut live, &both, &mut fake, &mut mixer);
        assert_eq!(fake.running.len(), 2);
        assert_eq!(fake.started, [0, 1, 2]);
        assert_eq!(sources(&live), [1, 2]);
        render(&mut mixer, 50);
        assert!(!mixer.has_source(1));
        assert!(mixer.has_source(2));
    }

    /// TEST H: a changed process (or device) selection replaces that track.
    #[test]
    fn changed_process_selection_replaces_the_track() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![app(3, "Spotify.exe")]), false, &mut fake);
        let change = apply(
            &mut live,
            &routed(vec![app(3, "Discord.exe")]),
            &mut fake,
            &mut mixer,
        );
        assert_eq!(fake.stopped, [0]);
        assert_eq!(change.added.len(), 1);
        assert_eq!(
            fake.running[0].1.stream,
            crate::routing::StreamPlan::ProcessInclude(ProcessTarget::Executable(
                "Discord.exe".into()
            ))
        );
    }

    /// TEST I: adding a second separated app reshapes only the desktop
    /// remainder (exclusion -> composed); the first app keeps running.
    #[test]
    fn changed_exclusion_reconfigures_only_the_desktop() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(
            &routed(vec![desktop(1), app(2, "Spotify.exe")]),
            false,
            &mut fake,
        );
        let change = apply(
            &mut live,
            &routed(vec![
                desktop(1),
                app(2, "Spotify.exe"),
                app(3, "Discord.exe"),
            ]),
            &mut fake,
            &mut mixer,
        );
        // Old desktop (index 0) stopped; Spotify (index 1) untouched.
        assert_eq!(fake.stopped, [0]);
        assert_eq!(
            change
                .added
                .iter()
                .map(|t| t.planned.source)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert!(matches!(
            change.added[0].planned.stream,
            crate::routing::StreamPlan::DesktopRemainder { .. }
        ));
        assert_eq!(sources(&live), [1, 2, 3]);
    }

    /// TEST J / V: a source that fails to start is reported with its reason;
    /// the desktop and other sources keep running and no mixer source is
    /// registered for the failed one.
    #[test]
    fn activation_failure_is_reported_and_isolated() {
        let mut fake = Fake {
            refuse: vec![2, 3],
            ..Fake::default()
        };
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        let change = apply(
            &mut live,
            &routed(vec![
                desktop(1),
                app(2, "Spotify.exe"),
                app(3, "Discord.exe"),
            ]),
            &mut fake,
            &mut mixer,
        );
        assert_eq!(
            change.failed.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(change.failed[0].1.contains("activation failed"));
        // The desktop was reshaped (composed) and is running.
        assert_eq!(sources(&live), [1]);
        assert!(mixer.has_source(live.tracks()[0].index));
        let refused_by_admit = live.apply(
            &routed(vec![
                desktop(1),
                mic(4, MicrophoneChoice::Device("gone".into())),
            ]),
            &mut fake,
            &mut mixer,
            |_| 1.0,
            |p| {
                if p.source == 4 {
                    Err("Selected Capture audio device is unavailable.".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(refused_by_admit.failed.len(), 1);
        assert_eq!(fake.running.len(), 1);
    }

    /// TEST K: rapid add/remove/add; the latest configuration wins and no
    /// worker from an older one survives.
    #[test]
    fn rapid_updates_converge_on_the_latest() {
        let mut fake = Fake::default();
        let base = routed(vec![desktop(1)]);
        let with_mic = routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]);
        let (mut live, mut mixer) = session(&base, false, &mut fake);
        for _ in 0..10 {
            apply(&mut live, &with_mic, &mut fake, &mut mixer);
            apply(&mut live, &base, &mut fake, &mut mixer);
        }
        apply(&mut live, &with_mic, &mut fake, &mut mixer);
        assert_eq!(fake.running.len(), 2);
        assert_eq!(sources(&live), [1, 2]);
        let indexes: Vec<usize> = live.tracks().iter().map(|t| t.index).collect();
        assert_eq!(
            indexes,
            fake.running.iter().map(|(i, _)| *i).collect::<Vec<_>>()
        );
        render(&mut mixer, 50);
        // Only the two live sources remain in the mixer.
        let alive = (0..fake.next).filter(|i| mixer.has_source(*i)).count();
        assert_eq!(alive, 2);
    }

    /// TEST L / U: once the capture is shut down nothing new starts.
    #[test]
    fn nothing_starts_after_shutdown() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        fake.shut_down = true;
        let change = apply(
            &mut live,
            &routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]),
            &mut fake,
            &mut mixer,
        );
        assert!(change.added.is_empty());
        assert_eq!(change.failed.len(), 1);
        assert!(!mixer.has_source(1));
        assert_eq!(fake.running.len(), 1);
    }

    /// TEST O: many simultaneous sources keep distinct indexes and ids.
    #[test]
    fn many_sources_have_distinct_indexes() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        apply(
            &mut live,
            &routed(vec![
                desktop(1),
                app(2, "a.exe"),
                app(3, "b.exe"),
                app(4, "c.exe"),
                mic(5, MicrophoneChoice::Default),
            ]),
            &mut fake,
            &mut mixer,
        );
        let mut indexes: Vec<usize> = live.tracks().iter().map(|t| t.index).collect();
        indexes.sort_unstable();
        indexes.dedup();
        assert_eq!(indexes.len(), 5);
        let mut ids = sources(&live);
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4, 5]);
    }

    /// TEST P / Q / R / T: a source added mid-session joins at its own QPC
    /// position. Earlier output is not rewritten, the mix timeline keeps
    /// advancing without a reset or a shift, and existing sources keep their
    /// exact samples.
    #[test]
    fn added_source_joins_the_timeline_without_shifting_it() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        // 0..10 ms: desktop only.
        mixer.push(0, 0, 1, &[0.25; 480]);
        let before = render(&mut mixer, 10);
        assert_eq!(before, [(0, 0, 0.25)]);
        // Add a microphone; its first packet is captured at 20 ms.
        apply(
            &mut live,
            &routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]),
            &mut fake,
            &mut mixer,
        );
        let mic_index = live.tracks()[1].index;
        mixer.push(0, 10 * MS, 1, &[0.25; 960]);
        mixer.push(mic_index, 20 * MS, 1, &[0.5; 480]);
        let after = render(&mut mixer, 30);
        // Contiguous times after the change: 10 ms, 20 ms. No reset.
        assert_eq!(
            after.iter().map(|(_, t, _)| *t).collect::<Vec<_>>(),
            [10 * MS, 20 * MS]
        );
        // 10..20 ms: desktop alone (no fabricated microphone history).
        assert_eq!(after[0].2, 0.25);
        // 20..30 ms: desktop + microphone.
        assert_eq!(after[1].2, 0.75);
        assert_eq!(mixer.late_frames(), 0);
    }

    /// TEST S: gain of existing sources survives an unrelated change, and
    /// the new source gets its configured gain.
    #[test]
    fn gains_survive_live_changes() {
        let mut fake = Fake::default();
        let (mut live, mut mixer) = session(&routed(vec![desktop(1)]), false, &mut fake);
        mixer.set_gain(0, 0.5);
        render(&mut mixer, 10);
        live.apply(
            &routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]),
            &mut fake,
            &mut mixer,
            |source| if source == 2 { 0.0 } else { 1.0 },
            |_| Ok(()),
        );
        mixer.push(0, 10 * MS, 1, &[0.5; 480]);
        mixer.push(1, 10 * MS, 1, &[0.9; 480]);
        let out = render(&mut mixer, 20);
        // Desktop at 50 %, muted microphone contributes nothing.
        assert_eq!(out[0].2, 0.25);
    }

    /// Separate tracks: outputs are fixed at session start. A source that
    /// owned an output gets it back when re-enabled; a new source feeds the
    /// mix only; a removed source leaves its output silent.
    #[test]
    fn isolated_outputs_stay_owned_by_their_sources() {
        let mut fake = Fake::default();
        let start = routed(vec![desktop(1), mic(2, MicrophoneChoice::Default)]);
        let (mut live, mut mixer) = session(&start, true, &mut fake);
        assert_eq!(live.outputs(), 2);
        apply(&mut live, &routed(vec![desktop(1)]), &mut fake, &mut mixer);
        apply(
            &mut live,
            &routed(vec![desktop(1), app(3, "a.exe")]),
            &mut fake,
            &mut mixer,
        );
        assert_eq!(live.output_of(3), None);
        let app_index = live.tracks()[1].index;
        // The desktop was reshaped to exclude a.exe; find its new index.
        let desktop_index = live.tracks()[0].index;
        render(&mut mixer, 0);
        mixer.push(desktop_index, 0, 1, &[0.25; 480]);
        mixer.push(app_index, 0, 1, &[0.5; 480]);
        let out = render(&mut mixer, 10);
        // Mix = both, output 1 = desktop, output 2 (old mic) = silence.
        assert_eq!(out, [(0, 0, 0.75), (1, 0, 0.25), (2, 0, 0.0)]);
        // Re-enabling the microphone reclaims output 2.
        apply(
            &mut live,
            &routed(vec![
                desktop(1),
                app(3, "a.exe"),
                mic(2, MicrophoneChoice::Default),
            ]),
            &mut fake,
            &mut mixer,
        );
        assert_eq!(live.output_of(2), Some(1));
    }

    /// TEST C/D at the mixer level (Bug 1): with Spotify and Discord
    /// separated, the composed desktop track (several inputs) keeps
    /// rendering game audio next to the two app tracks.
    #[test]
    fn composed_desktop_keeps_rendering_next_to_two_apps() {
        let mut fake = Fake::default();
        let (live, mut mixer) = session(
            &routed(vec![
                desktop(1),
                app(2, "Spotify.exe"),
                app(3, "Discord.exe"),
            ]),
            true,
            &mut fake,
        );
        assert_eq!(sources(&live), [1, 2, 3]);
        // Desktop = game (input 10) + browser (input 11), both included.
        mixer.push_input(0, 10, 0, 1, &[0.1; 480]);
        mixer.push_input(0, 11, 0, 1, &[0.2; 480]);
        mixer.push(1, 0, 1, &[0.3; 480]);
        mixer.push(2, 0, 1, &[0.05; 480]);
        let out = render(&mut mixer, 10);
        let value = |stream: usize| out.iter().find(|(s, _, _)| *s == stream).unwrap().2;
        assert!((value(1) - 0.3).abs() < 1e-6, "desktop {}", value(1));
        assert!((value(2) - 0.3).abs() < 1e-6);
        assert!((value(3) - 0.05).abs() < 1e-6);
        assert!((value(0) - 0.65).abs() < 1e-6);
        assert_eq!(mixer.input_count(0), 2);
        // A part whose process exits is released once rendered.
        mixer.retire_input(0, 11);
        render(&mut mixer, 20);
        assert_eq!(mixer.input_count(0), 1);
    }
}
