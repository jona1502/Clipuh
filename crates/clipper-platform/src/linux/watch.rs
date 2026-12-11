//! Directory change notification.
// TODO(linux): inotify (e.g. the `notify` crate) with the same debounce.

use std::io::Result;
use std::path::Path;

use async_channel::Sender;

/// Watches a single directory for entry changes. Dropping it stops the watch.
pub struct DirectoryWatch;

/// Watches `directory` without descending into subdirectories. Each burst of
/// changes sends a notification through `changed` after 250 ms of quiet, or
/// after at most one second during continuous writes. A full channel stays full.
pub fn watch(_directory: &Path, _changed: Sender<()>) -> Result<DirectoryWatch> {
    Err(super::unsupported("watching folders"))
}
