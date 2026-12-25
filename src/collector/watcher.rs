use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_channel::Sender;
use notify::{recommended_watcher, Event, EventKind, RecursiveMode, Watcher};

use super::CollectorEvent;

/// Minimum interval between forwarded [`WatchEvent`]s.
///
/// One provider write produces a burst of OS events (create, modify, rename,
/// delete — plus directory metadata). Forwarding each one would repaint the
/// lamp and spawn a scan per event; a sustained agent run would turn that into
/// a scan storm. The **leading** event is forwarded immediately so the lamp
/// turns red at once; further events inside the window are dropped. Continuous
/// writes therefore re-stamp activity at least once per window (far inside the
/// 60 s busy deadline), and the last stamp is at most one window before the
/// agent stops.
pub const WATCH_THROTTLE: Duration = Duration::from_millis(1000);

/// Whether an event carries useful "agent wrote something" signal. Access
/// events (our own scans reading the provider files) and path-less rescan
/// notices would otherwise light the lamp on TokenMonitor's own reads.
fn is_noise(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Access(_) | EventKind::Other)
}

/// Leading-edge throttle shared by every watched directory: allow the first
/// event, then one per [`WATCH_THROTTLE`] window.
fn should_forward(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= WATCH_THROTTLE)
}

/// A file-system change under a provider data dir.
#[derive(Debug, Clone)]
pub struct WatchEvent {
    pub path: PathBuf,
    pub kind: WatchKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchKind {
    Create,
    Modify,
    Remove,
    Rename,
    Other,
}

impl From<Event> for WatchEvent {
    fn from(event: Event) -> Self {
        let kind = match event.kind {
            EventKind::Create(_) => WatchKind::Create,
            EventKind::Modify(_) => WatchKind::Modify,
            EventKind::Remove(_) => WatchKind::Remove,
            _ => WatchKind::Other,
        };
        let path = event.paths.into_iter().next().unwrap_or_default();
        WatchEvent { path, kind }
    }
}

/// What a forwarded write should become on the collector channel.
#[derive(Clone, Copy)]
enum Signal {
    /// A usage data-file write: lights the lamp **and** asks for a scan.
    Watch,
    /// An activity-only write (not usage data, e.g. Trae's encrypted DB):
    /// lights the lamp, never requests a scan.
    Activity,
}

/// Watches provider data directories and forwards events to `tx`.
pub struct FileWatcher {
    _watcher: notify::RecommendedWatcher,
}

impl FileWatcher {
    /// Watch every existing directory in `dirs` recursively.
    ///
    /// A path that is a **file** (some providers, e.g. CodeArts, report their
    /// SQLite database path as a data root) is watched through its parent
    /// directory instead of being skipped. Missing paths are ignored, and a
    /// directory the OS refuses to watch is skipped so one bad provider cannot
    /// take the whole watcher down.
    pub fn spawn(dirs: &[PathBuf], tx: Sender<CollectorEvent>) -> notify::Result<Self> {
        Self::spawn_with(dirs, Signal::Watch, tx)
    }

    /// Watch activity-only directories (see [`ProviderSource::activity_dirs`]):
    /// writes arrive as [`CollectorEvent::Activity`], which lights the lamp
    /// without asking for a scan — these files are not usage data.
    ///
    /// [`ProviderSource::activity_dirs`]: crate::providers::source::ProviderSource::activity_dirs
    pub fn spawn_activity(dirs: &[PathBuf], tx: Sender<CollectorEvent>) -> notify::Result<Self> {
        Self::spawn_with(dirs, Signal::Activity, tx)
    }

    fn spawn_with(
        dirs: &[PathBuf],
        signal: Signal,
        tx: Sender<CollectorEvent>,
    ) -> notify::Result<Self> {
        let mut last_emit: Option<Instant> = None;
        let mut watcher = recommended_watcher(move |res: Result<Event, notify::Error>| {
            let Ok(event) = res else { return };
            if is_noise(&event.kind) || event.paths.is_empty() {
                return;
            }
            let now = Instant::now();
            if !should_forward(last_emit, now) {
                return;
            }
            let event = WatchEvent::from(event);
            let forwarded = match signal {
                Signal::Watch => CollectorEvent::Watch(event),
                Signal::Activity => CollectorEvent::Activity(event),
            };
            if tx.try_send(forwarded).is_ok() {
                last_emit = Some(now);
            }
        })?;
        let mut watched: Vec<PathBuf> = Vec::new();
        for path in dirs {
            let dir = if path.is_dir() {
                path.clone()
            } else if path.is_file() {
                match path.parent() {
                    Some(parent) if parent.is_dir() => parent.to_path_buf(),
                    _ => continue,
                }
            } else {
                continue;
            };
            if watched.contains(&dir) {
                continue;
            }
            if let Err(e) = watcher.watch(&dir, RecursiveMode::Recursive) {
                eprintln!("[TokenMonitor] file watcher: cannot watch {dir:?}: {e}");
                continue;
            }
            watched.push(dir);
        }
        Ok(FileWatcher { _watcher: watcher })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_event_keeps_kind_and_first_path() {
        let path = PathBuf::from("session.jsonl");
        let event =
            Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path.clone());
        let mapped = WatchEvent::from(event);
        assert_eq!(mapped.kind, WatchKind::Modify);
        assert_eq!(mapped.path, path);
    }

    #[test]
    fn access_and_other_events_are_noise() {
        assert!(is_noise(&EventKind::Access(notify::event::AccessKind::Any)));
        assert!(is_noise(&EventKind::Other));
        assert!(!is_noise(&EventKind::Modify(
            notify::event::ModifyKind::Any
        )));
        assert!(!is_noise(&EventKind::Create(
            notify::event::CreateKind::Any
        )));
    }

    #[test]
    fn throttle_forwards_the_leading_edge_only() {
        let t0 = Instant::now();
        assert!(should_forward(None, t0));
        assert!(!should_forward(Some(t0), t0));
        assert!(!should_forward(
            Some(t0),
            t0 + WATCH_THROTTLE - Duration::from_millis(1)
        ));
        assert!(should_forward(Some(t0), t0 + WATCH_THROTTLE));
    }

    /// The watcher must actually deliver a provider write as a `WatchEvent` —
    /// the regression behind the lamp never turning red (`FileWatcher::spawn`
    /// existed but was never started by the app).
    #[test]
    fn file_watcher_forwards_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = async_channel::unbounded();
        let _watcher = FileWatcher::spawn(&[dir.path().to_path_buf()], tx).expect("spawn watcher");
        // Give the OS watch registration a moment before the write.
        std::thread::sleep(Duration::from_millis(250));
        std::fs::write(dir.path().join("session.jsonl"), b"{\"x\":1}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got: Option<WatchEvent> = None;
        while Instant::now() < deadline {
            if let Ok(CollectorEvent::Watch(ev)) = rx.try_recv() {
                got = Some(ev);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let ev = got.expect("the write was not forwarded as a WatchEvent");
        assert!(
            ev.path.ends_with("session.jsonl"),
            "unexpected watched path: {:?}",
            ev.path
        );
    }

    /// Activity-only roots (Trae's encrypted DB) must surface as `Activity`,
    /// never as `Watch` — they prove an agent is running but are not usage
    /// data, so they must not request a scan.
    #[test]
    fn activity_watcher_forwards_an_activity_event() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = async_channel::unbounded();
        let _watcher =
            FileWatcher::spawn_activity(&[dir.path().to_path_buf()], tx).expect("spawn watcher");
        std::thread::sleep(Duration::from_millis(250));
        std::fs::write(dir.path().join("database.db-wal"), b"wal").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = false;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(CollectorEvent::Activity(ev)) => {
                    assert!(ev.path.ends_with("database.db-wal"));
                    got = true;
                    break;
                }
                Ok(CollectorEvent::Watch(ev)) => {
                    panic!("activity write forwarded as Watch: {:?}", ev.path)
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(got, "the activity write was not forwarded as Activity");
    }
}
