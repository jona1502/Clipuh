//! Modal message boxes for errors that happen without a usable main window.
//!
//! Uses `kdialog` or `zenity` when one is installed and a display is
//! available; otherwise the message goes to stderr.

use std::process::{Command, Stdio};

/// Shows a blocking error box with `title` and `text` and returns when the
/// user closes it. Without a dialog tool the text goes to stderr.
pub fn show_error(title: &str, text: &str) {
    if run_dialog(Kind::Error, title, text).is_none() {
        eprintln!("{title}: {text}");
    }
}

/// Asks a yes/no question and waits for the answer. `false` if it could not
/// be shown.
pub fn confirm(title: &str, text: &str) -> bool {
    run_dialog(Kind::Question, title, text) == Some(true)
}

#[derive(Clone, Copy)]
enum Kind {
    Error,
    Question,
}

/// `Some(accepted)` when a tool showed the dialog, `None` if none could.
fn run_dialog(kind: Kind, title: &str, text: &str) -> Option<bool> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    for (program, args) in commands(kind, title, text) {
        let status = Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Exit 0 is OK/Yes, 1 is No/Cancel for both tools. Anything else
        // (e.g. no display for the tool) means it could not be shown.
        if let Ok(status) = status {
            match status.code() {
                Some(0) => return Some(true),
                Some(1) => return Some(false),
                _ => {}
            }
        }
    }
    None
}

fn commands(kind: Kind, title: &str, text: &str) -> Vec<(&'static str, Vec<String>)> {
    let s = |v: &str| v.to_string();
    match kind {
        Kind::Error => vec![
            (
                "kdialog",
                vec![s("--title"), s(title), s("--error"), s(text)],
            ),
            (
                "zenity",
                vec![
                    s("--error"),
                    s("--no-markup"),
                    s("--title"),
                    s(title),
                    s("--text"),
                    s(text),
                ],
            ),
        ],
        Kind::Question => vec![
            (
                "kdialog",
                vec![s("--title"), s(title), s("--yesno"), s(text)],
            ),
            (
                "zenity",
                vec![
                    s("--question"),
                    s("--no-markup"),
                    s("--title"),
                    s(title),
                    s("--text"),
                    s(text),
                ],
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_commands_for_both_tools() {
        let cmds = commands(Kind::Question, "t", "x");
        assert_eq!(cmds[0].0, "kdialog");
        assert!(cmds[1].1.contains(&"--question".to_string()));
    }
}
