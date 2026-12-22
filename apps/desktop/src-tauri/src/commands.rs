use crate::AppState;
use crate::analytics::{self, ActivityItem, DashboardSnapshot};
use crate::auth::{self, AuthStatus};
use crate::collectors::{self, ScanReport};
use crate::db::Subscription;
use tauri::State;

#[tauri::command]
pub async fn dashboard_snapshot(
    range: String,
    state: State<'_, AppState>,
) -> Result<DashboardSnapshot, String> {
    let database = state.database.clone();
    let scan = state.last_scan.lock().await.clone();
    tauri::async_runtime::spawn_blocking(move || analytics::dashboard(&database, &range, &scan))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn cache_efficiency(
    range: String,
    provider: Option<String>,
    state: State<'_, AppState>,
) -> Result<crate::cache_efficiency::CacheEfficiencyReport, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cache_efficiency::report(&database, &range, provider.as_deref())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

/// Explicit "collect now". Joins a full pass that is already running (single-flight)
/// instead of queueing a second identical one.
#[tauri::command]
pub async fn scan_now(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ScanReport, String> {
    let ticket = state.full_passes.ticket();
    crate::probe_local_runtimes(&app, &state, None).await;
    crate::run_collection(&app, collectors::ScanScope::Full, Some(ticket))
        .await
        .ok_or_else(|| "Collection is unavailable".to_owned())
}

#[tauri::command]
pub async fn configure_local_runtime(
    provider: String,
    enabled: bool,
    endpoint: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _guard = state.local_lock.lock().await;
    crate::local_models::configure(&state.database, &provider, enabled, endpoint.as_deref())
        .map_err(|e| e.to_string())?;
    // Probe the new configuration promptly instead of waiting out a backoff.
    crate::lock(&state.discovery).reset(&provider);
    state.discovery_wake.notify_one();
    Ok(())
}

#[tauri::command]
pub async fn test_local_runtime(
    provider: String,
    endpoint: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    // Tests the draft value without persisting it or changing analytics.
    let _guard = state.local_lock.lock().await;
    if !crate::local_models::providers::PROVIDERS.contains(&provider.as_str()) {
        return Err("Unsupported runtime".into());
    }
    crate::local_models::providers::detect(&provider, &endpoint)
        .await
        .map(|models| format!("Connected · {} models available", models.len()))
        .map_err(str::to_owned)
}

/// The dashboard reports `document.visibilityState` so background changes are coalesced
/// while it is hidden, minimized or occluded.
#[tauri::command]
pub fn set_dashboard_visibility(visible: bool, app: tauri::AppHandle) {
    crate::set_document_visible(&app, visible);
}

/// Lightweight internal counters for collector, scheduler and UI notification work.
#[tauri::command]
pub fn collector_diagnostics(state: State<'_, AppState>) -> crate::runtime::RuntimeDiagnostics {
    let mut diagnostics = crate::lock(&state.diagnostics).clone();
    diagnostics.ui = crate::lock(&state.ui).clone();
    diagnostics.lifecycle = crate::lock(&state.lifecycle).snapshot();
    diagnostics.discovery = crate::lock(&state.discovery).snapshot();
    diagnostics
}

#[tauri::command]
pub async fn activity_page(
    range: String,
    limit: i64,
    offset: i64,
    state: State<'_, AppState>,
) -> Result<Vec<ActivityItem>, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        analytics::activity_page(&database, &range, limit, offset)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn session_page(
    query: crate::sessions::SessionQuery,
    state: State<'_, AppState>,
) -> Result<crate::sessions::SessionPage, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || crate::sessions::session_page(&database, query))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn session_detail(
    provider: String,
    source: String,
    native_session_id: String,
    limit: i64,
    offset: i64,
    state: State<'_, AppState>,
) -> Result<crate::sessions::SessionDetail, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::sessions::session_detail(
            &database,
            provider,
            source,
            native_session_id,
            limit,
            offset,
        )
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn save_subscription(
    subscription: Subscription,
    state: State<'_, AppState>,
) -> Result<Vec<Subscription>, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        database.save_subscription(&subscription)?;
        database.subscriptions()
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn rename_device(
    name: String,
    state: State<'_, AppState>,
) -> Result<crate::device::Device, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || database.rename_device(&name))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn get_setting(
    key: String,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || database.setting(&key))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn set_setting(
    key: String,
    value: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || database.set_setting(&key, &value))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn activity_tracking_status(
    state: State<'_, AppState>,
) -> Result<crate::activity_tracking::ActivityTrackingStatus, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || crate::activity_tracking::status(&database))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn auth_status() -> AuthStatus {
    auth::status()
}

#[tauri::command]
pub async fn auth_sign_in(email: String, password: String) -> Result<AuthStatus, String> {
    auth::sign_in(&email, &password)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn auth_request_access() -> Result<AuthStatus, String> {
    auth::request_access()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn auth_sign_out() -> Result<AuthStatus, String> {
    auth::sign_out().await.map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn sync_now(
    state: State<'_, AppState>,
) -> Result<crate::sync::SyncReport, crate::sync::SyncCommandError> {
    let database = state.database.clone();
    crate::sync::sync_now(&database).await.map_err(Into::into)
}

#[tauri::command]
pub async fn claude_quota_status(
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    crate::quota::load_state(&state.database).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn set_claude_quota_enabled(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    crate::quota::set_enabled(&state.database, enabled).map_err(|error| error.to_string())?;
    if enabled {
        Ok(crate::quota::refresh_claude(
            &state.database,
            &state.quota_runtime,
            crate::keychain::Interaction::Allowed,
        )
        .await)
    } else {
        crate::quota::load_state(&state.database).map_err(|error| error.to_string())
    }
}

#[tauri::command]
pub async fn refresh_claude_quota(
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    Ok(crate::quota::refresh_claude(
        &state.database,
        &state.quota_runtime,
        crate::keychain::Interaction::Allowed,
    )
    .await)
}

#[tauri::command]
pub async fn grok_quota_status(
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    crate::quota::load_grok_state(&state.database).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn set_grok_quota_enabled(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    crate::quota::set_grok_enabled(&state.database, enabled).map_err(|error| error.to_string())?;
    if enabled {
        Ok(crate::quota::refresh_grok(&state.database, &state.quota_runtime).await)
    } else {
        crate::quota::load_grok_state(&state.database).map_err(|error| error.to_string())
    }
}

#[tauri::command]
pub async fn refresh_grok_quota(
    state: State<'_, AppState>,
) -> Result<crate::quota::ProviderQuotaState, String> {
    Ok(crate::quota::refresh_grok(&state.database, &state.quota_runtime).await)
}
