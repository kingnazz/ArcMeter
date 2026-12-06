//! Dashboard window lifecycle: the hidden-webview release decision and a small
//! event journal that makes close, hide, release, recreate and quit verifiable
//! without inferring anything from WebKit helper process IDs.
//!
//! The journal keeps the most recent events in memory (exposed through the
//! collector diagnostics). When `ARCMETER_LIFECYCLE_LOG` names a file, every
//! event is also appended to it as one JSON line; nothing is written otherwise.

use serde::Serialize;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a hidden dashboard keeps its webview before it is released.
pub const HIDDEN_WEBVIEW_RELEASE_AFTER: Duration = Duration::from_secs(5 * 60);
/// Acceptance testing may shorten the release delay; values are clamped.
const RELEASE_AFTER_ENV: &str = "ARCMETER_WEBVIEW_RELEASE_AFTER_SECS";
const LOG_PATH_ENV: &str = "ARCMETER_LIFECYCLE_LOG";
const JOURNAL_CAPACITY: usize = 200;

pub fn release_after() -> Duration {
    release_after_from(std::env::var(RELEASE_AFTER_ENV).ok().as_deref())
}

fn release_after_from(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(10, 3600)))
        .unwrap_or(HIDDEN_WEBVIEW_RELEASE_AFTER)
}

/// What the release timer saw when it fired.
#[derive(Debug, Clone, Copy)]
pub struct ReleaseCheck {
    pub scheduled_generation: u64,
    pub current_generation: u64,
    /// The visibility gate (window shown and document visible).
    pub ui_visible: bool,
    /// The native window's visibility, or `None` when there is no window or it
    /// could not be read.
    pub native_visible: Option<bool>,
    pub window_present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseDecision {
    Release,
    /// The window was shown, focused or hidden again after the timer was set.
    GenerationChanged,
    UiVisible,
    NativeVisible,
    /// Visibility could not be read; keeping the webview is the safe choice.
    NativeVisibilityUnknown,
    NoWindow,
}

pub fn release_decision(check: ReleaseCheck) -> ReleaseDecision {
    if check.current_generation != check.scheduled_generation {
        ReleaseDecision::GenerationChanged
    } else if !check.window_present {
        ReleaseDecision::NoWindow
    } else if check.ui_visible {
        ReleaseDecision::UiVisible
    } else {
        match check.native_visible {
            Some(false) => ReleaseDecision::Release,
            Some(true) => ReleaseDecision::NativeVisible,
            None => ReleaseDecision::NativeVisibilityUnknown,
        }
    }
}

/// A destroyed webview whose generation moved on after the release decision was
/// asked for again (Dock, tray or focus) while the destroy was in flight, so it
/// must be rebuilt rather than left gone.
pub fn reopen_after_destroy(released_generation: Option<u64>, current_generation: u64) -> bool {
    released_generation.is_some_and(|released| released != current_generation)
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleCounters {
    pub close_requests: u64,
    pub closes_to_tray: u64,
    pub focus_gained: u64,
    pub focus_lost: u64,
    pub releases_scheduled: u64,
    pub releases_cancelled: u64,
    pub releases_requested: u64,
    pub release_errors: u64,
    pub webviews_destroyed: u64,
    pub shows_existing: u64,
    pub webviews_recreated: u64,
    pub recreate_errors: u64,
    pub reopen_events: u64,
    pub exits_prevented: u64,
    pub exits_allowed: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleEvent {
    /// Milliseconds since ArcMeter started.
    pub t_ms: u64,
    pub unix_ms: u128,
    pub event: &'static str,
    pub generation: u64,
    pub detail: serde_json::Value,
}

#[derive(Debug, Default)]
pub struct LifecycleJournal {
    started: Option<Instant>,
    events: VecDeque<LifecycleEvent>,
    pub counters: LifecycleCounters,
    file: Option<File>,
    file_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleSnapshot {
    pub counters: LifecycleCounters,
    pub recent: Vec<LifecycleEvent>,
    pub log_error: Option<String>,
}

impl LifecycleJournal {
    pub fn from_env() -> Self {
        let mut journal = Self {
            started: Some(Instant::now()),
            ..Self::default()
        };
        if let Some(path) = std::env::var_os(LOG_PATH_ENV).filter(|path| !path.is_empty()) {
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => journal.file = Some(file),
                Err(error) => journal.file_error = Some(error.to_string()),
            }
        }
        journal
    }

    pub fn record(&mut self, event: &'static str, generation: u64, detail: serde_json::Value) {
        let started = *self.started.get_or_insert_with(Instant::now);
        let entry = LifecycleEvent {
            t_ms: started.elapsed().as_millis() as u64,
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or_default(),
            event,
            generation,
            detail,
        };
        if let Some(file) = self.file.as_mut()
            && let Ok(line) = serde_json::to_string(&entry)
            && let Err(error) = writeln!(file, "{line}").and_then(|()| file.flush())
        {
            self.file_error = Some(error.to_string());
            self.file = None;
        }
        if self.events.len() == JOURNAL_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(entry);
    }

    pub fn snapshot(&self) -> LifecycleSnapshot {
        LifecycleSnapshot {
            counters: self.counters.clone(),
            recent: self.events.iter().cloned().collect(),
            log_error: self.file_error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hidden(generation: u64) -> ReleaseCheck {
        ReleaseCheck {
            scheduled_generation: generation,
            current_generation: generation,
            ui_visible: false,
            native_visible: Some(false),
            window_present: true,
        }
    }

    #[test]
    fn releases_only_a_window_that_stayed_hidden() {
        assert_eq!(release_decision(hidden(4)), ReleaseDecision::Release);
    }

    #[test]
    fn any_show_or_focus_after_hiding_cancels_the_release() {
        let check = ReleaseCheck {
            current_generation: 5,
            ..hidden(4)
        };
        assert_eq!(release_decision(check), ReleaseDecision::GenerationChanged);
    }

    #[test]
    fn a_visible_or_unreadable_window_is_kept() {
        let ui = ReleaseCheck {
            ui_visible: true,
            ..hidden(1)
        };
        assert_eq!(release_decision(ui), ReleaseDecision::UiVisible);
        let native = ReleaseCheck {
            native_visible: Some(true),
            ..hidden(1)
        };
        assert_eq!(release_decision(native), ReleaseDecision::NativeVisible);
        let unknown = ReleaseCheck {
            native_visible: None,
            ..hidden(1)
        };
        assert_eq!(
            release_decision(unknown),
            ReleaseDecision::NativeVisibilityUnknown
        );
        let gone = ReleaseCheck {
            window_present: false,
            native_visible: None,
            ..hidden(1)
        };
        assert_eq!(release_decision(gone), ReleaseDecision::NoWindow);
    }

    #[test]
    fn a_show_racing_the_destroy_rebuilds_the_window() {
        assert!(!reopen_after_destroy(None, 3));
        assert!(!reopen_after_destroy(Some(3), 3));
        assert!(reopen_after_destroy(Some(3), 4));
    }

    #[test]
    fn release_delay_override_is_clamped() {
        assert_eq!(release_after_from(None), HIDDEN_WEBVIEW_RELEASE_AFTER);
        assert_eq!(
            release_after_from(Some("junk")),
            HIDDEN_WEBVIEW_RELEASE_AFTER
        );
        assert_eq!(release_after_from(Some("1")), Duration::from_secs(10));
        assert_eq!(release_after_from(Some(" 60 ")), Duration::from_secs(60));
        assert_eq!(release_after_from(Some("99999")), Duration::from_secs(3600));
    }

    #[test]
    fn journal_keeps_the_most_recent_events() {
        let mut journal = LifecycleJournal::default();
        for index in 0..(JOURNAL_CAPACITY as u64 + 5) {
            journal.record("focus", index, json!({ "focused": true }));
        }
        let snapshot = journal.snapshot();
        assert_eq!(snapshot.recent.len(), JOURNAL_CAPACITY);
        assert_eq!(snapshot.recent[0].generation, 5);
        assert!(snapshot.log_error.is_none());
    }
}
