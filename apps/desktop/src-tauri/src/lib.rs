#![cfg_attr(test, allow(dead_code))]

mod activity_tracking;
mod analytics;
mod auth;
mod cache_efficiency;
mod collectors;
#[cfg(not(test))]
mod commands;
mod db;
mod device;
mod domain;
mod keychain;
mod lifecycle;
mod local_models;
mod pricing;
mod quota;
mod runtime;
mod sessions;
mod sync;

#[cfg(not(test))]
use analytics::DashboardSnapshot;
#[cfg(not(test))]
use collectors::{ScanReport, ScanScope};
#[cfg(not(test))]
use db::Database;
#[cfg(not(test))]
use std::sync::Arc;
#[cfg(not(test))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(test))]
use std::time::{Duration, Instant};
#[cfg(not(test))]
use tauri::menu::{Menu, MenuItem};
#[cfg(not(test))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
#[cfg(not(test))]
use tauri::{Emitter, Manager, RunEvent, WindowEvent};
#[cfg(not(test))]
use tauri_plugin_autostart::MacosLauncher;
#[cfg(not(test))]
use tokio::sync::Mutex;

#[cfg(not(test))]
pub struct AppState {
    database: Database,
    device_id: String,
    last_scan: Arc<Mutex<ScanReport>>,
    /// Serializes collection passes (event, light and full).
    scan_lock: Arc<Mutex<()>>,
    /// Serializes local runtime probing and configuration.
    local_lock: Arc<Mutex<()>>,
    full_passes: Arc<runtime::FullPassTracker>,
    quota_runtime: Arc<quota::QuotaRuntime>,
    ui: Arc<std::sync::Mutex<runtime::VisibilityGate>>,
    diagnostics: Arc<std::sync::Mutex<runtime::RuntimeDiagnostics>>,
    discovery: Arc<std::sync::Mutex<runtime::DiscoveryScheduler>>,
    discovery_wake: Arc<tokio::sync::Notify>,
    tray_refreshed: Arc<std::sync::Mutex<Option<(chrono::NaiveDate, Instant)>>>,
    /// Incremented on every hide/show so a pending webview release can be cancelled.
    window_generation: Arc<AtomicU64>,
    /// True while the dashboard webview is released to save memory.
    webview_released: Arc<AtomicBool>,
    /// The window generation at which a release destroy was requested, until the
    /// main window's `Destroyed` event arrives.
    released_generation: Arc<std::sync::Mutex<Option<u64>>>,
    lifecycle: Arc<std::sync::Mutex<lifecycle::LifecycleJournal>>,
}

#[cfg(not(test))]
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(not(test))]
struct TraySummary {
    today: MenuItem<tauri::Wry>,
    codex: MenuItem<tauri::Wry>,
    claude: MenuItem<tauri::Wry>,
    grok: MenuItem<tauri::Wry>,
    gemini: MenuItem<tauri::Wry>,
    local: MenuItem<tauri::Wry>,
    month: MenuItem<tauri::Wry>,
}

#[cfg(not(test))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let app_data = app.path().app_data_dir()?;
            let database = Database::open(app_data.join("arcmeter.db"))?;
            local_models::invalidate_live_state(&database)?;
            let device = database.ensure_device(app.package_info().version.to_string().as_str())?;
            database.ensure_default_subscriptions()?;
            // Full revaluation only when the shipped pricing table changed.
            let _ = pricing::reprice_if_rules_changed(&database)?;
            let _ = activity_tracking::ensure_bridge_token(&database)?;

            app.manage(AppState {
                database: database.clone(),
                device_id: device.id.clone(),
                last_scan: Arc::new(Mutex::new(ScanReport::default())),
                scan_lock: Arc::new(Mutex::new(())),
                local_lock: Arc::new(Mutex::new(())),
                full_passes: Arc::default(),
                quota_runtime: Arc::new(quota::QuotaRuntime::default()),
                ui: Arc::default(),
                diagnostics: Arc::default(),
                discovery: Arc::default(),
                discovery_wake: Arc::default(),
                tray_refreshed: Arc::default(),
                window_generation: Arc::default(),
                webview_released: Arc::default(),
                released_generation: Arc::default(),
                lifecycle: Arc::new(std::sync::Mutex::new(
                    lifecycle::LifecycleJournal::from_env(),
                )),
            });
            journal(
                app.handle(),
                "started",
                serde_json::json!({ "releaseAfterSecs": lifecycle::release_after().as_secs() }),
                |_| {},
            );

            build_tray(app)?;

            activity_tracking::start_browser_bridge(database.clone(), device.id.clone());
            let activity_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Some(state) = activity_handle.try_state::<AppState>() {
                    let database = state.database.clone();
                    let device_id = state.device_id.clone();
                    if let Ok(Ok(inserted)) = tauri::async_runtime::spawn_blocking(move || {
                        activity_tracking::record_claude_minute_if_active(&database, &device_id)
                    })
                    .await
                        && inserted
                    {
                        notify_data_changed(&activity_handle);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                }
            });

            let collection_handle = app.handle().clone();
            tauri::async_runtime::spawn(collection_loop(collection_handle));
            let discovery_handle = app.handle().clone();
            tauri::async_runtime::spawn(discovery_loop(discovery_handle));

            let sync_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut failures = 0_u32;
                loop {
                    tokio::time::sleep(runtime::sync_delay(failures)).await;
                    let Some(state) = sync_handle.try_state::<AppState>() else {
                        continue;
                    };
                    if !auth::status().signed_in {
                        failures = 0;
                        continue;
                    }
                    let outcome = sync::sync_now(&state.database).await;
                    match &outcome {
                        Ok(report) => {
                            failures = 0;
                            if sync_changed_data(report) {
                                notify_data_changed(&sync_handle);
                            }
                        }
                        Err(sync::SyncError::Auth(auth::AuthError::SessionExpired)) => {
                            failures = 0;
                            notify_data_changed(&sync_handle);
                        }
                        Err(_) => failures = failures.saturating_add(1),
                    }
                    let mut diagnostics = lock(&state.diagnostics);
                    diagnostics.sync.runs += 1;
                    diagnostics.sync.consecutive_failures = failures;
                    if failures > 0 {
                        diagnostics.sync.total_failures += 1;
                    }
                    diagnostics.sync.next_delay_secs = runtime::sync_delay(failures).as_secs();
                }
            });
            let quota_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                while let Some(state) = quota_handle.try_state::<AppState>() {
                    refresh_quotas(&quota_handle, &state).await;
                    tokio::time::sleep(quota::POLL_INTERVAL).await;
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            let app = window.app_handle();
            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    let close_to_tray = window
                        .try_state::<AppState>()
                        .and_then(|state| state.database.setting("close_to_tray").ok().flatten())
                        .is_none_or(|value| value == "true");
                    let visible_before = window.is_visible().ok();
                    if close_to_tray {
                        api.prevent_close();
                        let hide_error = window.hide().err().map(|error| error.to_string());
                        journal(
                            app,
                            "close_requested",
                            serde_json::json!({
                                "closeToTray": true,
                                "nativeVisibleBefore": visible_before,
                                "hideError": hide_error,
                                "nativeVisibleAfter": window.is_visible().ok(),
                            }),
                            |counters| {
                                counters.close_requests += 1;
                                counters.closes_to_tray += 1;
                            },
                        );
                        dashboard_hidden(app);
                    } else {
                        journal(
                            app,
                            "close_requested",
                            serde_json::json!({
                                "closeToTray": false,
                                "nativeVisibleBefore": visible_before,
                            }),
                            |counters| counters.close_requests += 1,
                        );
                    }
                }
                WindowEvent::Focused(focused) => {
                    if *focused {
                        set_window_visible(app, true);
                    }
                    journal(
                        app,
                        "focus",
                        serde_json::json!({
                            "focused": focused,
                            "nativeVisible": window.is_visible().ok(),
                        }),
                        |counters| {
                            if *focused {
                                counters.focus_gained += 1;
                            } else {
                                counters.focus_lost += 1;
                            }
                        },
                    );
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::dashboard_snapshot,
            commands::configure_local_runtime,
            commands::test_local_runtime,
            commands::cache_efficiency,
            commands::scan_now,
            commands::activity_page,
            commands::session_page,
            commands::session_detail,
            commands::save_subscription,
            commands::rename_device,
            commands::get_setting,
            commands::set_setting,
            commands::activity_tracking_status,
            commands::auth_status,
            commands::auth_sign_in,
            commands::auth_request_access,
            commands::auth_sign_out,
            commands::sync_now,
            commands::claude_quota_status,
            commands::set_claude_quota_enabled,
            commands::refresh_claude_quota,
            commands::grok_quota_status,
            commands::set_grok_quota_enabled,
            commands::refresh_grok_quota,
            commands::set_dashboard_visibility,
            commands::collector_diagnostics,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ArcMeter");
    app.run(|handle, event| match event {
        RunEvent::Resumed => {
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let Some(state) = handle.try_state::<AppState>() else {
                    return;
                };
                refresh_quotas(&handle, &state).await;
            });
        }
        // The dashboard webview may have been released while ArcMeter lives in the
        // tray; that must not quit the app. Explicit quits carry an exit code.
        RunEvent::ExitRequested { code, api, .. } => {
            let released = handle
                .try_state::<AppState>()
                .is_some_and(|state| state.webview_released.load(Ordering::SeqCst));
            let prevent = code.is_none() && released;
            if prevent {
                api.prevent_exit();
            }
            journal(
                handle,
                "exit_requested",
                serde_json::json!({
                    "code": code,
                    "webviewReleased": released,
                    "prevented": prevent,
                    "webviewWindows": handle.webview_windows().len(),
                }),
                |counters| {
                    if prevent {
                        counters.exits_prevented += 1;
                    } else {
                        counters.exits_allowed += 1;
                    }
                },
            );
        }
        RunEvent::Exit => journal(handle, "exit", serde_json::json!({}), |_| {}),
        RunEvent::WindowEvent {
            ref label,
            event: WindowEvent::Destroyed,
            ..
        } if label == "main" => main_window_destroyed(handle),
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows,
            ..
        } => {
            journal(
                handle,
                "reopen",
                serde_json::json!({ "hasVisibleWindows": has_visible_windows }),
                |counters| counters.reopen_events += 1,
            );
            show_main_window(handle, ShowSource::DockReopen);
        }
        _ => {}
    });
}

#[cfg(not(test))]
async fn refresh_quotas(app: &tauri::AppHandle, state: &AppState) {
    if quota::is_enabled(&state.database) {
        // Runs at startup, on a timer and after sleep: never ask for Keychain access here.
        let result = quota::refresh_claude(
            &state.database,
            &state.quota_runtime,
            keychain::Interaction::Never,
        )
        .await;
        notify_quota_changed(app, result);
    }
    if quota::is_grok_enabled(&state.database) {
        let result = quota::refresh_grok(&state.database, &state.quota_runtime).await;
        notify_quota_changed(app, result);
    }
}

#[cfg(not(test))]
fn sync_changed_data(report: &sync::SyncReport) -> bool {
    report.uploaded_events > 0
        || report.downloaded_events > 0
        || report.downloaded_devices > 0
        || report.synced_subscriptions > 0
        || report.uploaded_quota_snapshots > 0
        || report.downloaded_quota_snapshots > 0
}

/// Delivers a "data changed" notification to a visible dashboard, or coalesces it into
/// one refresh for when the dashboard becomes visible again.
#[cfg(not(test))]
pub(crate) fn notify_data_changed(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if lock(&state.ui).on_change() {
        let _ = app.emit("arcmeter://data-changed", ());
    }
}

#[cfg(not(test))]
fn notify_quota_changed(app: &tauri::AppHandle, payload: quota::ProviderQuotaState) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    lock(&state.diagnostics).quota_refreshes += 1;
    // While hidden, the coalesced refresh reloads quota state together with the rest.
    if lock(&state.ui).on_change() {
        let _ = app.emit("arcmeter://quota-changed", payload);
    }
}

#[cfg(not(test))]
pub(crate) fn set_window_visible(app: &tauri::AppHandle, visible: bool) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if visible {
        state.window_generation.fetch_add(1, Ordering::SeqCst);
    }
    if lock(&state.ui).set_window_visible(visible) {
        let _ = app.emit("arcmeter://data-changed", ());
    }
}

#[cfg(not(test))]
pub(crate) fn set_document_visible(app: &tauri::AppHandle, visible: bool) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if lock(&state.ui).set_document_visible(visible) {
        let _ = app.emit("arcmeter://data-changed", ());
    }
}

/// Appends a window lifecycle event to the journal (and its log file, if enabled).
#[cfg(not(test))]
fn journal(
    app: &tauri::AppHandle,
    event: &'static str,
    detail: serde_json::Value,
    count: impl FnOnce(&mut lifecycle::LifecycleCounters),
) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let generation = state.window_generation.load(Ordering::SeqCst);
    let mut journal = lock(&state.lifecycle);
    count(&mut journal.counters);
    journal.record(event, generation, detail);
}

/// The dashboard was hidden to the tray. Its WebKit processes are released after a
/// grace period so a background ArcMeter does not keep a rendered dashboard alive.
#[cfg(not(test))]
fn dashboard_hidden(app: &tauri::AppHandle) {
    set_window_visible(app, false);
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let generation = state.window_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let delay = lifecycle::release_after();
    journal(
        app,
        "release_scheduled",
        serde_json::json!({ "afterSecs": delay.as_secs(), "scheduledGeneration": generation }),
        |counters| counters.releases_scheduled += 1,
    );
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        let window = app.get_webview_window("main");
        let check = lifecycle::ReleaseCheck {
            scheduled_generation: generation,
            current_generation: state.window_generation.load(Ordering::SeqCst),
            ui_visible: lock(&state.ui).visible(),
            native_visible: window.as_ref().and_then(|window| window.is_visible().ok()),
            window_present: window.is_some(),
        };
        let decision = lifecycle::release_decision(check);
        let detail = serde_json::json!({
            "scheduledGeneration": check.scheduled_generation,
            "currentGeneration": check.current_generation,
            "uiVisible": check.ui_visible,
            "nativeVisible": check.native_visible,
            "windowPresent": check.window_present,
            "decision": decision,
        });
        let (Some(window), lifecycle::ReleaseDecision::Release) = (window, decision) else {
            journal(&app, "release_cancelled", detail, |counters| {
                counters.releases_cancelled += 1;
            });
            return;
        };
        state.webview_released.store(true, Ordering::SeqCst);
        *lock(&state.released_generation) = Some(generation);
        match window.destroy() {
            Ok(()) => {
                lock(&state.diagnostics).webview_releases += 1;
                journal(&app, "release_requested", detail, |counters| {
                    counters.releases_requested += 1;
                });
            }
            Err(error) => {
                state.webview_released.store(false, Ordering::SeqCst);
                *lock(&state.released_generation) = None;
                let mut detail = detail;
                detail["error"] = serde_json::Value::String(error.to_string());
                journal(&app, "release_failed", detail, |counters| {
                    counters.release_errors += 1;
                });
            }
        }
    });
}

/// The main window is gone. When this was a release and the dashboard was asked for
/// again while the destroy was in flight, build it again so the request is honoured.
#[cfg(not(test))]
fn main_window_destroyed(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let released = lock(&state.released_generation).take();
    let generation = state.window_generation.load(Ordering::SeqCst);
    let reopen = lifecycle::reopen_after_destroy(released, generation);
    journal(
        app,
        "webview_destroyed",
        serde_json::json!({
            "releasedGeneration": released,
            "byRelease": released.is_some(),
            "webviewWindows": app.webview_windows().len(),
            "webviewReleased": state.webview_released.load(Ordering::SeqCst),
            "reopenRequestedDuringRelease": reopen,
        }),
        |counters| counters.webviews_destroyed += 1,
    );
    if reopen {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            show_main_window(&app, ShowSource::ReleaseRace);
        });
    }
}

#[cfg(not(test))]
async fn collection_loop(app: tauri::AppHandle) {
    use collectors::watch::{SourceWatcher, WatchSignal};
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<WatchSignal>();
    // Keeps the channel open even when the watcher (and its sender) is gone.
    let _keep_open = sender.clone();
    let start_watcher = |sender: tokio::sync::mpsc::UnboundedSender<WatchSignal>| {
        SourceWatcher::start(&collectors::watch_roots(), move |signal| {
            let _ = sender.send(signal);
        })
    };
    let mut watcher = start_watcher(sender.clone());
    record_watcher(&app, &watcher);

    run_collection(&app, ScanScope::Full, None).await;
    let mut debouncer = runtime::Debouncer::default();
    let mut next_full = Instant::now() + runtime::FULL_RECONCILE_INTERVAL;
    let mut next_poll = Instant::now() + runtime::FALLBACK_POLL_INTERVAL;
    loop {
        if app.try_state::<AppState>().is_none() {
            return;
        }
        let polling = watcher.as_ref().map_or(true, |watcher| !watcher.healthy());
        let mut wake = next_full;
        if polling {
            wake = wake.min(next_poll);
        }
        if let Some(deadline) = debouncer.deadline() {
            wake = wake.min(deadline);
        }
        tokio::select! {
            signal = receiver.recv() => {
                let now = Instant::now();
                if let Some(state) = app.try_state::<AppState>() {
                    lock(&state.diagnostics).watch_events += 1;
                }
                match signal {
                    Some(WatchSignal::Paths(paths)) => debouncer.push_paths(paths, now),
                    Some(WatchSignal::Rescan) => debouncer.push_rescan(now),
                    None => {}
                }
                continue;
            }
            _ = tokio::time::sleep_until(wake.into()) => {}
        }
        let now = Instant::now();
        if now >= next_full {
            match watcher.as_mut() {
                Ok(watcher) => {
                    watcher.watch_missing();
                }
                Err(_) => watcher = start_watcher(sender.clone()),
            }
            record_watcher(&app, &watcher);
            // Reconciliation covers anything still pending.
            debouncer = runtime::Debouncer::default();
            run_collection(&app, ScanScope::Full, None).await;
            next_full = Instant::now() + runtime::FULL_RECONCILE_INTERVAL;
            next_poll = Instant::now() + runtime::FALLBACK_POLL_INTERVAL;
            continue;
        }
        if let Some(changes) = debouncer.take_if_due(now) {
            if changes.rescan {
                run_collection(&app, ScanScope::Full, None).await;
                next_full = Instant::now() + runtime::FULL_RECONCILE_INTERVAL;
            } else if !changes.paths.is_empty() {
                run_collection(&app, ScanScope::Paths(changes.paths), None).await;
            }
        }
        if polling && Instant::now() >= next_poll {
            run_collection(&app, ScanScope::Light, None).await;
            next_poll = Instant::now() + runtime::FALLBACK_POLL_INTERVAL;
        }
    }
}

#[cfg(not(test))]
fn record_watcher(
    app: &tauri::AppHandle,
    watcher: &Result<collectors::watch::SourceWatcher, String>,
) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let mut diagnostics = lock(&state.diagnostics);
    match watcher {
        Ok(watcher) if watcher.healthy() => {
            diagnostics.watcher = "events".into();
            diagnostics.watcher_error = None;
            diagnostics.watched_roots = watcher.watched_count();
        }
        Ok(watcher) => {
            diagnostics.watcher = "degraded_polling".into();
            diagnostics.watcher_error = watcher.last_error();
            diagnostics.watched_roots = watcher.watched_count();
        }
        Err(error) => {
            diagnostics.watcher = "polling".into();
            diagnostics.watcher_error = Some(error.clone());
            diagnostics.watched_roots = 0;
        }
    }
}

/// Runs one collection pass. With a `join` ticket (explicit "collect now" requests),
/// a full pass that completed while this request waited is reused instead.
#[cfg(not(test))]
pub(crate) async fn run_collection(
    app: &tauri::AppHandle,
    scope: ScanScope,
    join: Option<runtime::JoinTicket>,
) -> Option<ScanReport> {
    let state = app.try_state::<AppState>()?;
    let _guard = state.scan_lock.lock().await;
    if let Some(ticket) = join
        && state.full_passes.satisfied(ticket)
    {
        return Some(state.last_scan.lock().await.clone());
    }
    let full = scope == ScanScope::Full;
    if full {
        state.full_passes.begin();
    }
    let database = state.database.clone();
    let device_id = state.device_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        collectors::scan(&database, &device_id, &scope)
    })
    .await;
    if full {
        state.full_passes.finish();
    }
    let (report, stats) = result.ok()?;
    *state.last_scan.lock().await = report.clone();
    lock(&state.diagnostics).record_pass(&stats);
    let changed = stats.changed_ledger();
    refresh_tray_if_needed(app, &state, changed).await;
    if changed {
        notify_data_changed(app);
    }
    Some(report)
}

#[cfg(not(test))]
async fn discovery_loop(app: tauri::AppHandle) {
    loop {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        let enabled = local_models::enabled_providers(&state.database).unwrap_or_default();
        let now = Instant::now();
        let due = lock(&state.discovery).due(&enabled, now);
        if !due.is_empty() {
            probe_local_runtimes(&app, &state, Some(&due)).await;
        }
        let next = lock(&state.discovery)
            .next_due(&enabled)
            .unwrap_or(now + runtime::DISCOVERY_IDLE)
            .max(Instant::now() + Duration::from_secs(1));
        let wake = state.discovery_wake.clone();
        tokio::select! {
            _ = tokio::time::sleep_until(next.into()) => {}
            _ = wake.notified() => {}
        }
    }
}

/// Probes local runtimes (all enabled ones when `only` is `None`), records their
/// cadence and refreshes the tray/dashboard when something changed.
#[cfg(not(test))]
pub(crate) async fn probe_local_runtimes(
    app: &tauri::AppHandle,
    state: &AppState,
    only: Option<&[String]>,
) {
    let _guard = state.local_lock.lock().await;
    let Ok(outcome) =
        local_models::refresh_providers(&state.database, &state.device_id, only).await
    else {
        return;
    };
    let now = Instant::now();
    {
        let mut scheduler = lock(&state.discovery);
        for probe in &outcome.probes {
            scheduler.record(
                &probe.provider,
                &probe.status,
                probe.model_loaded,
                probe.changed,
                now,
            );
        }
        let mut diagnostics = lock(&state.diagnostics);
        diagnostics.discovery = scheduler.snapshot();
        diagnostics.discovery_probes += outcome.probes.len() as u64;
        if outcome.history_read {
            diagnostics.omlx_history_reads += 1;
        } else {
            diagnostics.omlx_history_skipped += 1;
        }
    }
    if outcome.changed() {
        refresh_tray_if_needed(app, state, true).await;
        notify_data_changed(app);
    }
}

/// Recomputes the tray summary (two dashboard queries) only when the ledger or local
/// runtimes changed, the local day rolled over, or it is older than the safety window.
/// Returns whether it was refreshed.
#[cfg(not(test))]
async fn refresh_tray_if_needed(app: &tauri::AppHandle, state: &AppState, changed: bool) -> bool {
    const TRAY_MAX_AGE: Duration = Duration::from_secs(15 * 60);
    let today = chrono::Local::now().date_naive();
    let due = changed
        || lock(&state.tray_refreshed)
            .is_none_or(|(day, at)| day != today || at.elapsed() >= TRAY_MAX_AGE);
    if !due {
        lock(&state.diagnostics).tray_refreshes_skipped += 1;
        return false;
    }
    let database = state.database.clone();
    let report = state.last_scan.lock().await.clone();
    let Ok(Ok((today_snapshot, month))) =
        tauri::async_runtime::spawn_blocking(move || summarize(&database, &report)).await
    else {
        return false;
    };
    update_tray_summary(app, &today_snapshot, &month);
    *lock(&state.tray_refreshed) = Some((today, Instant::now()));
    lock(&state.diagnostics).tray_refreshes += 1;
    true
}

#[cfg(not(test))]
fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let today = MenuItem::with_id(
        app,
        "today_summary",
        "Today · collecting usage…",
        false,
        None::<&str>,
    )?;
    let codex = MenuItem::with_id(app, "codex_summary", "Codex · —", false, None::<&str>)?;
    let claude = MenuItem::with_id(app, "claude_summary", "Claude · —", false, None::<&str>)?;
    let grok = MenuItem::with_id(app, "grok_summary", "Grok · —", false, None::<&str>)?;
    let gemini = MenuItem::with_id(app, "gemini_summary", "Gemini · —", false, None::<&str>)?;
    let local = MenuItem::with_id(
        app,
        "local_summary",
        "Local · discovering runtimes…",
        false,
        None::<&str>,
    )?;
    let month = MenuItem::with_id(
        app,
        "month_summary",
        "This month · local-first",
        false,
        None::<&str>,
    )?;
    let open = MenuItem::with_id(app, "open", "Open ArcMeter", true, None::<&str>)?;
    let sync = MenuItem::with_id(app, "sync", "Sync Now", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &today, &codex, &claude, &grok, &gemini, &local, &month, &open, &sync, &quit,
        ],
    )?;

    TrayIconBuilder::new()
        .tooltip(&app.package_info().name)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app, ShowSource::TrayMenu),
            "sync" => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let Some(state) = app.try_state::<AppState>() else {
                        return;
                    };
                    // The user just asked to sync, so macOS may ask for the saved sign-in now.
                    if auth::status().approval_required {
                        let _ = auth::request_access().await;
                    }
                    match sync::sync_now(&state.database).await {
                        Ok(_) | Err(sync::SyncError::Auth(auth::AuthError::SessionExpired)) => {
                            notify_data_changed(&app);
                        }
                        Err(_) => {}
                    }
                });
            }
            "quit" => {
                journal(
                    app,
                    "quit_requested",
                    serde_json::json!({ "source": "tray" }),
                    |_| {},
                );
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle(), ShowSource::TrayClick);
            }
        })
        .build(app)?;
    app.manage(TraySummary {
        today,
        codex,
        claude,
        grok,
        gemini,
        local,
        month,
    });
    Ok(())
}

#[cfg(not(test))]
fn summarize(
    database: &Database,
    report: &ScanReport,
) -> db::Result<(DashboardSnapshot, DashboardSnapshot)> {
    let today = analytics::dashboard(database, "today", report)?;
    let month = analytics::dashboard(database, "month", report)?;
    Ok((today, month))
}

#[cfg(not(test))]
fn update_tray_summary(
    app: &tauri::AppHandle,
    today: &DashboardSnapshot,
    month: &DashboardSnapshot,
) {
    let Some(tray) = app.try_state::<TraySummary>() else {
        return;
    };
    let _ = tray.today.set_text(format!(
        "Today · {} telemetry tokens (may overlap)",
        compact_tokens(today.metrics.measured_tokens_today)
    ));
    let _ = tray
        .codex
        .set_text(provider_summary(today, "codex", "Codex"));
    let _ = tray
        .claude
        .set_text(provider_summary(today, "claude", "Claude"));
    let _ = tray.grok.set_text(provider_summary(today, "grok", "Grok"));
    let _ = tray
        .gemini
        .set_text(provider_summary(today, "gemini", "Gemini"));
    let loaded = today
        .local_models
        .runtimes
        .iter()
        .filter(|r| r.enabled && r.status == "healthy")
        .flat_map(|r| &r.models)
        .filter(|m| m.loaded == Some(true))
        .count();
    let _ = tray.local.set_text(format!(
        "Local runtime · {} tokens · {loaded} loaded",
        compact_tokens(today.telemetry.runtime_tokens)
    ));
    let _ = tray.month.set_text(format!(
        "This month · {} telemetry tokens (may overlap)",
        compact_tokens(month.metrics.measured_tokens_month)
    ));
}

#[cfg(not(test))]
fn provider_summary(snapshot: &DashboardSnapshot, provider: &str, label: &str) -> String {
    let tokens = snapshot
        .by_provider
        .iter()
        .find(|item| item.key == provider)
        .map_or(0, |item| item.tokens);
    format!("{label} · {}", compact_tokens(tokens))
}

#[cfg(not(test))]
fn compact_tokens(tokens: i64) -> String {
    let tokens = tokens.max(0) as f64;
    if tokens >= 1_000_000_000.0 {
        format!("{:.1}B", tokens / 1_000_000_000.0)
    } else if tokens >= 1_000_000.0 {
        format!("{:.1}M", tokens / 1_000_000.0)
    } else if tokens >= 1_000.0 {
        format!("{:.1}K", tokens / 1_000.0)
    } else {
        format!("{}", tokens as i64)
    }
}

#[cfg(not(test))]
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShowSource {
    TrayClick,
    TrayMenu,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    DockReopen,
    ReleaseRace,
}

#[cfg(not(test))]
pub(crate) fn show_main_window(app: &tauri::AppHandle, source: ShowSource) {
    if let Some(window) = app.get_webview_window("main") {
        let errors: Vec<String> = [window.show(), window.unminimize(), window.set_focus()]
            .into_iter()
            .filter_map(|result| result.err().map(|error| error.to_string()))
            .collect();
        set_window_visible(app, true);
        journal(
            app,
            "show_existing",
            serde_json::json!({
                "source": source,
                "errors": errors,
                "nativeVisible": window.is_visible().ok(),
            }),
            |counters| counters.shows_existing += 1,
        );
        return;
    }
    // The webview was released while hidden; build a fresh one from the config.
    let Some(config) = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .cloned()
    else {
        return;
    };
    match tauri::WebviewWindowBuilder::from_config(app, &config).and_then(|builder| builder.build())
    {
        Ok(window) => {
            if let Some(state) = app.try_state::<AppState>() {
                state.window_generation.fetch_add(1, Ordering::SeqCst);
                state.webview_released.store(false, Ordering::SeqCst);
                lock(&state.ui).webview_created();
            }
            let errors: Vec<String> = [window.show(), window.set_focus()]
                .into_iter()
                .filter_map(|result| result.err().map(|error| error.to_string()))
                .collect();
            journal(
                app,
                "webview_recreated",
                serde_json::json!({
                    "source": source,
                    "errors": errors,
                    "nativeVisible": window.is_visible().ok(),
                }),
                |counters| counters.webviews_recreated += 1,
            );
        }
        Err(error) => journal(
            app,
            "webview_recreate_failed",
            serde_json::json!({ "source": source, "error": error.to_string() }),
            |counters| counters.recreate_errors += 1,
        ),
    }
}
