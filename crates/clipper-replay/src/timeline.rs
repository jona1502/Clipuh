//! Who owned a reserve audio track over time.
//!
//! The replay layout is fixed for a whole session (video, a mix and a few
//! reserve audio slots), but the audio source that feeds a slot changes while
//! it runs. The session records every change here, on the same session
//! timeline as the packets ([`Ticks`]); the exporter then asks, per audio
//! track, who owned it during the exact interval of the clip it writes
//! ([`TrackTimeline::resolve`]) and names the track accordingly, or leaves it
//! out when nobody did.
//!
//! Platform independent, no I/O. Cloning is O(1): the entries are shared
//! copy-on-write, so a snapshot can carry the timeline for free while the
//! session keeps recording changes.
//!
//! Bounds: consecutive changes at the same time collapse into one entry, a
//! change back to the previous owner removes the superfluous entry, and
//! [`TrackTimeline::prune`] drops everything older than the buffer. A track
//! keeps at most [`MAX_ENTRIES_PER_TRACK`] entries even without pruning (the
//! oldest two are merged, which only blurs time that is long gone).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::packet::Ticks;

/// Hard cap of entries kept for one track, see the module documentation.
pub const MAX_ENTRIES_PER_TRACK: usize = 1024;

/// Separator between the labels of several owners of one track.
const SEPARATOR: &str = " / ";

/// The source that feeds a track.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrackOwner {
    /// Identifies the source (its id plus what it captures). Two owners with
    /// the same key are the same owner, whatever their labels say.
    pub key: String,
    /// Display name written into the clip. May change under one key.
    pub label: String,
}

impl TrackOwner {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
        }
    }
}

/// What a track is during a range of time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackUse {
    /// The timeline has no entry for the track: keep the layout's label.
    Static,
    /// Nobody owned the track in the range: leave it out of the clip.
    Unused,
    /// Owners in order of first use, joined with " / " (empty when no owner
    /// has a label).
    Named(String),
}

#[derive(Clone, Debug)]
struct Entry {
    at: Ticks,
    owner: Option<Arc<TrackOwner>>,
}

fn same_owner(a: &Option<Arc<TrackOwner>>, b: &Option<Arc<TrackOwner>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
        _ => false,
    }
}

/// Ownership history of the audio tracks of one replay session.
#[derive(Clone, Debug, Default)]
pub struct TrackTimeline {
    tracks: Arc<BTreeMap<u8, Vec<Entry>>>,
}

impl TrackTimeline {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when no track has any entry (every track keeps its layout label).
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// Entries kept for `track` (0 for a track without any).
    pub fn entry_count(&self, track: u8) -> usize {
        self.tracks.get(&track).map_or(0, Vec::len)
    }

    /// From `at` on, `track` belongs to `owner`, or is unused for `None`.
    ///
    /// Setting the owner the track already has changes nothing (a different
    /// label under the same key is recorded, so ranges before it keep the
    /// old one). A time before the track's last entry is clamped to it, and
    /// an owner set at the time of the last entry replaces it.
    pub fn set(&mut self, track: u8, at: Ticks, owner: Option<TrackOwner>) {
        let owner = owner.map(Arc::new);
        let current = self.tracks.get(&track).and_then(|list| list.last());
        let at = current.map_or(at, |last| at.max(last.at));
        if current.is_some_and(|last| same_owner(&last.owner, &owner)) {
            return;
        }
        let list = Arc::make_mut(&mut self.tracks).entry(track).or_default();
        if list.last().is_some_and(|last| last.at == at) {
            list.pop();
        }
        // After replacing, the new owner may equal the one before it.
        if list
            .last()
            .is_none_or(|last| !same_owner(&last.owner, &owner))
        {
            list.push(Entry { at, owner });
        }
        if list.len() > MAX_ENTRIES_PER_TRACK {
            // Merge the oldest two: the second one's owner extends back over
            // the first one's time.
            list.remove(0);
            list[0].at = Ticks::MIN;
        }
    }

    /// Who owned `track` in the half-open range `[start, end)`. An empty
    /// range answers for the instant `start`.
    pub fn resolve(&self, track: u8, start: Ticks, end: Ticks) -> TrackUse {
        let Some(list) = self.tracks.get(&track) else {
            return TrackUse::Static;
        };
        // First entry that starts after `start`; the one before it is in
        // effect at `start`.
        let first = list.partition_point(|entry| entry.at <= start);
        let mut owners: Vec<&Arc<TrackOwner>> = Vec::new();
        let in_range = list[first..].iter().take_while(|entry| entry.at < end);
        let in_effect = first.checked_sub(1).map(|index| &list[index]);
        for entry in in_effect.into_iter().chain(in_range) {
            if let Some(owner) = &entry.owner {
                owners.push(owner);
            }
        }
        // Distinct keys in order of first use, each with its latest label.
        let mut keys: Vec<&str> = Vec::new();
        let mut labels: Vec<&str> = Vec::new();
        for owner in owners {
            match keys.iter().position(|key| *key == owner.key) {
                Some(index) => labels[index] = &owner.label,
                None => {
                    keys.push(&owner.key);
                    labels.push(&owner.label);
                }
            }
        }
        if keys.is_empty() {
            return TrackUse::Unused;
        }
        // Equal texts once; owners without a visible label add nothing (all of
        // them without one gives the empty name, the muxer's generic one).
        let mut names: Vec<&str> = Vec::new();
        for label in labels {
            if !label.trim().is_empty() && !names.contains(&label) {
                names.push(label);
            }
        }
        TrackUse::Named(names.join(SEPARATOR))
    }

    /// Drops what can no longer affect a range starting at or after
    /// `before`. The entry in effect at `before` stays, so a track that once
    /// had entries never turns back into [`TrackUse::Static`].
    pub fn prune(&mut self, before: Ticks) {
        let stale = |list: &Vec<Entry>| list.partition_point(|entry| entry.at <= before);
        if self.tracks.values().all(|list| stale(list) <= 1) {
            return;
        }
        for list in Arc::make_mut(&mut self.tracks).values_mut() {
            let drop = stale(list).saturating_sub(1);
            list.drain(..drop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(key: &str, label: &str) -> Option<TrackOwner> {
        Some(TrackOwner::new(key, label))
    }

    fn named(text: &str) -> TrackUse {
        TrackUse::Named(text.to_owned())
    }

    #[test]
    fn empty_timeline_is_static_for_every_track_and_range() {
        let timeline = TrackTimeline::new();
        assert!(timeline.is_empty());
        assert_eq!(timeline.resolve(2, 0, 100), TrackUse::Static);
        assert_eq!(timeline.resolve(200, -5, 5), TrackUse::Static);
        assert_eq!(timeline.resolve(2, 7, 7), TrackUse::Static);
    }

    #[test]
    fn explicit_none_makes_a_track_unused_not_static() {
        let mut timeline = TrackTimeline::new();
        timeline.set(1, 0, None);
        assert_eq!(timeline.resolve(1, 0, 100), TrackUse::Unused);
        // Other tracks are untouched.
        assert_eq!(timeline.resolve(2, 0, 100), TrackUse::Static);
    }

    #[test]
    fn single_owner_names_the_track() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 10, owner("1:desktop", "Desktop"));
        assert_eq!(timeline.resolve(2, 10, 50), named("Desktop"));
        assert_eq!(timeline.resolve(2, 500, 900), named("Desktop"));
        // Entries exist, nobody owned the track before the first one.
        assert_eq!(timeline.resolve(2, 0, 10), TrackUse::Unused);
    }

    #[test]
    fn range_is_half_open_at_both_ends() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 100, owner("b", "B"));
        timeline.set(2, 200, None);
        // B starts exactly at the end of the range: not part of it.
        assert_eq!(timeline.resolve(2, 0, 100), named("A"));
        assert_eq!(timeline.resolve(2, 0, 101), named("A / B"));
        // A ends exactly at the start of the range: not part of it.
        assert_eq!(timeline.resolve(2, 100, 200), named("B"));
        assert_eq!(timeline.resolve(2, 99, 200), named("A / B"));
        // Released exactly at the start: unused in the range.
        assert_eq!(timeline.resolve(2, 200, 300), TrackUse::Unused);
        assert_eq!(timeline.resolve(2, 199, 300), named("B"));
    }

    #[test]
    fn owner_released_before_the_start_is_not_listed() {
        let mut timeline = TrackTimeline::new();
        timeline.set(3, 0, owner("a", "A"));
        timeline.set(3, 40, None);
        timeline.set(3, 90, owner("b", "B"));
        assert_eq!(timeline.resolve(3, 50, 80), TrackUse::Unused);
        assert_eq!(timeline.resolve(3, 50, 120), named("B"));
    }

    #[test]
    fn returning_owner_is_listed_once_in_order_of_first_use() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 20, owner("a", "A"));
        timeline.set(2, 30, None);
        timeline.set(2, 40, owner("b", "B"));
        assert_eq!(timeline.resolve(2, 0, 100), named("A / B"));
        assert_eq!(timeline.resolve(2, 15, 100), named("B / A"));
    }

    #[test]
    fn label_change_under_one_key_is_not_a_new_owner() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "Old"));
        timeline.set(2, 10, owner("a", "New"));
        assert_eq!(timeline.resolve(2, 0, 10), named("Old"));
        // Latest label inside the range wins, the owner appears once.
        assert_eq!(timeline.resolve(2, 0, 20), named("New"));
        assert_eq!(timeline.resolve(2, 10, 20), named("New"));
    }

    #[test]
    fn latest_label_applies_to_the_first_position() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A1"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 20, owner("a", "A2"));
        assert_eq!(timeline.resolve(2, 0, 30), named("A2 / B"));
    }

    #[test]
    fn equal_label_texts_are_not_repeated() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("1:app:chrome", "Chrome"));
        timeline.set(2, 10, owner("2:app:chrome", "Chrome"));
        timeline.set(2, 20, owner("3:app:edge", "Edge"));
        assert_eq!(timeline.resolve(2, 0, 30), named("Chrome / Edge"));
    }

    #[test]
    fn label_with_separator_text_is_kept_verbatim() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "Discord / Spotify"));
        assert_eq!(timeline.resolve(2, 0, 10), named("Discord / Spotify"));
    }

    #[test]
    fn empty_labels_never_leave_a_dangling_separator() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", ""));
        // An owner without a label still owns the track (it is not unused);
        // the muxer picks a generic name for the empty text.
        assert_eq!(timeline.resolve(2, 0, 10), named(""));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 20, owner("c", "  "));
        assert_eq!(timeline.resolve(2, 0, 30), named("B"));
        assert_eq!(timeline.resolve(2, 20, 30), named(""));
    }

    #[test]
    fn same_owner_again_changes_nothing() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        let before = timeline.clone();
        timeline.set(2, 50, owner("a", "A"));
        assert_eq!(timeline.entry_count(2), 1);
        assert!(Arc::ptr_eq(&timeline.tracks, &before.tracks));
        timeline.set(1, 5, None);
        timeline.set(1, 9, None);
        assert_eq!(timeline.entry_count(1), 1);
    }

    #[test]
    fn last_owner_set_at_the_same_time_wins() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 10, owner("a", "A"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 10, owner("c", "C"));
        assert_eq!(timeline.entry_count(2), 1);
        assert_eq!(timeline.resolve(2, 0, 100), named("C"));
        timeline.set(2, 10, None);
        assert_eq!(timeline.resolve(2, 0, 100), TrackUse::Unused);
    }

    #[test]
    fn same_time_change_back_leaves_no_redundant_entry() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 10, owner("a", "A"));
        assert_eq!(timeline.entry_count(2), 1);
        assert_eq!(timeline.resolve(2, 0, 100), named("A"));
    }

    #[test]
    fn out_of_order_time_is_clamped_to_the_last_entry() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 100, owner("a", "A"));
        timeline.set(2, 40, owner("b", "B"));
        assert_eq!(timeline.entry_count(2), 1);
        assert_eq!(timeline.resolve(2, 0, 99), TrackUse::Unused);
        assert_eq!(timeline.resolve(2, 100, 200), named("B"));
        // Later times still append.
        timeline.set(2, 150, owner("c", "C"));
        assert_eq!(timeline.resolve(2, 100, 200), named("B / C"));
    }

    #[test]
    fn tracks_are_independent() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(3, 0, owner("b", "B"));
        timeline.set(2, 10, None);
        assert_eq!(timeline.resolve(2, 20, 30), TrackUse::Unused);
        assert_eq!(timeline.resolve(3, 20, 30), named("B"));
    }

    #[test]
    fn empty_range_answers_for_its_start() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, None);
        assert_eq!(timeline.resolve(2, 5, 5), named("A"));
        assert_eq!(timeline.resolve(2, 10, 10), TrackUse::Unused);
        assert_eq!(timeline.resolve(2, 20, 5), TrackUse::Unused);
    }

    #[test]
    fn prune_keeps_the_entry_in_effect_and_answers_the_same() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.set(2, 20, owner("c", "C"));
        timeline.set(2, 30, owner("d", "D"));
        let before = timeline.clone();
        timeline.prune(25);
        assert_eq!(timeline.entry_count(2), 2);
        for (start, end) in [(25, 40), (25, 26), (30, 31), (31, 90), (26, 29)] {
            assert_eq!(
                timeline.resolve(2, start, end),
                before.resolve(2, start, end),
                "{start}..{end}"
            );
        }
        // Exactly at an entry: that entry is the one in effect.
        timeline.prune(30);
        assert_eq!(timeline.entry_count(2), 1);
        assert_eq!(timeline.resolve(2, 30, 40), named("D"));
    }

    #[test]
    fn prune_before_the_first_entry_changes_nothing() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 50, owner("a", "A"));
        timeline.prune(10);
        assert_eq!(timeline.entry_count(2), 1);
    }

    #[test]
    fn pruned_track_never_turns_back_into_static() {
        let mut timeline = TrackTimeline::new();
        timeline.set(1, 0, None);
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, None);
        timeline.prune(1_000_000);
        assert!(!timeline.is_empty());
        assert_eq!(timeline.resolve(1, 1_000_000, 2_000_000), TrackUse::Unused);
        assert_eq!(timeline.resolve(2, 1_000_000, 2_000_000), TrackUse::Unused);
        assert_eq!(timeline.entry_count(1), 1);
        assert_eq!(timeline.entry_count(2), 1);
        // An owner set after pruning is found as usual.
        timeline.set(2, 2_000_000, owner("b", "B"));
        assert_eq!(timeline.resolve(2, 1_000_000, 3_000_000), named("B"));
    }

    #[test]
    fn prune_is_idempotent_and_ignores_far_past_times() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, 0, owner("a", "A"));
        timeline.set(2, 10, owner("b", "B"));
        timeline.prune(5);
        timeline.prune(5);
        timeline.prune(-100);
        assert_eq!(timeline.entry_count(2), 2);
    }

    #[test]
    fn thousands_of_rapid_changes_stay_bounded_when_pruned() {
        let mut timeline = TrackTimeline::new();
        let window = 1_000;
        let mut peak = 0;
        for step in 0..50_000i64 {
            let key = if step % 2 == 0 { "a" } else { "b" };
            timeline.set(2, step * 10, owner(key, key));
            if step % 100 == 0 {
                timeline.prune(step * 10 - window);
            }
            peak = peak.max(timeline.entry_count(2));
        }
        // A window of 1000 ticks holds at most 100 changes (+ slack for the
        // prune interval and the entry in effect).
        assert!(peak <= 300, "peak {peak}");
        assert_eq!(timeline.resolve(2, 499_000, 500_000), named("a / b"));
    }

    #[test]
    fn unpruned_history_has_a_hard_cap() {
        let mut timeline = TrackTimeline::new();
        for step in 0..10_000i64 {
            let key = if step % 2 == 0 { "a" } else { "b" };
            timeline.set(2, step, owner(key, key));
        }
        assert!(timeline.entry_count(2) <= MAX_ENTRIES_PER_TRACK);
        // The recent past is exact.
        assert_eq!(timeline.resolve(2, 9_998, 9_999), named("a"));
        assert_eq!(timeline.resolve(2, 9_999, 10_000), named("b"));
        assert_eq!(timeline.resolve(2, 9_990, 10_000), named("a / b"));
    }

    #[test]
    fn clone_shares_storage_until_either_side_changes() {
        let mut timeline = TrackTimeline::new();
        for step in 0..500i64 {
            timeline.set(2, step, owner(&format!("k{step}"), "x"));
        }
        let snapshot = timeline.clone();
        assert!(Arc::ptr_eq(&timeline.tracks, &snapshot.tracks));
        timeline.set(2, 1_000, owner("late", "Late"));
        assert!(!Arc::ptr_eq(&timeline.tracks, &snapshot.tracks));
        // The snapshot is unaffected by the later change.
        assert_eq!(snapshot.entry_count(2), 500);
        assert_eq!(snapshot.resolve(2, 900, 2_000), named("x"));
        assert_eq!(timeline.resolve(2, 900, 2_000), named("x / Late"));
    }

    #[test]
    fn extreme_times_do_not_overflow() {
        let mut timeline = TrackTimeline::new();
        timeline.set(2, Ticks::MIN, owner("a", "A"));
        timeline.set(2, Ticks::MAX, owner("b", "B"));
        assert_eq!(timeline.resolve(2, Ticks::MIN, Ticks::MAX), named("A"));
        assert_eq!(timeline.resolve(2, 0, Ticks::MAX), named("A"));
        assert_eq!(timeline.resolve(2, Ticks::MAX, Ticks::MAX), named("B"));
        timeline.prune(Ticks::MAX);
        assert_eq!(timeline.entry_count(2), 1);
    }
}
