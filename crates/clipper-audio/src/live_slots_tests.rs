//! Slot assignment of a replay session ([`LiveRouting::replay`]), driven with
//! a fake capture backend and the real [`TimelineMixer`]: sequences of
//! changes, the live toggle, tails of removed sources, failures, and a long
//! seeded random run that checks the invariants after every step.

use crate::live::{
    Change, LiveRouting, LiveTrack, REPLAY_SLOTS, SlotChange, SlotOwner, TrackBackend,
};
use crate::mixer::TimelineMixer;
use crate::routing::{PlannedTrack, RoutingPlan, plan};
use crate::types::{
    AudioCapabilities, AudioError, AudioSelection, MicrophoneChoice, ProcessTarget, SourceRequest,
    SourceRequestKind, TICKS_PER_SECOND,
};

const MS: i64 = TICKS_PER_SECOND / 1000;
const CAPS: AudioCapabilities = AudioCapabilities {
    process_loopback: true,
};

/// Fake capture engine: unique indexes, can refuse sources.
#[derive(Default)]
struct Fake {
    next: usize,
    running: Vec<(usize, PlannedTrack)>,
    started: Vec<usize>,
    stopped: Vec<usize>,
    refuse: Vec<u32>,
}

impl TrackBackend for Fake {
    fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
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

fn desktop_on(id: u32, device: &str) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Desktop {
            device: Some(device.into()),
        },
    }
}

fn app(id: u32, exe: &str) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Process(ProcessTarget::Executable(exe.into())),
    }
}

fn mic(id: u32) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Microphone(MicrophoneChoice::Default),
    }
}

fn routed(sources: &[SourceRequest]) -> RoutingPlan {
    plan(
        &AudioSelection {
            sources: sources.to_vec(),
        },
        CAPS,
    )
}

/// A session: fake capture, the routing under test, a real mixer with the
/// replay's isolated outputs, and every slot change the routing reported.
struct Rig {
    fake: Fake,
    live: LiveRouting,
    mixer: TimelineMixer,
    log: Vec<SlotChange>,
    /// Source request per running track, to feed audio.
    separate: bool,
}

impl Rig {
    fn start(sources: &[SourceRequest], separate: bool) -> Self {
        let mut fake = Fake::default();
        let tracks: Vec<LiveTrack> = routed(sources)
            .tracks
            .iter()
            .map(|p| LiveTrack {
                index: fake.add_track(p).unwrap(),
                planned: p.clone(),
            })
            .collect();
        let mut live = LiveRouting::replay(tracks, separate);
        let mut mixer = TimelineMixer::with_outputs(0, live.outputs());
        for track in live.tracks() {
            mixer.add_source(track.index, 1.0, live.output_of(track.planned.source));
        }
        let log = live.take_changes();
        Self {
            fake,
            live,
            mixer,
            log,
            separate,
        }
    }

    fn update(&mut self, sources: &[SourceRequest], separate: bool) -> Change {
        self.separate = separate;
        let change = self.live.update(
            &routed(sources),
            separate,
            &mut self.fake,
            &mut self.mixer,
            |_| 1.0,
            |_| Ok(()),
        );
        self.log.extend(self.live.take_changes());
        change
    }

    fn set_separate(&mut self, on: bool) {
        self.separate = on;
        self.live.set_separate(on, &mut self.mixer);
        self.log.extend(self.live.take_changes());
    }

    /// Renders `ms` of session time and lets the routing notice what ended.
    fn run(&mut self, ms: i64) {
        let end = self.mixer.position_ticks() + ms * MS;
        self.mixer
            .render_until(end, |_, _, _| Ok::<_, ()>(()))
            .unwrap();
        self.live.settle(&mut self.mixer);
        self.log.extend(self.live.take_changes());
    }

    fn slot_of(&self, source: u32) -> Option<usize> {
        self.live.output_of(source)
    }

    fn index_of(&self, source: u32) -> usize {
        self.live
            .tracks()
            .iter()
            .find(|t| t.planned.source == source)
            .unwrap()
            .index
    }

    fn changes_of(&self, slot: usize) -> Vec<(i64, Option<u32>)> {
        self.log
            .iter()
            .filter(|c| c.slot == slot)
            .map(|c| (c.at, c.owner.as_ref().map(|o| o.source)))
            .collect()
    }
}

fn owner_in(log: &[SlotChange], slot: usize, at: i64) -> Option<&SlotOwner> {
    log.iter()
        .rfind(|c| c.slot == slot && c.at <= at)
        .and_then(|c| c.owner.as_ref())
}

fn slots_of(rig: &Rig, sources: &[u32]) -> Vec<Option<usize>> {
    sources.iter().map(|s| rig.slot_of(*s)).collect()
}

#[test]
fn start_assigns_slots_in_plan_order_and_reports_them_at_time_zero() {
    let rig = Rig::start(&[desktop(1), mic(2), app(3, "a.exe")], true);
    assert_eq!(slots_of(&rig, &[1, 2, 3]), [Some(0), Some(1), Some(2)]);
    assert_eq!(rig.live.outputs(), REPLAY_SLOTS);
    assert_eq!(rig.changes_of(0), [(0, Some(1))]);
    assert_eq!(rig.changes_of(1), [(0, Some(2))]);
    assert_eq!(rig.changes_of(2), [(0, Some(3))]);
    // The mixer agrees with the routing.
    for track in rig.live.tracks() {
        assert_eq!(
            rig.mixer.output_of(track.index),
            rig.live.output_of(track.planned.source)
        );
    }
    let owner = owner_in(&rig.log, 2, 0).unwrap();
    assert_eq!(owner.label, "a.exe");
    assert!(owner.key.starts_with("3:"), "{}", owner.key);
}

#[test]
fn without_separate_tracks_no_slot_is_owned() {
    let mut rig = Rig::start(&[desktop(1), mic(2)], false);
    assert_eq!(slots_of(&rig, &[1, 2]), [None, None]);
    assert!(rig.log.is_empty());
    rig.update(&[desktop(1), mic(2), app(3, "a.exe")], false);
    rig.run(50);
    assert_eq!(slots_of(&rig, &[1, 3]), [None, None]);
    assert!(rig.log.is_empty());
    for track in rig.live.tracks() {
        assert_eq!(rig.mixer.output_of(track.index), None);
    }
}

#[test]
fn a_new_source_takes_a_never_used_slot_before_a_released_one() {
    let mut rig = Rig::start(&[desktop(1), mic(2)], true);
    rig.update(&[desktop(1)], true);
    rig.run(100);
    assert_eq!(
        rig.changes_of(1),
        [(0, Some(2)), (rig.log_time(1, 1), None)]
    );
    rig.update(&[desktop(1), app(3, "a.exe")], true);
    // Slot 2 was never used; slot 1 was released a moment ago.
    // (The desktop is reshaped (excluding a.exe): it keeps slot 0.)
    assert_eq!(slots_of(&rig, &[1, 3]), [Some(0), Some(2)]);
}

impl Rig {
    /// Session time of the `n`th change of `slot`.
    fn log_time(&self, slot: usize, n: usize) -> i64 {
        self.log
            .iter()
            .filter(|c| c.slot == slot)
            .nth(n)
            .unwrap()
            .at
    }
}

#[test]
fn when_all_slots_were_used_the_one_released_longest_ago_is_taken() {
    let sources = [mic(1), mic_device(2), mic_device(3), mic_device(4)];
    let mut rig = Rig::start(&sources, true);
    assert_eq!(
        slots_of(&rig, &[1, 2, 3, 4]),
        [Some(0), Some(1), Some(2), Some(3)]
    );
    // Release slot 2 first, then slot 0.
    rig.update(&[mic(1), mic_device(2), mic_device(4)], true);
    rig.run(100);
    rig.update(&[mic_device(2), mic_device(4)], true);
    rig.run(100);
    rig.update(&[mic_device(2), mic_device(4), mic_device(9)], true);
    assert_eq!(rig.slot_of(9), Some(2), "released longest ago");
    rig.run(100);
}

fn mic_device(id: u32) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Microphone(MicrophoneChoice::Device(format!("mic-{id}"))),
    }
}

#[test]
fn a_returning_source_takes_its_former_slot_if_it_is_free() {
    let sources = [mic(1), mic_device(2), mic_device(3)];
    let mut rig = Rig::start(&sources, true);
    rig.update(&[mic(1), mic_device(3)], true);
    rig.run(100);
    // A newcomer takes the never used slot, not the former one of source 2.
    rig.update(&[mic(1), mic_device(3), mic_device(5)], true);
    assert_eq!(rig.slot_of(5), Some(3));
    rig.update(&[mic(1), mic_device(3), mic_device(5), mic_device(2)], true);
    assert_eq!(
        rig.slot_of(2),
        Some(1),
        "the returning source's former slot"
    );
    // The former slot is taken by someone else meanwhile: another one is used.
    rig.update(&[mic(1), mic_device(3), mic_device(5)], true);
    rig.run(100);
    rig.update(&[mic(1), mic_device(3), mic_device(5), mic_device(6)], true);
    assert_eq!(rig.slot_of(6), Some(1), "the only free slot");
    rig.update(&[mic_device(3), mic_device(5), mic_device(6)], true);
    rig.run(100);
    rig.update(
        &[mic_device(3), mic_device(5), mic_device(6), mic_device(2)],
        true,
    );
    assert_eq!(
        rig.slot_of(2),
        Some(0),
        "former slot taken, the free one is used"
    );
    assert_eq!(slots_of(&rig, &[3, 5, 6]), [Some(2), Some(3), Some(1)]);
}

#[test]
fn a_kept_track_never_changes_its_slot() {
    let mut rig = Rig::start(&[mic(1), mic_device(2), mic_device(3)], true);
    let before = slots_of(&rig, &[1, 2, 3]);
    let index = rig.index_of(3);
    rig.update(&[mic(1), mic_device(2), mic_device(3), mic_device(4)], true);
    rig.run(50);
    rig.update(&[mic_device(2), mic_device(3), mic_device(4)], true);
    rig.run(50);
    assert_eq!(rig.index_of(3), index, "never restarted");
    assert_eq!(slots_of(&rig, &[2, 3]), before[1..]);
}

/// Pushes `value` (left) and `value * ratio` (right) for source `index` over
/// `[from_ms, to_ms)`; the ratio identifies the source in an isolated output.
fn feed(rig: &mut Rig, index: usize, ratio: f32, from_ms: i64, to_ms: i64) {
    for ms in (from_ms..to_ms).step_by(10) {
        let packet: Vec<f32> = (0..480).flat_map(|_| [0.1, 0.1 * ratio]).collect();
        rig.mixer.push(index, ms * MS, 2, &packet);
    }
}

/// Renders up to `end_ms` and returns, per isolated block of `slot`, its
/// start and its first frame.
fn render_slot(rig: &mut Rig, slot: usize, end_ms: i64) -> Vec<(i64, [f32; 2])> {
    let mut out = Vec::new();
    rig.mixer
        .render_until(end_ms * MS, |stream, time, samples| {
            if stream == slot + 1 {
                out.push((time, [samples[0], samples[1]]));
            }
            Ok::<_, ()>(())
        })
        .unwrap();
    rig.live.settle(&mut rig.mixer);
    rig.log.extend(rig.live.take_changes());
    out
}

/// Four slots in use and one source is replaced: the new source cannot take
/// another slot, so it gets the released one only after the old source's
/// tail was rendered. The tail is neither cut off nor mixed into the new
/// owner, and the log (the timeline) covers it.
#[test]
fn replacing_a_source_with_all_slots_taken_defers_the_new_owner_behind_the_tail() {
    let sources = [mic(1), mic_device(2), mic_device(3), mic_device(4)];
    let mut rig = Rig::start(&sources, true);
    let (a, b) = (rig.index_of(2), rig.index_of(1));
    // 100 ms of audio of source 2 (ratio 2), 100 ms of source 1.
    feed(&mut rig, a, 2.0, 0, 100);
    feed(&mut rig, b, 1.0, 0, 100);
    rig.run(30);
    // Source 2 is removed while 70 ms of its audio are still to be rendered.
    rig.update(&[mic(1), mic_device(3), mic_device(4), mic_device(9)], true);
    assert_eq!(rig.slot_of(9), Some(1), "the only released slot");
    let e = rig.index_of(9);
    assert_eq!(rig.mixer.output_of(e), None, "not attached behind the tail");
    assert_eq!(rig.log_len(1), 1, "still owned by the old source");
    feed(&mut rig, e, 9.0, 30, 160);
    // Rendered in steps like the recorder does, so the new owner is attached
    // as soon as the tail is gone.
    let mut blocks = Vec::new();
    for end in (40..=160).step_by(10) {
        blocks.extend(render_slot(&mut rig, 1, end));
    }
    // Slot 1 carried the old source up to its last sample, then the new one.
    let (old, new): (Vec<_>, Vec<_>) = blocks.iter().partition(|(t, _)| *t < 100 * MS);
    assert!(
        old.iter().all(|(_, f)| (f[1] / f[0] - 2.0).abs() < 1e-3),
        "{old:?}"
    );
    assert_eq!(old.len(), 7, "the 70 ms tail was rendered, not cut off");
    // After the tail only silence and then the new source, never a sum.
    for (_, f) in &new {
        let nine = f[0] > 0.0 && (f[1] / f[0] - 9.0).abs() < 1e-2;
        assert!(nine || f[0] == 0.0 || f[0] < 0.1, "{f:?}");
    }
    assert!(
        new.iter().any(|(_, f)| f[0] > 0.0),
        "the new owner is heard"
    );
    // The timeline: old owner until the tail was gone, then the new one.
    let changes = rig.changes_of(1);
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[1].1, Some(9));
    assert!(changes[1].0 >= 100 * MS, "not before the old tail ends");
    assert_eq!(rig.mixer.output_of(e), Some(1));
}

impl Rig {
    fn log_len(&self, slot: usize) -> usize {
        self.log.iter().filter(|c| c.slot == slot).count()
    }
}

#[test]
fn a_removed_source_frees_its_slot_only_after_its_tail_and_the_timeline_says_so() {
    let mut rig = Rig::start(&[mic(1), mic_device(2)], true);
    let b = rig.index_of(2);
    feed(&mut rig, b, 2.0, 0, 50);
    rig.run(20);
    rig.update(&[mic(1)], true);
    // Removed but 30 ms of its tail are still to render: still owned.
    assert_eq!(rig.slot_of(2), None);
    assert_eq!(rig.log_len(1), 1);
    rig.run(10);
    assert_eq!(rig.log_len(1), 1);
    rig.run(100);
    let changes = rig.changes_of(1);
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[1].1, None);
    assert!(changes[1].0 >= 50 * MS, "{changes:?}");
}

#[test]
fn off_and_on_moves_the_outputs_without_restarting_capture() {
    let mut rig = Rig::start(&[desktop(1), mic(2), app(3, "a.exe")], true);
    let indexes: Vec<usize> = rig.live.tracks().iter().map(|t| t.index).collect();
    for (i, &index) in indexes.iter().enumerate() {
        feed(&mut rig, index, 1.0 + i as f32, 0, 400);
    }
    rig.run(30);
    let before = slots_of(&rig, &[1, 2, 3]);
    rig.set_separate(false);
    assert_eq!(slots_of(&rig, &[1, 2, 3]), [None, None, None]);
    for &index in &indexes {
        assert_eq!(rig.mixer.output_of(index), None);
    }
    rig.run(50);
    // Every slot was released after its fade-out.
    for slot in 0..3 {
        let changes = rig.changes_of(slot);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[1].1, None);
        assert!(changes[1].0 > 30 * MS);
        assert!(!rig.mixer.output_in_use(slot));
    }
    rig.set_separate(true);
    assert_eq!(slots_of(&rig, &[1, 2, 3]), before, "former slots are back");
    rig.run(50);
    for slot in 0..3 {
        assert_eq!(rig.changes_of(slot).len(), 3);
    }
    // Capture was never touched, the mixer sources were never replaced.
    assert_eq!(rig.fake.started, indexes);
    assert!(rig.fake.stopped.is_empty());
    let kept: Vec<usize> = rig.live.tracks().iter().map(|t| t.index).collect();
    assert_eq!(kept, indexes);
    assert!(indexes.iter().all(|i| rig.mixer.has_received(*i)));
}

#[test]
fn switching_off_and_on_again_at_once_keeps_every_slot() {
    let mut rig = Rig::start(&[desktop(1), mic(2)], true);
    rig.run(30);
    rig.set_separate(false);
    rig.set_separate(true);
    assert_eq!(slots_of(&rig, &[1, 2]), [Some(0), Some(1)]);
    rig.run(50);
    // Nothing was published in between: the owners never changed.
    assert_eq!(rig.changes_of(0).len(), 1);
    assert_eq!(rig.changes_of(1).len(), 1);
}

#[test]
fn switching_on_gives_returning_sources_their_slots_before_newcomers() {
    let mut rig = Rig::start(&[mic(1), mic_device(2)], true);
    rig.run(30);
    rig.set_separate(false);
    rig.run(50);
    // While off, a newcomer joins; source 2 is first in plan order again.
    rig.update(&[mic_device(7), mic(1), mic_device(2)], false);
    rig.run(10);
    rig.update(&[mic_device(7), mic(1), mic_device(2)], true);
    assert_eq!(rig.slot_of(1), Some(0));
    assert_eq!(rig.slot_of(2), Some(1));
    assert_eq!(rig.slot_of(7), Some(2));
}

#[test]
fn a_failed_add_keeps_no_slot_and_no_owner() {
    let mut rig = Rig::start(&[mic(1)], true);
    rig.fake.refuse.push(2);
    let change = rig.update(&[mic(1), mic_device(2)], true);
    assert_eq!(change.failed.len(), 1);
    assert_eq!(rig.slot_of(2), None);
    rig.run(50);
    assert_eq!(rig.log_len(1), 0);
    // The slot is still free for the next source.
    rig.update(&[mic(1), mic_device(3)], true);
    assert_eq!(rig.slot_of(3), Some(1));
    rig.run(10);
    assert_eq!(rig.changes_of(1), [(rig.log_time(1, 0), Some(3))]);
}

#[test]
fn retargeting_keeps_the_slot_with_a_new_owner_key_after_the_tail() {
    let mut rig = Rig::start(&[mic(1), app(2, "a.exe")], true);
    let old = rig.index_of(2);
    feed(&mut rig, old, 3.0, 0, 60);
    rig.run(20);
    let old_owner = owner_in(&rig.log, 1, 0).unwrap().clone();
    rig.update(&[mic(1), app(2, "b.exe")], true);
    assert_eq!(rig.slot_of(2), Some(1), "same source, same slot");
    let new = rig.index_of(2);
    assert_ne!(new, old);
    assert_eq!(rig.mixer.output_of(new), None, "behind the old tail");
    feed(&mut rig, new, 4.0, 20, 120);
    rig.run(100);
    assert_eq!(rig.mixer.output_of(new), Some(1));
    let changes = rig.changes_of(1);
    assert_eq!(changes.len(), 2, "{changes:?}");
    let new_owner = owner_in(&rig.log, 1, 500 * MS).unwrap();
    assert_ne!(new_owner.key, old_owner.key, "retargeting is a new owner");
    assert_eq!(new_owner.source, 2);
    assert_eq!(new_owner.label, "b.exe");
    assert!(
        changes[1].0 >= 60 * MS,
        "the old tail stays with the old owner"
    );
}

#[test]
fn desktop_variants_keep_one_key_and_one_slot() {
    let mut rig = Rig::start(&[desktop(1), mic(2)], true);
    let key = owner_in(&rig.log, 0, 0).unwrap().key.clone();
    let label = owner_in(&rig.log, 0, 0).unwrap().label.clone();
    assert_eq!(label, "Desktop (full mix)");
    rig.update(&[desktop(1), mic(2), app(3, "a.exe")], true);
    rig.run(100);
    rig.update(
        &[desktop(1), mic(2), app(3, "a.exe"), app(4, "b.exe")],
        true,
    );
    rig.run(100);
    rig.update(&[desktop(1), mic(2)], true);
    rig.run(100);
    assert_eq!(rig.slot_of(1), Some(0));
    let owners: Vec<&SlotOwner> = rig
        .log
        .iter()
        .filter(|c| c.slot == 0)
        .filter_map(|c| c.owner.as_ref())
        .collect();
    assert!(owners.len() >= 4, "the label changes are recorded");
    assert!(
        owners.iter().all(|o| o.key == key),
        "one key for all variants"
    );
    assert!(owners.iter().any(|o| o.label == "Desktop (without a.exe)"));
    assert!(
        owners
            .iter()
            .any(|o| o.label == "Desktop (without a.exe, b.exe)")
    );
    assert_eq!(owners.last().unwrap().label, "Desktop (full mix)");
}

#[test]
fn a_device_change_restarts_the_track_but_keeps_the_slot() {
    let mut rig = Rig::start(&[mic(1), desktop_on(2, "dev-a")], true);
    rig.update(&[mic(1), desktop_on(2, "dev-b")], true);
    assert_eq!(rig.slot_of(2), Some(1));
    rig.run(100);
    assert_eq!(rig.slot_of(1), Some(0));
    assert_eq!(rig.fake.stopped.len(), 1);
    let owners: Vec<_> = rig
        .log
        .iter()
        .filter(|c| c.slot == 1)
        .filter_map(|c| c.owner.as_ref())
        .collect();
    assert_eq!(owners.len(), 2);
    assert_ne!(
        owners[0].key, owners[1].key,
        "another device is what it captures"
    );
    assert_eq!(owners[0].label, owners[1].label);
}

#[test]
fn removing_and_re_adding_in_one_step_never_doubles_the_tail() {
    let mut rig = Rig::start(&[mic(1), mic_device(2)], true);
    let old = rig.index_of(2);
    feed(&mut rig, old, 2.0, 0, 80);
    rig.run(20);
    // Off and on in one go for the same source: a restart (new index).
    rig.update(&[mic(1)], true);
    rig.update(&[mic(1), mic_device(2)], true);
    assert_eq!(rig.slot_of(2), Some(1));
    let new = rig.index_of(2);
    feed(&mut rig, new, 2.0, 20, 140);
    let blocks = render_slot(&mut rig, 1, 140);
    // Never louder than a single source (0.1): no doubled tail.
    assert!(blocks.iter().all(|(_, f)| f[0] <= 0.1 + 1e-4), "{blocks:?}");
}

// ----------------------------------------------------------------- random --

/// xorshift64*: a fixed seed makes the run reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Source ids 1..=8; each id is one of a few kinds so retargets, desktop
/// reshapes and plain restarts all happen.
fn request(id: u32, variant: usize) -> SourceRequest {
    match (id % 4, variant % 3) {
        (0, _) => mic_device(id),
        (1, 0) => app(id, "one.exe"),
        (1, _) => app(id, "uno.exe"),
        (2, 0) => desktop(id),
        (2, 1) => desktop_on(id, "dev-a"),
        (2, _) => desktop_on(id, "dev-b"),
        (_, 0) => app(id, "three.exe"),
        (_, _) => app(id, "tres.exe"),
    }
}

#[test]
fn a_thousand_random_changes_keep_every_invariant() {
    let mut rng = Rng(0x00C0_FFEE_5EED_1234);
    let mut rig = Rig::start(&[], true);
    let mut wanted: Vec<(u32, usize)> = Vec::new();
    // Per running mixer source: next millisecond to feed and its ratio.
    let mut fed: Vec<(usize, i64)> = Vec::new();
    let mut shift_ms = 0_i64;
    let mut checked_blocks = 0_usize;
    let mut separate = true;
    for step in 0..1100 {
        let before: Vec<(usize, Option<usize>)> = rig
            .live
            .tracks()
            .iter()
            .map(|t| (t.index, rig.live.output_of(t.planned.source)))
            .collect();
        let mut toggled = false;
        match rng.below(10) {
            0..=2 => {
                // Add a source (at most four).
                let id = 1 + rng.below(8) as u32;
                if wanted.len() < 4 && !wanted.iter().any(|(i, _)| *i == id) {
                    wanted.push((id, rng.below(3)));
                }
            }
            3..=4 if !wanted.is_empty() => {
                wanted.remove(rng.below(wanted.len()));
            }
            5 if !wanted.is_empty() => {
                let at = rng.below(wanted.len());
                wanted[at].1 = rng.below(3);
            }
            6 => {
                separate = !separate;
                toggled = true;
            }
            7 => {
                // The next start of a random source fails.
                rig.fake.refuse.clear();
                if rng.below(2) == 0 {
                    rig.fake.refuse.push(1 + rng.below(8) as u32);
                }
            }
            8 => {
                // A skipped stall: the session clock moves, the output not.
                let shift = 1 + rng.below(500) as i64;
                rig.mixer.rebase(shift * MS);
                shift_ms += shift;
            }
            _ => {}
        }
        let sources: Vec<SourceRequest> = wanted.iter().map(|(i, v)| request(*i, *v)).collect();
        if toggled && rng.below(2) == 0 {
            rig.set_separate(separate);
            rig.update(&sources, separate);
        } else {
            rig.update(&sources, separate);
        }
        // Newly started tracks begin feeding at the output position.
        let position_ms = rig.mixer.position_ticks() / MS;
        for track in rig.live.tracks() {
            if !fed.iter().any(|(i, _)| *i == track.index) {
                fed.push((track.index, position_ms));
            }
        }
        fed.retain(|(i, _)| rig.live.tracks().iter().any(|t| t.index == *i));

        // A kept track never moves (unless the live toggle did it).
        if !toggled {
            for (index, slot) in &before {
                if let Some(track) = rig.live.tracks().iter().find(|t| t.index == *index) {
                    assert_eq!(
                        rig.live.output_of(track.planned.source),
                        *slot,
                        "step {step}: kept track {index} moved"
                    );
                }
            }
        }
        check_static_invariants(&rig, step);

        // Feed the running sources a little ahead and render a few ms.
        let advance = 1 + rng.below(25) as i64;
        let target_ms = rig.mixer.position_ticks() / MS + advance;
        for (index, from) in &mut fed {
            let ratio = ratio_of(&rig, *index);
            let start = (*from).max(rig.mixer.position_ticks() / MS);
            let upto = target_ms + 20;
            for ms in (start..upto).step_by(1) {
                let packet: Vec<f32> = (0..48).flat_map(|_| [0.1, 0.1 * ratio]).collect();
                rig.mixer.push(*index, (ms + shift_ms) * MS, 2, &packet);
            }
            *from = upto.max(*from);
        }
        let mut blocks = Vec::new();
        rig.mixer
            .render_until((target_ms + shift_ms) * MS, |stream, time, samples| {
                if stream > 0 {
                    blocks.push((stream - 1, time, [samples[0], samples[1]]));
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        rig.live.settle(&mut rig.mixer);
        rig.log.extend(rig.live.take_changes());
        for (slot, time, frame) in blocks {
            if frame[0] == 0.0 {
                continue;
            }
            checked_blocks += 1;
            // One source only: its ratio identifies it, and the timeline owns
            // the slot for that source at that time (tails included).
            let ratio = frame[1] / frame[0];
            let source = rig
                .sources_by_ratio(ratio)
                .unwrap_or_else(|| panic!("step {step}: slot {slot} mixes sources: {frame:?}"));
            assert_eq!(
                owner_in(&rig.log, slot, time).map(|o| o.source),
                Some(source),
                "step {step}: slot {slot} at {time} carries source {source} but the timeline disagrees"
            );
            assert!(
                frame[0] <= 0.1 + 1e-4,
                "step {step}: doubled signal {frame:?}"
            );
        }
        assert_eq!(rig.mixer.late_frames(), 0, "step {step}");

        if step % 7 == 0 {
            // Let every tail and fade end, then compare timeline and mixer.
            let mut drained = 0;
            while drained < 3 {
                let end = rig.mixer.position_ticks() + 400 * MS;
                for (index, from) in &mut fed {
                    let ratio = ratio_of(&rig, *index);
                    let start = (*from).max(rig.mixer.position_ticks() / MS);
                    let upto = end / MS + 20;
                    for ms in (start..upto).step_by(1) {
                        let packet: Vec<f32> = (0..48).flat_map(|_| [0.1, 0.1 * ratio]).collect();
                        rig.mixer.push(*index, (ms + shift_ms) * MS, 2, &packet);
                    }
                    *from = upto.max(*from);
                }
                rig.mixer
                    .render_until(end + shift_ms * MS, |_, _, _| Ok::<_, ()>(()))
                    .unwrap();
                rig.live.settle(&mut rig.mixer);
                rig.log.extend(rig.live.take_changes());
                drained += 1;
            }
            check_settled(&rig, step);
        }
    }
    assert!(
        checked_blocks > 2000,
        "the run exercised audio: {checked_blocks}"
    );
    assert!(rig.log.len() > 200, "{} changes", rig.log.len());
}

fn ratio_of(rig: &Rig, index: usize) -> f32 {
    let source = rig
        .live
        .tracks()
        .iter()
        .find(|t| t.index == index)
        .map_or(1, |t| t.planned.source);
    1.0 + source as f32
}

impl Rig {
    /// The source whose feed ratio is `ratio` (ids 1..=8, ratio id + 1).
    fn sources_by_ratio(&self, ratio: f32) -> Option<u32> {
        (1..=8_u32).find(|id| (ratio - (1.0 + *id as f32)).abs() < 2e-3)
    }
}

/// Invariants that hold after every single step.
fn check_static_invariants(rig: &Rig, step: usize) {
    let mut used = Vec::new();
    for track in rig.live.tracks() {
        if let Some(slot) = rig.live.output_of(track.planned.source) {
            assert!(slot < REPLAY_SLOTS, "step {step}");
            assert!(!used.contains(&slot), "step {step}: slot {slot} shared");
            used.push(slot);
        }
    }
    // Source ids are unique among the running tracks.
    let mut ids: Vec<u32> = rig.live.tracks().iter().map(|t| t.planned.source).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), rig.live.tracks().len(), "step {step}");
    // Capture and routing agree on what runs.
    let mut running: Vec<usize> = rig.fake.running.iter().map(|(i, _)| *i).collect();
    let mut tracks: Vec<usize> = rig.live.tracks().iter().map(|t| t.index).collect();
    running.sort_unstable();
    tracks.sort_unstable();
    assert_eq!(running, tracks, "step {step}");
    // Log times never go backwards per slot.
    for slot in 0..REPLAY_SLOTS {
        let times: Vec<i64> = rig
            .log
            .iter()
            .filter(|c| c.slot == slot)
            .map(|c| c.at)
            .collect();
        assert!(
            times.windows(2).all(|w| w[0] <= w[1]),
            "step {step}: {times:?}"
        );
    }
}

/// Invariants of a settled session: timeline, routing and mixer agree.
fn check_settled(rig: &Rig, step: usize) {
    let now = rig.mixer.position_ticks();
    for slot in 0..REPLAY_SLOTS {
        let logged = owner_in(&rig.log, slot, now).map(|o| o.source);
        let holder = rig
            .live
            .tracks()
            .iter()
            .find(|t| rig.live.output_of(t.planned.source) == Some(slot));
        match holder {
            Some(track) => {
                assert_eq!(
                    logged,
                    Some(track.planned.source),
                    "step {step} slot {slot}"
                );
                assert_eq!(
                    rig.mixer.output_of(track.index),
                    Some(slot),
                    "step {step} slot {slot}: mixer disagrees"
                );
                let owner = owner_in(&rig.log, slot, now).unwrap();
                assert_eq!(owner.key, track.planned.owner_key(), "step {step}");
                assert_eq!(owner.label, track.planned.content.label(), "step {step}");
            }
            None => {
                assert_eq!(logged, None, "step {step}: unused slot {slot} has an owner");
                assert!(!rig.mixer.output_in_use(slot), "step {step}: slot {slot}");
            }
        }
    }
    for track in rig.live.tracks() {
        assert_eq!(
            rig.mixer.output_of(track.index),
            rig.live.output_of(track.planned.source),
            "step {step}"
        );
    }
    // With separate tracks every running source owns a slot.
    if rig.live.separate() {
        assert!(
            rig.live
                .tracks()
                .iter()
                .all(|t| rig.live.output_of(t.planned.source).is_some()),
            "step {step}"
        );
    }
    // Without separate tracks nothing is owned.
    if !rig.live.separate() {
        assert!(
            rig.live
                .tracks()
                .iter()
                .all(|t| rig.live.output_of(t.planned.source).is_none())
        );
    }
}
