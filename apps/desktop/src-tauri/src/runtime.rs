//! Scheduling policy for the background workers, kept free of Tauri types so it can be
//! unit tested: event debouncing, visibility-aware UI notification, adaptive local
//! runtime discovery, sync backoff, single-flight collection and diagnostics.

use crate::collectors::PassStats;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Safety-net reconciliation while the filesystem watcher is healthy.
pub const FULL_RECONCILE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Light polling pass used only when the watcher is unavailable or degraded.
pub const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Wait for writes to settle before collecting...
pub const DEBOUNCE_QUIET: Duration = Duration::from_secs(2);
/// ...but never delay a pass longer than this during continuous writes.
pub const DEBOUNCE_MAX_DELAY: Duration = Duration::from_secs(10);
/// How long a hidden dashboard keeps its webview before it is released.
pub const HIDDEN_WEBVIEW_RELEASE_AFTER: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// Debouncing of filesystem events
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PendingChanges {
    pub paths: Vec<PathBuf>,
    pub rescan: bool,
}

#[derive(Debug)]
pub struct Debouncer {
    quiet: Duration,
    max_delay: Duration,
    first: Option<Instant>,
    last: Option<Instant>,
    paths: BTreeSet<PathBuf>,
    rescan: bool,
}

impl Default for Debouncer {
    fn default() -> Self {
        Self::new(DEBOUNCE_QUIET, DEBOUNCE_MAX_DELAY)
    }
}

impl Debouncer {
    pub fn new(quiet: Duration, max_delay: Duration) -> Self {
        Self {
            quiet,
            max_delay,
            first: None,
            last: None,
            paths: BTreeSet::new(),
            rescan: false,
        }
    }

    pub fn push_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>, now: Instant) {
        self.paths.extend(paths);
        self.touch(now);
    }

    pub fn push_rescan(&mut self, now: Instant) {
        self.rescan = true;
        self.touch(now);
    }

    fn touch(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// When the accumulated changes should be collected.
    pub fn deadline(&self) -> Option<Instant> {
        let first = self.first?;
        let last = self.last.unwrap_or(first);
        Some((last + self.quiet).min(first + self.max_delay))
    }

    pub fn take_if_due(&mut self, now: Instant) -> Option<PendingChanges> {
        if self.deadline()? > now {
            return None;
        }
        self.first = None;
        self.last = None;
        Some(PendingChanges {
            paths: std::mem::take(&mut self.paths).into_iter().collect(),
            rescan: std::mem::take(&mut self.rescan),
        })
    }
}

// ---------------------------------------------------------------------------
// Visibility-aware dashboard notifications
// ---------------------------------------------------------------------------

/// Decides whether a "data changed" notification is delivered to the dashboard now.
/// While the dashboard is hidden (window hidden/released, or the page reports
/// `document.hidden`), notifications are coalesced into a single refresh that is
/// delivered when it becomes visible again.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibilityGate {
    window_visible: bool,
    document_visible: bool,
    pending: bool,
    pub emitted: u64,
    pub suppressed: u64,
    pub flushed: u64,
}

impl Default for VisibilityGate {
    fn default() -> Self {
        Self {
            window_visible: true,
            document_visible: true,
            pending: false,
            emitted: 0,
            suppressed: 0,
            flushed: 0,
        }
    }
}

impl VisibilityGate {
    pub fn visible(&self) -> bool {
        self.window_visible && self.document_visible
    }

    /// Returns true when the caller should emit the notification now.
    pub fn on_change(&mut self) -> bool {
        if self.visible() {
            self.emitted += 1;
            true
        } else {
            self.pending = true;
            self.suppressed += 1;
            false
        }
    }

    /// Returns true when one coalesced refresh must be emitted now.
    pub fn set_window_visible(&mut self, visible: bool) -> bool {
        self.window_visible = visible;
        if !visible {
            // A newly created webview loads fresh data by itself.
            self.document_visible = true;
        }
        self.flush_if_visible()
    }

    /// Returns true when one coalesced refresh must be emitted now.
    pub fn set_document_visible(&mut self, visible: bool) -> bool {
        self.document_visible = visible;
        self.flush_if_visible()
    }

    /// A fresh webview loads its own data; anything pending is already covered.
    pub fn webview_created(&mut self) {
        self.window_visible = true;
        self.document_visible = true;
        self.pending = false;
    }

    fn flush_if_visible(&mut self) -> bool {
        if self.visible() && self.pending {
            self.pending = false;
            self.flushed += 1;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn pending(&self) -> bool {
        self.pending
    }
}

// ---------------------------------------------------------------------------
// Adaptive local runtime discovery
// ---------------------------------------------------------------------------

pub const DISCOVERY_ACTIVE: Duration = Duration::from_secs(30);
pub const DISCOVERY_IDLE: Duration = Duration::from_secs(60);
pub const DISCOVERY_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A runtime whose state changed this recently is polled at the active cadence.
pub const DISCOVERY_RECENT_CHANGE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryState {
    pub status: String,
    pub consecutive_failures: u32,
    pub interval_secs: u64,
    #[serde(skip)]
    pub last_change: Option<Instant>,
    #[serde(skip)]
    pub next_due: Option<Instant>,
}

/// Interval until the next probe of one runtime endpoint.
pub fn discovery_interval(
    healthy: bool,
    model_loaded: bool,
    recently_changed: bool,
    consecutive_failures: u32,
) -> Duration {
    if healthy {
        if model_loaded || recently_changed {
            DISCOVERY_ACTIVE
        } else {
            DISCOVERY_IDLE
        }
    } else {
        let exponent = consecutive_failures.saturating_sub(1).min(8);
        DISCOVERY_IDLE
            .saturating_mul(2_u32.saturating_pow(exponent))
            .min(DISCOVERY_MAX_BACKOFF)
    }
}

#[derive(Debug, Default)]
pub struct DiscoveryScheduler {
    runtimes: BTreeMap<String, DiscoveryState>,
}

impl DiscoveryScheduler {
    /// Providers whose probe is due (never-probed providers are due immediately).
    pub fn due(&self, enabled: &[String], now: Instant) -> Vec<String> {
        enabled
            .iter()
            .filter(|provider| {
                self.runtimes
                    .get(*provider)
                    .and_then(|state| state.next_due)
                    .is_none_or(|due| due <= now)
            })
            .cloned()
            .collect()
    }

    pub fn record(
        &mut self,
        provider: &str,
        status: &str,
        model_loaded: bool,
        changed: bool,
        now: Instant,
    ) -> Duration {
        let state = self.runtimes.entry(provider.to_owned()).or_default();
        let healthy = status == "healthy";
        if changed || state.status != status {
            state.last_change = Some(now);
        }
        state.consecutive_failures = if healthy {
            0
        } else {
            state.consecutive_failures.saturating_add(1)
        };
        state.status = status.to_owned();
        let recently_changed = state
            .last_change
            .is_some_and(|at| now.saturating_duration_since(at) < DISCOVERY_RECENT_CHANGE);
        let interval = discovery_interval(
            healthy,
            model_loaded,
            recently_changed,
            state.consecutive_failures,
        );
        state.interval_secs = interval.as_secs();
        state.next_due = Some(now + interval);
        interval
    }

    /// Forget a runtime (disabled or reconfigured) so it is probed promptly.
    pub fn reset(&mut self, provider: &str) {
        self.runtimes.remove(provider);
    }

    pub fn next_due(&self, enabled: &[String]) -> Option<Instant> {
        enabled
            .iter()
            .map(|provider| self.runtimes.get(provider).and_then(|state| state.next_due))
            .map(|due| due.unwrap_or_else(Instant::now))
            .min()
    }

    pub fn snapshot(&self) -> BTreeMap<String, DiscoveryState> {
        self.runtimes.clone()
    }
}

// ---------------------------------------------------------------------------
// Cloud sync cadence
// ---------------------------------------------------------------------------

pub const SYNC_INTERVAL: Duration = Duration::from_secs(300);
pub const SYNC_MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// Delay before the next background sync: the regular interval after a success, then
/// exponential backoff (5, 10, 20, 40, 60 minutes) while the endpoint keeps failing.
pub fn sync_delay(consecutive_failures: u32) -> Duration {
    crate::sync::RetryPolicy {
        base_seconds: SYNC_INTERVAL.as_secs(),
        max_seconds: SYNC_MAX_BACKOFF.as_secs(),
    }
    .delay(consecutive_failures)
}

// ---------------------------------------------------------------------------
// Single-flight full collection
// ---------------------------------------------------------------------------

/// Tracks full collection passes so an explicit "collect now" request that arrives
/// while a full pass is running (or queued behind one that started after the request)
/// joins it instead of starting another one.
#[derive(Debug, Default)]
pub struct FullPassTracker {
    started: AtomicU64,
    completed: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinTicket(u64);

impl FullPassTracker {
    /// Call when a request arrives, before waiting for the collection lock.
    pub fn ticket(&self) -> JoinTicket {
        let started = self.started.load(Ordering::SeqCst);
        let completed = self.completed.load(Ordering::SeqCst);
        // An in-flight pass is pass number `started`; otherwise we need the next one.
        JoinTicket(if started > completed {
            started
        } else {
            started + 1
        })
    }

    /// Call while holding the collection lock: true when a pass that satisfies the
    /// request has completed in the meantime.
    pub fn satisfied(&self, ticket: JoinTicket) -> bool {
        self.completed.load(Ordering::SeqCst) >= ticket.0
    }

    pub fn begin(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }

    pub fn finish(&self) {
        self.completed.fetch_add(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionTotals {
    pub passes: BTreeMap<String, u64>,
    pub duration_ms: f64,
    pub files_stated: u64,
    pub files_skipped: u64,
    pub files_parsed: u64,
    pub bytes_read: u64,
    pub rows_inserted: u64,
    pub write_transactions: u64,
    pub rows_repriced: u64,
    pub full_reprices: u64,
    pub reprice_skipped_passes: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDiagnostics {
    pub runs: u64,
    pub consecutive_failures: u32,
    pub total_failures: u64,
    pub next_delay_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDiagnostics {
    pub watcher: String,
    pub watcher_error: Option<String>,
    pub watched_roots: usize,
    pub watch_events: u64,
    pub last_pass: Option<PassStats>,
    pub last_full_pass: Option<PassStats>,
    pub totals: CollectionTotals,
    pub tray_refreshes: u64,
    pub tray_refreshes_skipped: u64,
    pub ui: VisibilityGate,
    pub webview_releases: u64,
    pub discovery: BTreeMap<String, DiscoveryState>,
    pub discovery_probes: u64,
    pub omlx_history_reads: u64,
    pub omlx_history_skipped: u64,
    pub sync: SyncDiagnostics,
    pub quota_refreshes: u64,
}

impl RuntimeDiagnostics {
    pub fn record_pass(&mut self, stats: &PassStats) {
        let totals = &mut self.totals;
        *totals.passes.entry(stats.mode.clone()).or_default() += 1;
        totals.duration_ms += stats.duration_ms;
        totals.files_stated += stats.files_stated as u64;
        totals.files_skipped += (stats.files_skipped_unchanged + stats.files_skipped_cold) as u64;
        totals.files_parsed += stats.files_parsed as u64;
        totals.bytes_read += stats.bytes_read;
        totals.rows_inserted += stats.rows_inserted as u64;
        totals.write_transactions += stats.write_transactions as u64;
        totals.rows_repriced += stats.rows_repriced as u64;
        if stats.full_reprice {
            totals.full_reprices += 1;
        } else {
            totals.reprice_skipped_passes += 1;
        }
        totals.errors += stats.errors as u64;
        if stats.mode == "full" {
            self.last_full_pass = Some(stats.clone());
        }
        self.last_pass = Some(stats.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_waits_for_quiet_but_caps_latency() {
        let start = Instant::now();
        let mut debouncer = Debouncer::new(Duration::from_secs(2), Duration::from_secs(10));
        assert!(debouncer.take_if_due(start).is_none());
        debouncer.push_paths([PathBuf::from("/a.jsonl")], start);
        assert!(
            debouncer
                .take_if_due(start + Duration::from_secs(1))
                .is_none()
        );
        // Continuous writes keep postponing the pass...
        for second in 1..9 {
            debouncer.push_paths(
                [PathBuf::from("/a.jsonl")],
                start + Duration::from_secs(second),
            );
            assert!(
                debouncer
                    .take_if_due(start + Duration::from_secs(second))
                    .is_none()
            );
        }
        // ...but never beyond the maximum delay.
        assert_eq!(debouncer.deadline(), Some(start + Duration::from_secs(10)));
        let due = debouncer
            .take_if_due(start + Duration::from_secs(10))
            .expect("due at the cap");
        assert_eq!(due.paths, vec![PathBuf::from("/a.jsonl")], "deduplicated");
        assert!(!due.rescan);
        assert!(debouncer.is_empty());

        debouncer.push_rescan(start + Duration::from_secs(20));
        let due = debouncer
            .take_if_due(start + Duration::from_secs(22))
            .unwrap();
        assert!(due.rescan);
    }

    #[test]
    fn hidden_dashboard_coalesces_changes_into_one_refresh() {
        let mut gate = VisibilityGate::default();
        assert!(gate.on_change(), "visible dashboards are notified");
        assert!(!gate.set_window_visible(false));
        for _ in 0..30 {
            assert!(!gate.on_change(), "nothing is emitted while hidden");
        }
        assert_eq!(gate.suppressed, 30);
        assert!(gate.pending());
        assert!(gate.set_window_visible(true), "exactly one refresh on show");
        assert!(!gate.set_window_visible(true));
        assert_eq!(gate.flushed, 1);

        // The page itself can report that it is hidden (minimized/occluded).
        assert!(!gate.set_document_visible(false));
        assert!(!gate.on_change());
        assert!(gate.set_document_visible(true));
        assert!(!gate.pending());

        // A released webview reloads everything; no stale flush afterwards.
        gate.set_window_visible(false);
        gate.on_change();
        gate.webview_created();
        assert!(!gate.pending());
        assert!(!gate.set_document_visible(true));
        assert_eq!(gate.emitted, 1);
    }

    #[test]
    fn discovery_backs_off_when_unreachable_and_speeds_up_when_active() {
        assert_eq!(discovery_interval(true, true, false, 0), DISCOVERY_ACTIVE);
        assert_eq!(discovery_interval(true, false, true, 0), DISCOVERY_ACTIVE);
        assert_eq!(discovery_interval(true, false, false, 0), DISCOVERY_IDLE);
        assert_eq!(
            discovery_interval(false, false, false, 1),
            Duration::from_secs(60)
        );
        assert_eq!(
            discovery_interval(false, false, false, 2),
            Duration::from_secs(120)
        );
        assert_eq!(
            discovery_interval(false, false, false, 3),
            Duration::from_secs(240)
        );
        assert_eq!(
            discovery_interval(false, false, false, 30),
            DISCOVERY_MAX_BACKOFF
        );

        let now = Instant::now();
        let mut scheduler = DiscoveryScheduler::default();
        let enabled = vec!["ollama".to_owned(), "omlx".to_owned()];
        assert_eq!(
            scheduler.due(&enabled, now),
            enabled,
            "first probe is immediate"
        );
        let mut interval = Duration::ZERO;
        for attempt in 0..5 {
            interval = scheduler.record("omlx", "unavailable", false, false, now);
            if attempt == 0 {
                assert_eq!(interval, Duration::from_secs(60));
            }
        }
        assert_eq!(interval, DISCOVERY_MAX_BACKOFF);
        assert!(
            scheduler.due(&enabled, now + interval - Duration::from_secs(1))
                == vec!["ollama".to_owned()]
        );
        // Coming online resets the backoff and polls actively for a while.
        assert_eq!(
            scheduler.record("omlx", "healthy", false, true, now),
            DISCOVERY_ACTIVE
        );
        assert_eq!(
            scheduler.record(
                "omlx",
                "healthy",
                false,
                false,
                now + DISCOVERY_RECENT_CHANGE
            ),
            DISCOVERY_IDLE
        );
        assert_eq!(
            scheduler.record(
                "omlx",
                "healthy",
                true,
                false,
                now + DISCOVERY_RECENT_CHANGE
            ),
            DISCOVERY_ACTIVE
        );
        scheduler.reset("omlx");
        assert!(scheduler.due(&enabled, now).contains(&"omlx".to_owned()));
    }

    #[test]
    fn sync_failures_back_off_exponentially_and_recover() {
        assert_eq!(sync_delay(0), Duration::from_secs(300));
        assert_eq!(sync_delay(1), Duration::from_secs(600));
        assert_eq!(sync_delay(2), Duration::from_secs(1_200));
        assert_eq!(sync_delay(3), Duration::from_secs(2_400));
        assert_eq!(sync_delay(4), SYNC_MAX_BACKOFF);
        assert_eq!(sync_delay(u32::MAX), SYNC_MAX_BACKOFF);
    }

    #[test]
    fn explicit_collection_joins_an_in_flight_full_pass() {
        let tracker = FullPassTracker::default();
        // Background pass in flight when the request arrives: join it.
        tracker.begin();
        let ticket = tracker.ticket();
        assert!(!tracker.satisfied(ticket));
        tracker.finish();
        assert!(tracker.satisfied(ticket));

        // Nothing in flight: the request needs a pass that starts after it.
        let ticket = tracker.ticket();
        assert!(!tracker.satisfied(ticket));
        // Two concurrent requests: the second joins the first one's pass.
        let second = tracker.ticket();
        tracker.begin();
        tracker.finish();
        assert!(tracker.satisfied(ticket));
        assert!(tracker.satisfied(second));
    }
}
