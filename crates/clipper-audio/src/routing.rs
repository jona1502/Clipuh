//! Turns a user [`AudioSelection`] into non-overlapping capture streams.
//!
//! Windows offers three loopback shapes:
//! - endpoint loopback: the full render mix (contains every process),
//! - process loopback INCLUDE: one process tree,
//! - process loopback EXCLUDE: everything except ONE process tree.
//!
//! Tracks must be disjoint so separate tracks and the mixed output never
//! contain a signal twice. Hence:
//! - process sources: INCLUDE streams (need process loopback), one per root
//!   process of the application, because an application can run several
//!   independent instances (see [`crate::parts`]),
//! - desktop with no separately captured process: endpoint loopback, labelled
//!   "full mix",
//! - desktop with one or more separately captured processes: a remainder
//!   ([`StreamPlan::DesktopRemainder`]) that leaves out every root process of
//!   those applications and honours the selected output device. What it
//!   captures depends on what runs and is decided while capturing
//!   ([`crate::desktop::remainder_plan`]): the endpoint loopback while the one
//!   excluded application does not run, one EXCLUDE stream while it runs as
//!   one process tree, otherwise one INCLUDE stream per other process that
//!   owns an audio session (the Windows process loopback parameters take ONE
//!   target process id, so "everything except two" cannot be expressed), summed
//!   in the mixer. Subtracting signals is never attempted: loopback copies
//!   are not sample-aligned.
//! - microphones are independent devices, one track per distinct choice.
//!
//! A new instance of a separated application can be in both its own track and
//! the desktop remainder, or in neither, until the remainder's next poll (a
//! second, a quarter of a second while it captures the endpoint), as it was
//! before the remainder followed every instance.

use crate::types::{
    AudioCapabilities, AudioSelection, MicrophoneChoice, ProcessTarget, SourceRequestKind,
    TrackContent,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamPlan {
    /// Loopback of a render device (`None` = default, follows default changes).
    EndpointLoopback(Option<String>),
    /// Only this process tree. An executable has one stream per root
    /// process; a pid is a single stream.
    ProcessInclude(ProcessTarget),
    /// Everything except the process trees of these applications (one or
    /// more) on `device` (`None` follows the default). Audio that cannot be
    /// attributed to a separable process (see [`crate::desktop`]) is missing
    /// from this track and reported, never captured twice. Process loopback
    /// cannot be limited to a device, so a process that plays on several
    /// devices is captured from all of them whenever its audio is included.
    DesktopRemainder {
        excluded: Vec<ProcessTarget>,
        device: Option<String>,
    },
    Microphone(MicrophoneChoice),
}

impl StreamPlan {
    /// Needs WASAPI process loopback.
    pub fn needs_process_loopback(&self) -> bool {
        matches!(
            self,
            Self::ProcessInclude(_) | Self::DesktopRemainder { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedTrack {
    /// Mixer source id this track serves.
    pub source: u32,
    pub content: TrackContent,
    pub stream: StreamPlan,
}

impl PlannedTrack {
    /// Identifies what this source captures, for the timeline of an isolated
    /// track (see [`crate::live`]): the source id plus its kind and target.
    /// Two tracks with the same key are the same owner, whatever their
    /// labels say: every desktop shape of one source (full mix, without one
    /// application, without several) shares the key of its output device,
    /// while another application, microphone or device is another owner.
    /// Executable names compare case-insensitively like [`ProcessTarget`].
    pub fn owner_key(&self) -> String {
        let what = match &self.stream {
            StreamPlan::Microphone(MicrophoneChoice::Default) => "mic".to_owned(),
            StreamPlan::Microphone(MicrophoneChoice::Device(id)) => format!("mic:{id}"),
            StreamPlan::ProcessInclude(ProcessTarget::Pid(pid)) => format!("pid:{pid}"),
            StreamPlan::ProcessInclude(ProcessTarget::Executable(exe)) => {
                format!("app:{}", exe.to_ascii_lowercase())
            }
            StreamPlan::EndpointLoopback(device) | StreamPlan::DesktopRemainder { device, .. } => {
                match device {
                    None => "desktop".to_owned(),
                    Some(id) => format!("desktop:{id}"),
                }
            }
        };
        format!("{}:{what}", self.source)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutingWarning {
    /// Process loopback needs Windows 10 build 20348+ / Windows 11.
    ProcessLoopbackUnsupported,
    /// Same source selected more than once; recorded only once.
    Duplicate,
}

impl RoutingWarning {
    pub fn message(&self) -> &'static str {
        match self {
            Self::ProcessLoopbackUnsupported => {
                "Per-app audio needs Windows 11 (or Windows 10 build 20348+)."
            }
            Self::Duplicate => "This source is already recorded by another entry.",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingPlan {
    pub tracks: Vec<PlannedTrack>,
    /// `(source id, warning)`.
    pub warnings: Vec<(u32, RoutingWarning)>,
}

fn app_name(target: &ProcessTarget) -> String {
    match target {
        ProcessTarget::Executable(name) => name.clone(),
        ProcessTarget::Pid(pid) => format!("pid {pid}"),
    }
}

pub fn plan(selection: &AudioSelection, caps: AudioCapabilities) -> RoutingPlan {
    let mut out = RoutingPlan::default();

    // Pass 1: which process sources survive (they decide the desktop shape).
    let mut includes: Vec<&ProcessTarget> = Vec::new();
    let mut dropped: Vec<Option<RoutingWarning>> = vec![None; selection.sources.len()];
    for (i, source) in selection.sources.iter().enumerate() {
        if let SourceRequestKind::Process(target) = &source.kind {
            if !caps.process_loopback {
                dropped[i] = Some(RoutingWarning::ProcessLoopbackUnsupported);
            } else if includes.iter().any(|t| t.same_as(target)) {
                dropped[i] = Some(RoutingWarning::Duplicate);
            } else {
                includes.push(target);
            }
        }
    }

    // Pass 2: emit in selection order.
    let mut mics: Vec<&MicrophoneChoice> = Vec::new();
    let mut desktops: Vec<&Option<String>> = Vec::new();
    for (i, source) in selection.sources.iter().enumerate() {
        let id = source.id;
        if let Some(warning) = dropped[i].take() {
            out.warnings.push((id, warning));
            continue;
        }
        match &source.kind {
            SourceRequestKind::Process(target) => out.tracks.push(PlannedTrack {
                source: id,
                content: TrackContent::Application(app_name(target)),
                stream: StreamPlan::ProcessInclude(target.clone()),
            }),
            SourceRequestKind::Microphone(choice) => {
                if mics.contains(&choice) {
                    out.warnings.push((id, RoutingWarning::Duplicate));
                } else {
                    mics.push(choice);
                    out.tracks.push(PlannedTrack {
                        source: id,
                        content: TrackContent::Microphone,
                        stream: StreamPlan::Microphone(choice.clone()),
                    });
                }
            }
            SourceRequestKind::Desktop { device } => {
                // With includes present all desktops share one remainder, so
                // only the first counts; otherwise duplicates are same-device.
                if desktops.contains(&device) || (!desktops.is_empty() && !includes.is_empty()) {
                    out.warnings.push((id, RoutingWarning::Duplicate));
                    continue;
                }
                desktops.push(device);
                match includes.as_slice() {
                    [] => out.tracks.push(PlannedTrack {
                        source: id,
                        content: TrackContent::DesktopFull,
                        stream: StreamPlan::EndpointLoopback(device.clone()),
                    }),
                    [target] => out.tracks.push(PlannedTrack {
                        source: id,
                        content: TrackContent::DesktopExcluding(app_name(target)),
                        stream: StreamPlan::DesktopRemainder {
                            excluded: vec![(*target).clone()],
                            device: device.clone(),
                        },
                    }),
                    many => out.tracks.push(PlannedTrack {
                        source: id,
                        content: TrackContent::DesktopExcludingMany(
                            many.iter().map(|t| app_name(t)).collect(),
                        ),
                        stream: StreamPlan::DesktopRemainder {
                            excluded: many.iter().map(|t| (*t).clone()).collect(),
                            device: device.clone(),
                        },
                    }),
                }
            }
        }
    }
    out
}

/// How a running set of tracks becomes a new plan (live source changes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingDiff {
    /// Positions in `running` to stop.
    pub remove: Vec<usize>,
    /// Tracks of `next` to start, in plan order.
    pub add: Vec<PlannedTrack>,
}

/// Minimal change from `running` to `next`. A track survives only when its
/// source, content and stream are all unchanged, so it keeps capturing
/// without a gap; anything else (another device, another application, a
/// desktop whose exclusions changed) is stopped and started anew. Every
/// running track is matched at most once, so a duplicate can never survive.
pub fn diff(running: &[PlannedTrack], next: &RoutingPlan) -> RoutingDiff {
    let mut kept = vec![false; running.len()];
    let mut out = RoutingDiff::default();
    for track in &next.tracks {
        match running
            .iter()
            .enumerate()
            .find(|(i, r)| !kept[*i] && *r == track)
        {
            Some((i, _)) => kept[i] = true,
            None => out.add.push(track.clone()),
        }
    }
    out.remove = (0..running.len()).filter(|i| !kept[*i]).collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SourceRequest;

    const SUPPORTED: AudioCapabilities = AudioCapabilities {
        process_loopback: true,
    };
    const LEGACY: AudioCapabilities = AudioCapabilities {
        process_loopback: false,
    };

    fn exe(name: &str) -> ProcessTarget {
        ProcessTarget::Executable(name.into())
    }

    fn app(id: u32, name: &str) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Process(exe(name)),
        }
    }

    fn desktop(id: u32, device: Option<&str>) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Desktop {
                device: device.map(str::to_owned),
            },
        }
    }

    fn mic(id: u32, choice: MicrophoneChoice) -> SourceRequest {
        SourceRequest {
            id,
            kind: SourceRequestKind::Microphone(choice),
        }
    }

    fn sel(sources: Vec<SourceRequest>) -> AudioSelection {
        AudioSelection { sources }
    }

    fn contents(plan: &RoutingPlan) -> Vec<TrackContent> {
        plan.tracks.iter().map(|t| t.content.clone()).collect()
    }

    /// No two tracks may capture the same process: an INCLUDE target must not
    /// also be audible in a desktop track, and at most one desktop remainder
    /// exists when processes are included.
    fn assert_disjoint(plan: &RoutingPlan) {
        let includes: Vec<&ProcessTarget> = plan
            .tracks
            .iter()
            .filter_map(|t| match &t.stream {
                StreamPlan::ProcessInclude(target) => Some(target),
                _ => None,
            })
            .collect();
        let mut remainders = 0;
        for track in &plan.tracks {
            match &track.stream {
                StreamPlan::EndpointLoopback(_) => {
                    remainders += 1;
                    assert!(includes.is_empty(), "full mix overlaps {includes:?}")
                }
                StreamPlan::DesktopRemainder { excluded, .. } => {
                    remainders += 1;
                    assert!(!excluded.is_empty(), "remainder excluding nothing");
                    assert!(
                        includes.iter().all(|i| excluded.contains(i)),
                        "remainder excluding {excluded:?} overlaps {includes:?}"
                    )
                }
                _ => {}
            }
        }
        assert!(includes.is_empty() || remainders <= 1);
    }

    #[test]
    fn n_apps_keep_order_and_ids() {
        let plan = plan(
            &sel(vec![app(7, "a.exe"), app(3, "b.exe"), app(9, "c.exe")]),
            SUPPORTED,
        );
        assert_eq!(
            contents(&plan),
            [
                TrackContent::Application("a.exe".into()),
                TrackContent::Application("b.exe".into()),
                TrackContent::Application("c.exe".into())
            ]
        );
        assert_eq!(
            plan.tracks.iter().map(|t| t.source).collect::<Vec<_>>(),
            [7, 3, 9]
        );
        assert!(plan.warnings.is_empty());
        assert_disjoint(&plan);
    }

    #[test]
    fn multiple_distinct_mics_are_separate_tracks() {
        let plan = plan(
            &sel(vec![
                mic(1, MicrophoneChoice::Default),
                mic(2, MicrophoneChoice::Device("usb".into())),
            ]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 2);
        assert!(plan.warnings.is_empty());
    }

    #[test]
    fn duplicate_mic_warns_with_id() {
        let plan = plan(
            &sel(vec![
                mic(1, MicrophoneChoice::Default),
                mic(2, MicrophoneChoice::Default),
            ]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 1);
        assert_eq!(plan.warnings, [(2, RoutingWarning::Duplicate)]);
    }

    #[test]
    fn desktop_alone_is_an_honestly_labelled_full_mix() {
        let plan = plan(&sel(vec![desktop(4, Some("dev"))]), SUPPORTED);
        assert_eq!(
            plan.tracks,
            [PlannedTrack {
                source: 4,
                content: TrackContent::DesktopFull,
                stream: StreamPlan::EndpointLoopback(Some("dev".into())),
            }]
        );
        assert_eq!(TrackContent::DesktopFull.label(), "Desktop (full mix)");
    }

    #[test]
    fn desktop_and_one_app_use_exclusion() {
        let plan = plan(
            &sel(vec![desktop(1, None), app(2, "Discord.exe")]),
            SUPPORTED,
        );
        assert_eq!(
            contents(&plan),
            [
                TrackContent::DesktopExcluding("Discord.exe".into()),
                TrackContent::Application("Discord.exe".into())
            ]
        );
        assert_eq!(
            plan.tracks[0].stream,
            StreamPlan::DesktopRemainder {
                excluded: vec![exe("Discord.exe")],
                device: None
            }
        );
        assert_eq!(contents(&plan)[0].label(), "Desktop (without Discord.exe)");
        assert!(plan.warnings.is_empty());
        assert_disjoint(&plan);
    }

    /// Regression (Bug 1): Desktop + Spotify + Discord used to plan no
    /// desktop track at all (`DesktopRemainderUnavailable`), so everything
    /// else (game audio) was silently lost. Desktop must stay planned.
    #[test]
    fn desktop_and_two_apps_keeps_desktop_as_composite() {
        let plan = plan(
            &sel(vec![
                desktop(1, None),
                app(2, "Spotify.exe"),
                app(3, "Discord.exe"),
            ]),
            SUPPORTED,
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            contents(&plan),
            [
                TrackContent::DesktopExcludingMany(vec![
                    "Spotify.exe".into(),
                    "Discord.exe".into()
                ]),
                TrackContent::Application("Spotify.exe".into()),
                TrackContent::Application("Discord.exe".into()),
            ]
        );
        assert_eq!(
            plan.tracks[0].stream,
            StreamPlan::DesktopRemainder {
                excluded: vec![exe("Spotify.exe"), exe("Discord.exe")],
                device: None
            }
        );
        assert_eq!(
            contents(&plan)[0].label(),
            "Desktop (without Spotify.exe, Discord.exe)"
        );
        assert_disjoint(&plan);
    }

    /// Desktop + two apps + an unrelated app that is not separated: the
    /// unrelated one stays in the desktop remainder (not excluded).
    #[test]
    fn unseparated_apps_stay_in_the_desktop_remainder() {
        let plan = plan(
            &sel(vec![
                app(1, "a.exe"),
                desktop(2, None),
                app(3, "b.exe"),
                mic(4, MicrophoneChoice::Default),
            ]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 4);
        assert_eq!(
            plan.tracks[1].stream,
            StreamPlan::DesktopRemainder {
                excluded: vec![exe("a.exe"), exe("b.exe")],
                device: None
            }
        );
        assert_disjoint(&plan);
    }

    #[test]
    fn source_ids_never_collide_across_many_sources() {
        let plan = plan(
            &sel(vec![
                desktop(1, None),
                app(2, "a.exe"),
                app(3, "b.exe"),
                app(4, "c.exe"),
                mic(5, MicrophoneChoice::Default),
            ]),
            SUPPORTED,
        );
        let mut ids: Vec<u32> = plan.tracks.iter().map(|t| t.source).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), plan.tracks.len());
        assert_disjoint(&plan);
    }

    #[test]
    fn diff_keeps_unchanged_tracks_and_replaces_reshaped_desktop() {
        let before = plan(&sel(vec![desktop(1, None), app(2, "a.exe")]), SUPPORTED);
        let after = plan(
            &sel(vec![desktop(1, None), app(2, "a.exe"), app(3, "b.exe")]),
            SUPPORTED,
        );
        let d = diff(&before.tracks, &after);
        // The app track keeps running; the desktop changes shape.
        assert_eq!(d.remove, [0]);
        assert_eq!(d.add.iter().map(|t| t.source).collect::<Vec<_>>(), [1, 3]);
        assert!(matches!(
            d.add[0].stream,
            StreamPlan::DesktopRemainder { .. }
        ));
    }

    #[test]
    fn diff_of_identical_plans_is_empty_and_removal_stops_only_that_track() {
        let full = plan(
            &sel(vec![desktop(1, None), mic(2, MicrophoneChoice::Default)]),
            SUPPORTED,
        );
        assert_eq!(diff(&full.tracks, &full), RoutingDiff::default());
        let no_mic = plan(&sel(vec![desktop(1, None)]), SUPPORTED);
        assert_eq!(
            diff(&full.tracks, &no_mic),
            RoutingDiff {
                remove: vec![1],
                add: vec![]
            }
        );
    }

    #[test]
    fn diff_changed_device_restarts_only_that_source() {
        let a = plan(
            &sel(vec![desktop(1, None), mic(2, MicrophoneChoice::Default)]),
            SUPPORTED,
        );
        let b = plan(
            &sel(vec![
                desktop(1, None),
                mic(2, MicrophoneChoice::Device("usb".into())),
            ]),
            SUPPORTED,
        );
        let d = diff(&a.tracks, &b);
        assert_eq!(d.remove, [1]);
        assert_eq!(d.add.len(), 1);
        assert_eq!(d.add[0].source, 2);
    }

    #[test]
    fn second_desktop_with_includes_is_duplicate() {
        let plan = plan(
            &sel(vec![
                app(1, "a.exe"),
                desktop(2, None),
                desktop(3, Some("x")),
            ]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 2);
        assert_eq!(plan.warnings, [(3, RoutingWarning::Duplicate)]);
        assert_disjoint(&plan);
    }

    #[test]
    fn desktops_on_different_devices_without_apps_are_both_kept() {
        let plan = plan(
            &sel(vec![desktop(1, None), desktop(2, Some("x"))]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 2);
    }

    #[test]
    fn same_device_desktop_twice_is_duplicate() {
        let plan = plan(&sel(vec![desktop(1, None), desktop(2, None)]), SUPPORTED);
        assert_eq!(plan.tracks.len(), 1);
        assert_eq!(plan.warnings, [(2, RoutingWarning::Duplicate)]);
    }

    #[test]
    fn legacy_windows_drops_apps_and_keeps_full_mix() {
        let plan = plan(
            &sel(vec![app(1, "a.exe"), desktop(2, None), app(3, "b.exe")]),
            LEGACY,
        );
        assert_eq!(contents(&plan), [TrackContent::DesktopFull]);
        assert_eq!(
            plan.warnings,
            [
                (1, RoutingWarning::ProcessLoopbackUnsupported),
                (3, RoutingWarning::ProcessLoopbackUnsupported)
            ]
        );
        assert_disjoint(&plan);
    }

    #[test]
    fn duplicate_app_ignores_exe_case_and_keeps_first() {
        let plan = plan(
            &sel(vec![app(1, "Discord.exe"), app(2, "discord.exe")]),
            SUPPORTED,
        );
        assert_eq!(plan.tracks.len(), 1);
        assert_eq!(plan.tracks[0].source, 1);
        assert_eq!(plan.warnings, [(2, RoutingWarning::Duplicate)]);
    }

    #[test]
    fn pid_target_is_labelled_pid() {
        let plan = plan(
            &sel(vec![SourceRequest {
                id: 1,
                kind: SourceRequestKind::Process(ProcessTarget::Pid(42)),
            }]),
            SUPPORTED,
        );
        assert_eq!(
            contents(&plan),
            [TrackContent::Application("pid 42".into())]
        );
    }

    #[test]
    fn every_combination_is_disjoint() {
        for caps in [SUPPORTED, LEGACY] {
            for mask in 0..32u8 {
                let mut sources = Vec::new();
                if mask & 1 != 0 {
                    sources.push(app(1, "a.exe"));
                }
                if mask & 2 != 0 {
                    sources.push(app(2, "b.exe"));
                }
                if mask & 4 != 0 {
                    sources.push(desktop(3, None));
                }
                if mask & 8 != 0 {
                    sources.push(desktop(4, Some("x")));
                }
                if mask & 16 != 0 {
                    sources.push(mic(5, MicrophoneChoice::Default));
                }
                assert_disjoint(&plan(&sel(sources), caps));
            }
        }
    }

    /// The remainder honours the selected output device (EXCLUDE used to
    /// ignore it); without an excluded app the plan stays the plain
    /// endpoint loopback.
    #[test]
    fn the_selected_device_follows_into_the_remainder() {
        let remainder =
            |device: Option<&str>, excluded: Vec<ProcessTarget>| StreamPlan::DesktopRemainder {
                excluded,
                device: device.map(str::to_owned),
            };
        let one = plan(
            &sel(vec![desktop(1, Some("dev")), app(2, "Discord.exe")]),
            SUPPORTED,
        );
        assert_eq!(
            one.tracks[0].stream,
            remainder(Some("dev"), vec![exe("Discord.exe")])
        );
        assert_eq!(
            contents(&one)[0],
            TrackContent::DesktopExcluding("Discord.exe".into())
        );
        let two = plan(
            &sel(vec![
                desktop(1, Some("dev")),
                app(2, "a.exe"),
                app(3, "b.exe"),
            ]),
            SUPPORTED,
        );
        assert_eq!(
            two.tracks[0].stream,
            remainder(Some("dev"), vec![exe("a.exe"), exe("b.exe")])
        );
        let alone = plan(&sel(vec![desktop(1, Some("dev"))]), SUPPORTED);
        assert_eq!(
            alone.tracks[0].stream,
            StreamPlan::EndpointLoopback(Some("dev".into()))
        );
        for stream in [&one.tracks[0].stream, &two.tracks[0].stream] {
            assert!(stream.needs_process_loopback());
        }
        assert!(!alone.tracks[0].stream.needs_process_loopback());
    }

    #[test]
    fn pid_targets_are_excluded_by_pid() {
        let plan = plan(
            &sel(vec![
                desktop(1, None),
                SourceRequest {
                    id: 2,
                    kind: SourceRequestKind::Process(ProcessTarget::Pid(42)),
                },
            ]),
            SUPPORTED,
        );
        assert_eq!(
            plan.tracks[0].stream,
            StreamPlan::DesktopRemainder {
                excluded: vec![ProcessTarget::Pid(42)],
                device: None
            }
        );
        assert_eq!(
            plan.tracks[1].stream,
            StreamPlan::ProcessInclude(ProcessTarget::Pid(42))
        );
    }

    /// A changed output device or exclusion list restarts only the desktop
    /// track; an unrelated application keeps capturing.
    #[test]
    fn diff_changed_remainder_device_restarts_only_the_remainder() {
        let before = plan(
            &sel(vec![desktop(1, Some("a")), app(2, "x.exe")]),
            SUPPORTED,
        );
        let device = plan(
            &sel(vec![desktop(1, Some("b")), app(2, "x.exe")]),
            SUPPORTED,
        );
        let d = diff(&before.tracks, &device);
        assert_eq!((d.remove.as_slice(), d.add.len()), (&[0][..], 1));
        assert_eq!(d.add[0].source, 1);
        let exclusion = plan(
            &sel(vec![
                desktop(1, Some("a")),
                app(2, "x.exe"),
                app(3, "y.exe"),
            ]),
            SUPPORTED,
        );
        let d = diff(&before.tracks, &exclusion);
        assert_eq!(d.remove, [0]);
        assert_eq!(d.add.iter().map(|t| t.source).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(diff(&before.tracks, &before), RoutingDiff::default());
    }

    #[test]
    fn empty_selection_plans_nothing() {
        assert!(
            plan(&AudioSelection::default(), SUPPORTED)
                .tracks
                .is_empty()
        );
    }
}
