//! Which program a stream belongs to: `/proc` lookups and the matching of a
//! [`ProcessTarget`] against a stream's owner.
//!
//! "The process tree of X" is the Windows notion the rest of the crate plans
//! with (`INCLUDE_TARGET_PROCESS_TREE`). On PipeWire there is no per-tree
//! capture, so the engine captures the *streams* whose owning process is X or
//! has X as an ancestor. The same predicate decides what an application track
//! contains and what a desktop remainder leaves out, which is what keeps the
//! two disjoint.

use std::path::Path;

use super::graph::AppIdentity;
use crate::types::ProcessTarget;

/// Longest ancestor chain looked at (a cycle through pid reuse stops here).
const MAX_DEPTH: usize = 64;

/// Read access to the process table; `/proc` in production, a fake in tests.
pub(crate) trait ProcView {
    fn parent(&self, pid: u32) -> Option<u32>;
    /// Names the process goes by (executable file name, `comm`).
    fn names(&self, pid: u32) -> Vec<String>;
}

pub(crate) struct ProcFs;

fn file_name_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    // A replaced executable reads `/path/name (deleted)`.
    Some(name.strip_suffix(" (deleted)").unwrap_or(name).to_owned())
}

/// Parent pid out of a `/proc/<pid>/stat` line: the fields after the command
/// (which may contain spaces and parentheses) are `state ppid ...`.
pub(crate) fn parent_from_stat(stat: &str) -> Option<u32> {
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

impl ProcView for ProcFs {
    fn parent(&self, pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parent_from_stat(&stat)
    }

    fn names(&self, pid: u32) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
            && let Some(name) = file_name_of(&exe)
        {
            names.push(name);
        }
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            let comm = comm.trim();
            if !comm.is_empty() && !names.iter().any(|n| n == comm) {
                names.push(comm.to_owned());
            }
        }
        names
    }
}

/// Executable file name of `pid`, if it runs and may be inspected.
pub fn executable_of_pid(pid: u32) -> Option<String> {
    ProcFs.names(pid).into_iter().next()
}

/// The program behind a stream: its pid and ancestors, and every name they go
/// by (lowercase).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Owner {
    pub pids: Vec<u32>,
    pub names: Vec<String>,
}

impl Owner {
    /// `identity`'s process and its ancestors, nearest first, with the names
    /// PipeWire reports for the stream added (they cover sandboxed programs
    /// whose pid cannot be inspected).
    pub fn of(identity: &AppIdentity, view: &dyn ProcView) -> Self {
        let mut owner = Self::default();
        let mut add = |name: &str| {
            let name = name.to_lowercase();
            if !name.is_empty() && !owner.names.contains(&name) {
                owner.names.push(name);
            }
        };
        if let Some(binary) = &identity.binary {
            add(binary);
        }
        add(&identity.name);
        let mut names = std::mem::take(&mut owner.names);
        let mut pids = Vec::new();
        let mut current = identity.pid;
        while let Some(pid) = current {
            // pid 1 is the init system: every program is its descendant.
            if pid <= 1 || pids.contains(&pid) || pids.len() >= MAX_DEPTH {
                break;
            }
            pids.push(pid);
            for name in view.names(pid) {
                let name = name.to_lowercase();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            current = view.parent(pid);
        }
        owner.names = names;
        owner.pids = pids;
        owner
    }

    /// Whether this stream belongs to the process tree of `target`.
    pub fn matches(&self, target: &ProcessTarget) -> bool {
        match target {
            ProcessTarget::Pid(pid) => self.pids.contains(pid),
            ProcessTarget::Executable(name) => {
                let name = name.to_lowercase();
                self.names.contains(&name)
            }
        }
    }

    pub fn matches_any(&self, targets: &[ProcessTarget]) -> bool {
        targets.iter().any(|t| self.matches(t))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    /// pid -> (parent, names)
    pub struct FakeProcs(pub HashMap<u32, (u32, Vec<&'static str>)>);

    impl ProcView for FakeProcs {
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.get(&pid).map(|(parent, _)| *parent)
        }

        fn names(&self, pid: u32) -> Vec<String> {
            self.0
                .get(&pid)
                .map(|(_, names)| names.iter().map(|n| (*n).to_owned()).collect())
                .unwrap_or_default()
        }
    }

    fn table() -> FakeProcs {
        FakeProcs(HashMap::from([
            (1, (0, vec!["systemd"])),
            (100, (1, vec!["steam"])),
            (200, (100, vec!["proton", "reaper"])),
            (300, (200, vec!["Game.exe"])),
            (400, (1, vec!["discord"])),
        ]))
    }

    fn identity(pid: u32, binary: Option<&str>) -> AppIdentity {
        AppIdentity {
            pid: Some(pid),
            binary: binary.map(str::to_owned),
            name: "App".into(),
            icon: None,
        }
    }

    #[test]
    fn a_stream_belongs_to_every_ancestor_tree_but_not_to_init() {
        let owner = Owner::of(&identity(300, None), &table());
        assert_eq!(owner.pids, vec![300, 200, 100]);
        assert!(owner.matches(&ProcessTarget::Executable("game.exe".into())));
        assert!(owner.matches(&ProcessTarget::Executable("STEAM".into())));
        assert!(owner.matches(&ProcessTarget::Pid(200)));
        assert!(!owner.matches(&ProcessTarget::Executable("systemd".into())));
        assert!(!owner.matches(&ProcessTarget::Pid(1)));
        assert!(!owner.matches(&ProcessTarget::Executable("discord".into())));
    }

    #[test]
    fn pipewire_names_cover_programs_that_cannot_be_inspected() {
        // A sandboxed program: the pid is not ours, only the names count.
        let owner = Owner::of(&identity(9999, Some("Spotify")), &table());
        assert_eq!(owner.pids, vec![9999]);
        assert!(owner.matches(&ProcessTarget::Executable("spotify".into())));
        assert!(owner.matches(&ProcessTarget::Executable("app".into())));
        let no_pid = Owner::of(
            &AppIdentity {
                pid: None,
                binary: Some("firefox".into()),
                name: "Firefox".into(),
                icon: None,
            },
            &table(),
        );
        assert!(no_pid.matches(&ProcessTarget::Executable("Firefox".into())));
        assert!(no_pid.pids.is_empty());
    }

    #[test]
    fn parent_cycles_terminate() {
        let procs = FakeProcs(HashMap::from([
            (10, (11, vec!["a"])),
            (11, (10, vec!["b"])),
        ]));
        let owner = Owner::of(&identity(10, None), &procs);
        assert_eq!(owner.pids, vec![10, 11]);
    }

    #[test]
    fn stat_parsing_survives_odd_command_names() {
        assert_eq!(parent_from_stat("42 (bash) S 7 42 42 0 -1"), Some(7));
        assert_eq!(parent_from_stat("42 (a) b (c)) S 9 1 1"), Some(9));
        assert_eq!(parent_from_stat("garbage"), None);
    }

    #[test]
    fn this_process_is_inspectable() {
        let pid = std::process::id();
        assert!(executable_of_pid(pid).is_some());
        assert!(ProcFs.parent(pid).is_some());
        assert_eq!(executable_of_pid(u32::MAX), None);
    }
}
