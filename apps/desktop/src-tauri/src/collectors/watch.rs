//! Filesystem-event source for collection passes. The watcher only observes the
//! provider roots (never writes to them) and forwards changed paths; the runtime
//! debounces them into scoped collection passes.

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchSignal {
    /// Files that were created or modified.
    Paths(Vec<PathBuf>),
    /// The platform dropped or coalesced events; reconcile everything.
    Rescan,
}

pub struct SourceWatcher {
    watcher: RecommendedWatcher,
    watched: Vec<PathBuf>,
    missing: Vec<PathBuf>,
    errors: Vec<String>,
}

impl SourceWatcher {
    /// Starts watching every existing root recursively. Roots that do not exist yet
    /// are remembered and retried by [`SourceWatcher::watch_missing`].
    pub fn start(
        roots: &[PathBuf],
        sink: impl Fn(WatchSignal) + Send + 'static,
    ) -> Result<Self, String> {
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            match result {
                Ok(event) => {
                    if event.need_rescan() {
                        sink(WatchSignal::Rescan);
                        return;
                    }
                    if relevant(&event.kind) && !event.paths.is_empty() {
                        sink(WatchSignal::Paths(event.paths));
                    }
                }
                // An error inside the backend (e.g. queue overflow): reconcile.
                Err(_) => sink(WatchSignal::Rescan),
            }
        })
        .map_err(|error| error.to_string())?;
        let mut source = Self {
            watcher,
            watched: Vec::new(),
            missing: roots.to_vec(),
            errors: Vec::new(),
        };
        source.watch_missing();
        Ok(source)
    }

    /// Attempts to watch roots that were missing (or failed) earlier. Returns true when
    /// a new root started being watched (its existing content still needs a pass).
    pub fn watch_missing(&mut self) -> bool {
        let mut added = false;
        let mut still_missing = Vec::new();
        self.errors.clear();
        for root in std::mem::take(&mut self.missing) {
            if !root.is_dir() {
                still_missing.push(root);
                continue;
            }
            match self.watcher.watch(&root, RecursiveMode::Recursive) {
                Ok(()) => {
                    self.watched.push(root);
                    added = true;
                }
                Err(error) => {
                    self.errors.push(error.to_string());
                    still_missing.push(root);
                }
            }
        }
        self.missing = still_missing;
        added
    }

    /// True when every root that exists is being watched.
    pub fn healthy(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn watched_count(&self) -> usize {
        self.watched.len()
    }

    pub fn last_error(&self) -> Option<String> {
        self.errors.first().cloned()
    }
}

fn relevant(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any | EventKind::Other
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn reports_created_and_appended_files_below_a_root() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("projects");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        let missing = temporary.path().join("later");
        let (sender, receiver) = mpsc::channel();
        let mut watcher = SourceWatcher::start(&[root.clone(), missing.clone()], move |signal| {
            let _ = sender.send(signal);
        })
        .expect("platform watcher starts");
        assert_eq!(watcher.watched_count(), 1);
        assert!(watcher.healthy());

        let file = root.join("nested").join("session.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while Instant::now() < deadline && !seen {
            if let Ok(signal) = receiver.recv_timeout(Duration::from_millis(200)) {
                seen = match signal {
                    WatchSignal::Paths(paths) => {
                        paths.iter().any(|path| path.ends_with("session.jsonl"))
                    }
                    WatchSignal::Rescan => true,
                };
            }
        }
        assert!(seen, "the new session file was reported");

        std::fs::create_dir_all(&missing).unwrap();
        assert!(watcher.watch_missing());
        assert_eq!(watcher.watched_count(), 2);
    }
}
