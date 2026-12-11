use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_channel::{Sender, TrySendError};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

const CHANGE_QUIET_PERIOD: Duration = Duration::from_millis(250);
const MAX_CHANGE_NOTIFICATION_DELAY: Duration = Duration::from_secs(1);

enum Message {
    Change,
    Stop,
}

/// Watches a single directory for entry changes (inotify).
///
/// Dropping the returned value stops the watch and joins its worker thread.
pub struct DirectoryWatch {
    watcher: Option<RecommendedWatcher>,
    stop: mpsc::Sender<Message>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        // Stop the event source first so nothing sends after the stop request.
        drop(self.watcher.take());
        let _ = self.stop.send(Message::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Watches `directory` without descending into subdirectories. Each burst of
/// changes sends a notification through `changed` after 250 ms of quiet, or
/// after at most one second during continuous writes. A full channel stays full.
pub fn watch(directory: &Path, changed: Sender<()>) -> Result<DirectoryWatch> {
    if directory.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "directory path contains an interior NUL",
        ));
    }
    let metadata = std::fs::metadata(directory)?;
    if !metadata.is_dir() {
        return Err(Error::new(
            ErrorKind::NotADirectory,
            format!("{} is not a directory", directory.display()),
        ));
    }
    let absolute_path = std::path::absolute(directory)?;

    let (sender, receiver) = mpsc::channel::<Message>();
    let event_sender = sender.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let relevant = match event {
            // Reads and opens are not entry changes.
            Ok(event) => !matches!(event.kind, EventKind::Access(_)),
            // e.g. queue overflow: something may have changed.
            Err(_) => true,
        };
        if relevant {
            let _ = event_sender.send(Message::Change);
        }
    })
    .map_err(Error::other)?;
    watcher
        .watch(&absolute_path, RecursiveMode::NonRecursive)
        .map_err(Error::other)?;

    let worker = thread::Builder::new()
        .name("clipper-directory-watch".into())
        .spawn(move || watch_loop(receiver, changed))?;

    Ok(DirectoryWatch {
        watcher: Some(watcher),
        stop: sender,
        worker: Some(worker),
    })
}

fn watch_loop(receiver: mpsc::Receiver<Message>, changed: Sender<()>) {
    let mut burst_started: Option<Instant> = None;
    let mut last_change: Option<Instant> = None;

    loop {
        // Idle waits are unbounded. During a burst, wait until either another
        // change arrives or the quiet/max debounce deadline.
        let message = match (burst_started, last_change) {
            (Some(start), Some(last)) => {
                let deadline =
                    (last + CHANGE_QUIET_PERIOD).min(start + MAX_CHANGE_NOTIFICATION_DELAY);
                receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            _ => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match message {
            Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if burst_started.take().is_some() {
                    last_change = None;
                    if !notify_change(&changed) {
                        break;
                    }
                }
            }
            Ok(Message::Change) => {
                let now = Instant::now();
                if let (Some(start), Some(last)) = (burst_started, last_change) {
                    if now.duration_since(last) >= CHANGE_QUIET_PERIOD
                        || now.duration_since(start) >= MAX_CHANGE_NOTIFICATION_DELAY
                    {
                        if !notify_change(&changed) {
                            break;
                        }
                        burst_started = Some(now);
                    }
                } else {
                    burst_started = Some(now);
                }
                last_change = Some(now);
            }
        }
    }
}

fn notify_change(changed: &Sender<()>) -> bool {
    !matches!(changed.try_send(()), Err(TrySendError::Closed(())))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::watch;

    fn temp_directory() -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "clipper-platform-watch-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn wait(rx: &async_channel::Receiver<()>, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if rx.try_recv().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn reports_a_created_file_once_per_burst() {
        let dir = temp_directory();
        let (tx, rx) = async_channel::bounded(1);
        let watcher = watch(&dir, tx).unwrap();
        for i in 0..5 {
            fs::write(dir.join(format!("a{i}.mp4")), b"x").unwrap();
        }
        assert!(wait(&rx, Duration::from_secs(3)));
        assert!(
            !wait(&rx, Duration::from_millis(600)),
            "second notification"
        );
        drop(watcher);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ignores_reads_and_subdirectory_contents() {
        let dir = temp_directory();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("f"), b"x").unwrap();
        let (tx, rx) = async_channel::bounded(1);
        let _watcher = watch(&dir, tx).unwrap();
        let _ = fs::read(dir.join("f")).unwrap();
        fs::write(dir.join("sub").join("g"), b"x").unwrap();
        assert!(!wait(&rx, Duration::from_millis(700)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_stops_promptly_and_errors_are_reported() {
        let dir = temp_directory();
        let (tx, _rx) = async_channel::bounded(1);
        let started = Instant::now();
        drop(watch(&dir, tx.clone()).unwrap());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(watch(&dir.join("missing"), tx.clone()).is_err());
        let file = dir.join("f");
        fs::write(&file, b"x").unwrap();
        assert_eq!(
            watch(&file, tx).err().unwrap().kind(),
            std::io::ErrorKind::NotADirectory
        );
        let _ = fs::remove_dir_all(dir);
    }
}
