//! Which processes the process-loopback streams of an application source and
//! of the desktop remainder capture.
//!
//! Applications: an application can run several independent instances (a
//! browser per profile, a launcher and a game). Its source captures one
//! `INCLUDE_TARGET_PROCESS_TREE` stream per ROOT process: an instance of the
//! executable without another instance above it ([`roots_of_exe`]); the tree of
//! a root contains its nested instances. At most [`MAX_PARTS`] roots are
//! captured, the rest is reported, never dropped silently ([`app_parts`]).
//!
//! Desktop remainder ([`remainder_plan`]): "everything except these
//! applications on this device". WASAPI process loopback
//! (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) takes ONE `TargetProcessId`:
//! `EXCLUDE_TARGET_PROCESS_TREE` can leave out one process tree, never two, and
//! it is system-wide, it cannot honour an output device. So the remainder
//! is
//! - the endpoint loopback of the device while its one excluded application
//!   does not run (the remainder is the full mix then),
//! - one EXCLUDE stream while that application runs as exactly one root and
//!   no device is selected,
//! - otherwise (two or more roots or applications, or a selected device while
//!   the application runs) composed the other way round: one INCLUDE stream per
//!   process that owns an audio session on the device and is not separated,
//!   summed in the mixer. ALL roots of ALL excluded applications are left
//!   out, the same set the application sources include. No signal is
//!   subtracted, so nothing depends on sample alignment of independent
//!   loopback copies. Process loopback cannot be limited to a device: a
//!   process that plays on several devices is captured from all of them.
//!
//! This module decides (pure, platform independent, unit tested); the worker
//! in [`crate::parts`] polls the process table and runs the streams, the
//! Windows backend enumerates audio sessions.
//!
//! Rules of the composition, all conservative towards "never record a
//! separated app twice":
//! - a session process inside an excluded tree (itself, or any ancestor,
//!   matches an excluded target) is skipped: that audio has its own track;
//! - a session process whose own process tree contains an excluded process
//!   cannot be included (its INCLUDE stream would carry the excluded app
//!   too) and is reported as `unseparable`: that audio is missing from the
//!   desktop track instead of being duplicated;
//! - a process whose ancestor is already included is covered by that tree;
//! - the Windows system sounds session has no capturable process (pid 0) and
//!   is reported as `unseparable`;
//! - at most [`MAX_PARTS`] streams; the rest is reported.
//!
//! Assumption (verify on hardware): Windows resolves "process tree" from the
//! parent process ids that the process table reports.

use crate::parts::PartKind;
use crate::types::ProcessTarget;

/// Upper bound of the streams of one track (instances of an application, or
/// the processes of a composed desktop remainder).
pub const MAX_PARTS: usize = 16;

/// Label used for the Windows system sounds session (pid 0).
pub const SYSTEM_SOUNDS: &str = "Windows system sounds";

/// One row of the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent: u32,
    /// Executable file name, e.g. `"Spotify.exe"`.
    pub exe: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composition {
    /// Process ids to capture with INCLUDE_TARGET_PROCESS_TREE, ascending.
    pub include: Vec<u32>,
    /// Audio that cannot be part of the desktop track without duplicating a
    /// separated application, by executable name (sorted, deduplicated).
    pub unseparable: Vec<String>,
}

struct Table<'a> {
    processes: &'a [ProcessEntry],
}

impl<'a> Table<'a> {
    fn get(&self, pid: u32) -> Option<&'a ProcessEntry> {
        self.processes.iter().find(|p| p.pid == pid)
    }

    /// Strict ancestors of `pid`, nearest first. Stops at a missing parent,
    /// a self-parent (idle/system) or a cycle (pid reuse), bounded by the
    /// table size.
    fn ancestors(&self, pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut current = pid;
        while out.len() < self.processes.len() {
            let Some(entry) = self.get(current) else {
                break;
            };
            let parent = entry.parent;
            if parent == current || parent == pid || out.contains(&parent) {
                break;
            }
            if self.get(parent).is_none() {
                break;
            }
            out.push(parent);
            current = parent;
        }
        out
    }
}

fn matches(entry: &ProcessEntry, target: &ProcessTarget) -> bool {
    match target {
        ProcessTarget::Pid(pid) => entry.pid == *pid,
        ProcessTarget::Executable(name) => entry.exe.eq_ignore_ascii_case(name),
    }
}

fn is_target(entry: &ProcessEntry, excluded: &[ProcessTarget]) -> bool {
    excluded.iter().any(|t| matches(entry, t))
}

/// Decides the per-process streams of a desktop remainder that leaves out
/// `excluded`. `session_pids`: process ids of the audio sessions on the
/// render endpoints (`0` for the system sounds session).
pub fn compose(
    processes: &[ProcessEntry],
    session_pids: &[u32],
    excluded: &[ProcessTarget],
) -> Composition {
    let table = Table { processes };
    let mut unseparable: Vec<String> = Vec::new();
    let in_excluded_tree = |pid: u32| {
        table.get(pid).is_some_and(|e| is_target(e, excluded))
            || table
                .ancestors(pid)
                .into_iter()
                .any(|a| table.get(a).is_some_and(|e| is_target(e, excluded)))
    };
    let excluded_pids: Vec<u32> = processes
        .iter()
        .filter(|p| is_target(p, excluded))
        .map(|p| p.pid)
        .collect();

    let mut candidates: Vec<u32> = Vec::new();
    for &pid in session_pids {
        if candidates.contains(&pid) {
            continue;
        }
        if pid == 0 {
            if !unseparable.iter().any(|n| n == SYSTEM_SOUNDS) {
                unseparable.push(SYSTEM_SOUNDS.to_owned());
            }
            continue;
        }
        // Exited since the session was listed: nothing to capture.
        let Some(entry) = table.get(pid) else {
            continue;
        };
        if in_excluded_tree(pid) {
            continue;
        }
        // Its tree would carry a separated app as well.
        if excluded_pids
            .iter()
            .any(|&x| table.ancestors(x).contains(&pid))
        {
            unseparable.push(entry.exe.clone());
            continue;
        }
        candidates.push(pid);
    }

    // A candidate under another candidate is already in that tree. A mutual
    // "ancestry" (pid reuse made a cycle) covers neither: both stay.
    let mut include: Vec<u32> = candidates
        .iter()
        .copied()
        .filter(|&pid| {
            !table
                .ancestors(pid)
                .iter()
                .any(|&a| candidates.contains(&a) && !table.ancestors(a).contains(&pid))
        })
        .collect();
    include.sort_unstable();
    if include.len() > MAX_PARTS {
        for pid in include.split_off(MAX_PARTS) {
            if let Some(entry) = table.get(pid) {
                unseparable.push(entry.exe.clone());
            }
        }
    }
    unseparable.sort_by_key(|n| n.to_lowercase());
    unseparable.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    Composition {
        include,
        unseparable,
    }
}

/// Parts to stop and start when the wanted set changes from `running` to
/// `wanted`: `(stop, start)`.
pub fn part_changes<T: PartialEq + Clone>(running: &[T], wanted: &[T]) -> (Vec<T>, Vec<T>) {
    let stop = running
        .iter()
        .filter(|p| !wanted.contains(p))
        .cloned()
        .collect();
    let start = wanted
        .iter()
        .filter(|p| !running.contains(p))
        .cloned()
        .collect();
    (stop, start)
}

/// An audio session on a render endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    /// Endpoint id of the device that owns the session.
    pub device: String,
    /// Owning process (`0`: the Windows system sounds session).
    pub pid: u32,
}

/// Audio sessions as far as a remainder needs them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sessions {
    /// Process ids with a session (on the selected device, if any).
    Listed(Vec<u32>),
    /// The selected device is not an active render endpoint. Never answered
    /// with another device's sessions.
    DeviceMissing,
}

/// The sessions that count for `device`: every session for `None`, else only
/// those of that endpoint, which must be one of the `active` render
/// endpoints.
pub fn sessions_of(rows: &[SessionRow], active: &[String], device: Option<&str>) -> Sessions {
    let Some(device) = device else {
        return Sessions::Listed(rows.iter().map(|row| row.pid).collect());
    };
    if !active.iter().any(|id| id.eq_ignore_ascii_case(device)) {
        return Sessions::DeviceMissing;
    }
    Sessions::Listed(
        rows.iter()
            .filter(|row| row.device.eq_ignore_ascii_case(device))
            .map(|row| row.pid)
            .collect(),
    )
}

/// Process ids of the roots of the processes `is_match` selects: a root has no
/// selected ancestor. A mutual "ancestry" (pid reuse made a cycle) covers
/// neither, so both are roots, like in [`compose`]. Ascending.
fn roots(processes: &[ProcessEntry], is_match: impl Fn(&ProcessEntry) -> bool) -> Vec<u32> {
    let table = Table { processes };
    let matching: Vec<u32> = processes
        .iter()
        .filter(|p| is_match(p))
        .map(|p| p.pid)
        .collect();
    let mut out: Vec<u32> = matching
        .iter()
        .copied()
        .filter(|&pid| {
            !table
                .ancestors(pid)
                .iter()
                .any(|&a| matching.contains(&a) && !table.ancestors(a).contains(&pid))
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Root processes of an executable (case-insensitive), ascending: the
/// instances that have no instance of the same executable above them. Their
/// process trees contain every other instance.
pub fn roots_of_exe(processes: &[ProcessEntry], exe: &str) -> Vec<u32> {
    roots(processes, |p| p.exe.eq_ignore_ascii_case(exe))
}

/// Root processes of a target: those of its executable, or the pid itself if
/// it runs.
pub fn roots_of_target(processes: &[ProcessEntry], target: &ProcessTarget) -> Vec<u32> {
    roots(processes, |p| matches(p, target))
}

/// Parts of an application source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppParts {
    /// One INCLUDE part per root process, at most [`MAX_PARTS`].
    pub parts: Vec<PartKind>,
    /// The executable, when more roots run than are captured.
    pub capped: Vec<String>,
}

/// The INCLUDE parts of application `exe`: one per root process.
pub fn app_parts(processes: &[ProcessEntry], exe: &str) -> AppParts {
    let mut roots = roots_of_exe(processes, exe);
    let mut capped = Vec::new();
    if roots.len() > MAX_PARTS {
        roots.truncate(MAX_PARTS);
        capped.push(exe.to_owned());
    }
    AppParts {
        parts: roots
            .into_iter()
            .map(|pid| PartKind::Include {
                pid,
                exe: exe.to_ascii_lowercase(),
            })
            .collect(),
        capped,
    }
}

/// What a desktop remainder captures right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemainderPlan {
    pub parts: Vec<PartKind>,
    /// Audio that is missing from the remainder (see [`Composition`]).
    pub unseparable: Vec<String>,
    /// An endpoint part captures: poll the process table quickly, so the
    /// switch to exclusion comes soon after the target starts.
    pub fast_poll: bool,
    /// The selected device is not there; nothing is captured.
    pub device_missing: bool,
}

/// Picks the parts of the desktop remainder that leaves out `excluded` on
/// `device` (`None`: the default device / all devices), from the process
/// table. `sessions` lists the audio sessions and is only called when the
/// remainder has to be composed.
///
/// - one excluded target that does not run: endpoint loopback of `device`;
/// - one excluded target with exactly one root and no `device`: EXCLUDE of
///   that root;
/// - anything else (two or more roots, a `device` while the target runs, two
///   or more targets): INCLUDE parts for every process with a session on
///   `device`, with all roots of all targets excluded.
pub fn remainder_plan(
    processes: &[ProcessEntry],
    excluded: &[ProcessTarget],
    device: Option<&str>,
    sessions: impl FnOnce() -> Result<Sessions, String>,
) -> Result<RemainderPlan, String> {
    let endpoint = || RemainderPlan {
        parts: vec![PartKind::Endpoint {
            device: device.map(str::to_owned),
        }],
        fast_poll: true,
        ..RemainderPlan::default()
    };
    match excluded {
        [] => return Ok(endpoint()),
        [target] => match roots_of_target(processes, target).as_slice() {
            [] => return Ok(endpoint()),
            // Exclusion is system-wide: it cannot honour a selected device.
            [pid] if device.is_none() => {
                return Ok(RemainderPlan {
                    parts: vec![PartKind::Exclude {
                        pid: *pid,
                        exe: exe_of(processes, *pid),
                    }],
                    ..RemainderPlan::default()
                });
            }
            _ => {}
        },
        _ => {}
    }
    let pids = match sessions()? {
        Sessions::Listed(pids) => pids,
        Sessions::DeviceMissing => {
            return Ok(RemainderPlan {
                device_missing: true,
                ..RemainderPlan::default()
            });
        }
    };
    let composition = compose(processes, &pids, excluded);
    Ok(RemainderPlan {
        parts: composition
            .include
            .iter()
            .map(|&pid| PartKind::Include {
                pid,
                exe: exe_of(processes, pid),
            })
            .collect(),
        unseparable: composition.unseparable,
        ..RemainderPlan::default()
    })
}

/// Executable of `pid` in the table, ASCII lowercase.
fn exe_of(processes: &[ProcessEntry], pid: u32) -> String {
    processes
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| p.exe.to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: u32, exe: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent,
            exe: exe.into(),
        }
    }

    fn exe(name: &str) -> ProcessTarget {
        ProcessTarget::Executable(name.into())
    }

    /// explorer (10) launched Steam (20) -> game (21); Spotify (30) and
    /// Discord (40, voice child 41) were started by updaters that exited
    /// (parent pids 99/98 are gone). Chrome (50) plays through its audio
    /// utility child (51).
    fn table() -> Vec<ProcessEntry> {
        vec![
            p(4, 0, "System"),
            p(10, 9, "explorer.exe"),
            p(20, 10, "steam.exe"),
            p(21, 20, "game.exe"),
            p(30, 99, "Spotify.exe"),
            p(31, 30, "Spotify.exe"),
            p(40, 98, "Discord.exe"),
            p(41, 40, "Discord.exe"),
            p(50, 10, "chrome.exe"),
            p(51, 50, "chrome.exe"),
        ]
    }

    fn spotify_discord() -> Vec<ProcessTarget> {
        vec![exe("Spotify.exe"), exe("Discord.exe")]
    }

    /// Bug 1 scenario: game, Spotify, Discord all play. The desktop track
    /// keeps the game; Spotify and Discord (incl. the voice child) are left
    /// to their own tracks.
    #[test]
    fn game_stays_in_desktop_while_two_apps_are_separated() {
        let c = compose(&table(), &[21, 31, 41], &spotify_discord());
        assert_eq!(c.include, [21]);
        assert!(c.unseparable.is_empty());
    }

    #[test]
    fn excluded_names_match_case_insensitively_and_cover_children() {
        let c = compose(
            &table(),
            &[30, 31, 40, 41, 51],
            &[exe("spotify.EXE"), exe("discord.exe")],
        );
        assert_eq!(c.include, [51]);
    }

    #[test]
    fn nested_sessions_use_the_topmost_process_once() {
        let c = compose(&table(), &[50, 51, 20, 21], &spotify_discord());
        assert_eq!(c.include, [20, 50]);
    }

    /// A process whose tree contains a separated app would duplicate it:
    /// reported, never included.
    #[test]
    fn ancestor_of_a_separated_app_is_unseparable() {
        let mut processes = table();
        processes.push(p(60, 10, "launcher.exe"));
        processes.push(p(61, 60, "Spotify.exe"));
        let c = compose(&processes, &[60, 21, 61], &spotify_discord());
        assert_eq!(c.include, [21]);
        assert_eq!(c.unseparable, ["launcher.exe"]);
        // explorer launched Spotify here: explorer sounds cannot be kept.
        let c = compose(&processes, &[10], &spotify_discord());
        assert!(c.include.is_empty());
        assert_eq!(c.unseparable, ["explorer.exe"]);
    }

    #[test]
    fn exited_processes_and_duplicates_are_ignored() {
        let c = compose(&table(), &[21, 21, 777], &spotify_discord());
        assert_eq!(c.include, [21]);
        assert!(c.unseparable.is_empty());
    }

    #[test]
    fn system_sounds_are_reported_not_captured() {
        let c = compose(&table(), &[0, 21], &spotify_discord());
        assert_eq!(c.include, [21]);
        assert_eq!(c.unseparable, [SYSTEM_SOUNDS]);
    }

    #[test]
    fn pid_targets_exclude_exactly_that_tree() {
        let c = compose(
            &table(),
            &[31, 41],
            &[ProcessTarget::Pid(30), exe("Discord.exe")],
        );
        assert!(c.include.is_empty());
    }

    /// A separated app that restarts gets a new pid; matching by executable
    /// keeps excluding it, and an unrelated process that reuses the old pid
    /// is not mistaken for it.
    #[test]
    fn restart_with_new_pid_and_pid_reuse() {
        let mut processes: Vec<ProcessEntry> = table()
            .into_iter()
            .filter(|e| e.pid != 30 && e.pid != 31)
            .collect();
        processes.push(p(130, 99, "Spotify.exe"));
        processes.push(p(30, 10, "notepad.exe"));
        let c = compose(&processes, &[130, 30, 21], &spotify_discord());
        assert_eq!(c.include, [21, 30]);
        assert!(c.unseparable.is_empty());
    }

    #[test]
    fn parent_cycles_terminate() {
        let processes = vec![p(1, 2, "a.exe"), p(2, 1, "b.exe"), p(3, 3, "c.exe")];
        let c = compose(&processes, &[1, 2, 3], &[exe("x.exe"), exe("y.exe")]);
        assert_eq!(c.include, [1, 2, 3]);
    }

    #[test]
    fn part_count_is_bounded_and_overflow_is_reported() {
        let mut processes = Vec::new();
        let mut sessions = Vec::new();
        for i in 0..(MAX_PARTS as u32 + 3) {
            processes.push(p(1000 + i, 1, &format!("app{i}.exe")));
            sessions.push(1000 + i);
        }
        let c = compose(&processes, &sessions, &spotify_discord());
        assert_eq!(c.include.len(), MAX_PARTS);
        assert_eq!(c.unseparable.len(), 3);
    }

    #[test]
    fn no_sessions_means_a_silent_but_valid_desktop() {
        assert_eq!(
            compose(&table(), &[], &spotify_discord()),
            Composition::default()
        );
    }

    #[test]
    fn part_changes_start_and_stop_only_differences() {
        assert_eq!(part_changes(&[1, 2, 3], &[2, 3, 4]), (vec![1], vec![4]));
        assert_eq!(part_changes(&[5], &[5]), (vec![], vec![]));
        let include = |pid, exe: &str| PartKind::Include {
            pid,
            exe: exe.into(),
        };
        // The same pid under another executable is another part.
        assert_eq!(
            part_changes(&[include(7, "a.exe")], &[include(7, "b.exe")]),
            (vec![include(7, "a.exe")], vec![include(7, "b.exe")])
        );
    }

    // ----- roots -----

    /// Discord: updater-started root (parent gone) with a voice child and a
    /// second, independent instance; Chrome: root with a nested child chain
    /// through another executable.
    fn instances() -> Vec<ProcessEntry> {
        vec![
            p(4, 0, "System"),
            p(10, 9, "explorer.exe"),
            p(40, 98, "Discord.exe"),
            p(41, 40, "Discord.exe"),
            p(42, 41, "Discord.exe"),
            p(140, 10, "discord.exe"),
            p(50, 10, "chrome.exe"),
            p(51, 50, "crashpad.exe"),
            p(52, 51, "chrome.exe"),
        ]
    }

    #[test]
    fn every_independent_instance_is_a_root_and_nested_ones_are_not() {
        assert_eq!(roots_of_exe(&instances(), "Discord.exe"), [40, 140]);
        // The chrome child behind a different executable is still inside the
        // tree of its root.
        assert_eq!(roots_of_exe(&instances(), "chrome.exe"), [50]);
        assert_eq!(roots_of_exe(&instances(), "nothing.exe"), Vec::<u32>::new());
    }

    #[test]
    fn a_single_instance_has_one_root() {
        assert_eq!(roots_of_exe(&instances(), "explorer.exe"), [10]);
    }

    #[test]
    fn instances_in_a_pid_reuse_cycle_are_all_roots() {
        let processes = vec![p(1, 2, "a.exe"), p(2, 1, "a.exe"), p(3, 3, "a.exe")];
        assert_eq!(roots_of_exe(&processes, "a.exe"), [1, 2, 3]);
        // A cycle through another program: still no instance is lost.
        let processes = vec![p(1, 2, "a.exe"), p(2, 1, "b.exe")];
        assert_eq!(roots_of_exe(&processes, "a.exe"), [1]);
    }

    #[test]
    fn a_pid_target_is_its_own_root_when_it_runs() {
        assert_eq!(roots_of_target(&instances(), &ProcessTarget::Pid(41)), [41]);
        assert_eq!(
            roots_of_target(&instances(), &ProcessTarget::Pid(777)),
            Vec::<u32>::new()
        );
        assert_eq!(
            roots_of_target(&instances(), &exe("DISCORD.EXE")),
            [40, 140]
        );
    }

    fn include_of(pid: u32, name: &str) -> PartKind {
        PartKind::Include {
            pid,
            exe: name.into(),
        }
    }

    #[test]
    fn app_parts_has_one_include_per_root() {
        let a = app_parts(&instances(), "Discord.exe");
        assert_eq!(
            a.parts,
            [
                include_of(40, "discord.exe"),
                include_of(140, "discord.exe")
            ]
        );
        assert!(a.capped.is_empty());
        assert!(app_parts(&instances(), "nothing.exe").parts.is_empty());
    }

    #[test]
    fn app_parts_are_capped_and_the_rest_is_reported() {
        let processes: Vec<ProcessEntry> = (0..MAX_PARTS as u32 + 5)
            .map(|i| p(100 + i, 1, "App.exe"))
            .collect();
        let a = app_parts(&processes, "App.exe");
        assert_eq!(a.parts.len(), MAX_PARTS);
        assert_eq!(a.parts[0], include_of(100, "app.exe"));
        assert_eq!(a.capped, ["App.exe"]);
        // Exactly at the cap nothing is reported.
        let processes: Vec<ProcessEntry> = (0..MAX_PARTS as u32)
            .map(|i| p(100 + i, 1, "App.exe"))
            .collect();
        assert!(app_parts(&processes, "App.exe").capped.is_empty());
    }

    // ----- sessions per device -----

    fn row(device: &str, pid: u32) -> SessionRow {
        SessionRow {
            device: device.into(),
            pid,
        }
    }

    #[test]
    fn sessions_of_a_selected_device_ignore_other_devices() {
        let rows = [row("a", 21), row("b", 22), row("a", 0), row("b", 21)];
        let active = ["a".to_owned(), "b".to_owned()];
        assert_eq!(
            sessions_of(&rows, &active, None),
            Sessions::Listed(vec![21, 22, 0, 21])
        );
        assert_eq!(
            sessions_of(&rows, &active, Some("b")),
            Sessions::Listed(vec![22, 21])
        );
        // Device ids compare case-insensitively (endpoint ids carry a guid).
        assert_eq!(
            sessions_of(&rows, &active, Some("A")),
            Sessions::Listed(vec![21, 0])
        );
    }

    #[test]
    fn a_device_that_is_not_active_is_missing_never_another_device() {
        let rows = [row("a", 21)];
        let active = ["a".to_owned()];
        assert_eq!(
            sessions_of(&rows, &active, Some("gone")),
            Sessions::DeviceMissing
        );
        // Active but nothing plays on it: quiet, not missing.
        let active = ["a".to_owned(), "c".to_owned()];
        assert_eq!(
            sessions_of(&rows, &active, Some("c")),
            Sessions::Listed(Vec::new())
        );
    }

    // ----- the remainder -----

    fn plan_with(
        processes: &[ProcessEntry],
        excluded: &[ProcessTarget],
        device: Option<&str>,
        sessions: Sessions,
    ) -> RemainderPlan {
        remainder_plan(processes, excluded, device, || Ok(sessions)).unwrap()
    }

    fn no_sessions() -> impl FnOnce() -> Result<Sessions, String> {
        || panic!("the sessions must not be listed")
    }

    #[test]
    fn one_target_that_does_not_run_is_the_endpoint_of_the_device() {
        for device in [None, Some("dev")] {
            let plan =
                remainder_plan(&instances(), &[exe("nothing.exe")], device, no_sessions()).unwrap();
            assert_eq!(
                plan,
                RemainderPlan {
                    parts: vec![PartKind::Endpoint {
                        device: device.map(str::to_owned)
                    }],
                    fast_poll: true,
                    ..Default::default()
                }
            );
        }
    }

    #[test]
    fn one_target_with_one_root_and_no_device_is_an_exclude() {
        let plan = remainder_plan(&instances(), &[exe("chrome.exe")], None, no_sessions()).unwrap();
        assert_eq!(
            plan.parts,
            [PartKind::Exclude {
                pid: 50,
                exe: "chrome.exe".into()
            }]
        );
        assert!(!plan.fast_poll);
        let plan =
            remainder_plan(&instances(), &[ProcessTarget::Pid(41)], None, no_sessions()).unwrap();
        assert_eq!(
            plan.parts,
            [PartKind::Exclude {
                pid: 41,
                exe: "discord.exe".into()
            }]
        );
    }

    /// EXCLUDE is system-wide and cannot honour a device, so a selected
    /// device is composed from the sessions of that device only.
    #[test]
    fn a_selected_device_while_the_target_runs_is_composed() {
        let mut processes = instances();
        processes.push(p(21, 10, "game.exe"));
        let plan = plan_with(
            &processes,
            &[exe("chrome.exe")],
            Some("dev"),
            Sessions::Listed(vec![21, 52, 50]),
        );
        assert_eq!(plan.parts, [include_of(21, "game.exe")]);
        assert!(!plan.fast_poll && !plan.device_missing);
    }

    #[test]
    fn two_roots_of_one_target_are_composed_and_all_roots_are_excluded() {
        let mut processes = instances();
        processes.push(p(21, 10, "game.exe"));
        let plan = plan_with(
            &processes,
            &[exe("Discord.exe")],
            None,
            Sessions::Listed(vec![21, 40, 42, 140]),
        );
        assert_eq!(plan.parts, [include_of(21, "game.exe")]);
        assert!(plan.unseparable.is_empty());
    }

    #[test]
    fn two_targets_are_composed_even_when_one_does_not_run() {
        let mut processes = instances();
        processes.push(p(21, 10, "game.exe"));
        let plan = plan_with(
            &processes,
            &[exe("Discord.exe"), exe("nothing.exe")],
            None,
            Sessions::Listed(vec![21, 41]),
        );
        assert_eq!(plan.parts, [include_of(21, "game.exe")]);
        // Nothing playing at all: composed and quiet, never the endpoint.
        let plan = plan_with(
            &processes,
            &[exe("Discord.exe"), exe("chrome.exe")],
            None,
            Sessions::Listed(Vec::new()),
        );
        assert!(plan.parts.is_empty());
        assert!(!plan.fast_poll && !plan.device_missing);
    }

    #[test]
    fn composed_remainder_reports_what_it_cannot_separate() {
        let mut processes = instances();
        processes.push(p(60, 10, "launcher.exe"));
        processes.push(p(61, 60, "Spotify.exe"));
        let plan = plan_with(
            &processes,
            &[exe("Discord.exe"), exe("Spotify.exe")],
            None,
            Sessions::Listed(vec![60, 0]),
        );
        assert!(plan.parts.is_empty());
        assert_eq!(plan.unseparable, ["launcher.exe", SYSTEM_SOUNDS]);
    }

    #[test]
    fn a_missing_device_captures_nothing() {
        let plan = plan_with(
            &instances(),
            &[exe("Discord.exe"), exe("chrome.exe")],
            Some("gone"),
            Sessions::DeviceMissing,
        );
        assert_eq!(
            plan,
            RemainderPlan {
                device_missing: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_session_listing_error_is_passed_on() {
        let result = remainder_plan(
            &instances(),
            &[exe("Discord.exe"), exe("chrome.exe")],
            None,
            || Err("no COM".into()),
        );
        assert_eq!(result, Err("no COM".into()));
    }

    /// The application tracks and the remainder must agree which processes
    /// are "the app": whatever an app track includes, the remainder leaves
    /// out, and the other way round, for every instance layout.
    #[test]
    fn app_and_remainder_cover_the_same_instances() {
        let mut processes = instances();
        processes.push(p(21, 10, "game.exe"));
        // A helper that Discord's second instance started.
        processes.push(p(141, 140, "voice.exe"));
        let excluded = [exe("Discord.exe"), exe("chrome.exe")];
        let app_pids: Vec<u32> = excluded
            .iter()
            .flat_map(|t| match t {
                ProcessTarget::Executable(name) => app_parts(&processes, name).parts,
                ProcessTarget::Pid(_) => Vec::new(),
            })
            .map(|part| match part {
                PartKind::Include { pid, .. } => pid,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(app_pids, [40, 140, 50]);
        // Everything below an app root is "inside" it; the remainder
        // includes exactly the sessions that are inside none of the roots.
        // Every process but the idle System entry has a session.
        let sessions: Vec<u32> = processes
            .iter()
            .map(|e| e.pid)
            .filter(|pid| *pid != 4)
            .collect();
        let plan = plan_with(
            &processes,
            &excluded,
            None,
            Sessions::Listed(sessions.clone()),
        );
        let table = Table {
            processes: &processes,
        };
        for entry in &processes {
            let under_an_app_root = app_pids.contains(&entry.pid)
                || table
                    .ancestors(entry.pid)
                    .iter()
                    .any(|a| app_pids.contains(a));
            let in_remainder = plan.parts.iter().any(|part| {
                matches!(part, PartKind::Include { pid, .. }
                    if *pid == entry.pid || table.ancestors(entry.pid).contains(pid))
            });
            assert!(
                !(under_an_app_root && in_remainder),
                "{} is recorded twice",
                entry.exe
            );
            if under_an_app_root {
                assert!(!in_remainder, "{}", entry.exe);
            }
        }
        // And the game is in the remainder.
        assert_eq!(plan.parts, [include_of(21, "game.exe")]);
    }

    #[test]
    fn target_without_executable_roots_in_pid_reuse_cycle_stays_composed() {
        // Two roots through a cycle: a single EXCLUDE cannot name them.
        let processes = vec![p(1, 2, "a.exe"), p(2, 1, "a.exe"), p(3, 9, "game.exe")];
        let plan = plan_with(&processes, &[exe("a.exe")], None, Sessions::Listed(vec![3]));
        assert_eq!(plan.parts, [include_of(3, "game.exe")]);
    }
}
