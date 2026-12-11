//! Modal message boxes for errors that happen without a usable main window.
// TODO(linux): show a real dialog (xdg-desktop-portal or the toolkit).

/// Shows `text` under `title`. Stub: prints to stderr.
pub fn show_error(title: &str, text: &str) {
    eprintln!("{title}: {text}");
}

/// Asks a yes/no question. Stub: answers no.
pub fn confirm(_title: &str, _text: &str) -> bool {
    false
}
