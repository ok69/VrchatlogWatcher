use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::autostart::{self, AutostartStatus};
use crate::config::{Config, ConfigError};
use crate::config_service::ConfigSnapshot;
use crate::history_export::{
    build_export, now_export_timestamp, parse_query_date, ExportFormat, ExportOptions,
};
use crate::history_stats::{compute_history_stats, filter_history, HistoryFilter};
use crate::history_store::{
    merge_imported_history, save_history_file, save_import_history_file, scan_past_logs_with_options,
    today_ymd, trim_history_deque, ImportScan, ImportScanOptions,
};
use crate::metadata::fetch_video_metadata;
use crate::models::{AppState, HistoryEntry, RelayEvent, RelayUiMessage, UrlDetectedEvent};
use crate::rejected_events::{format_unix_local, now_unix, sorted_events, RejectedEvent};
use crate::security::{api_defense_middleware, ApiDefense, ApiError};
use crate::tray::{TrayPlayback, TrayStatus};
use crate::update_checker::{run_update_check, view_update_status, UpdateStatus};

const MAX_IMPORT_ENRICH_COUNT: usize = 60;

const RELAY_HTML: &str = include_str!("relay.html");

#[derive(Debug, Serialize)]
struct HistoryApiResponse {
    detailed_log_mode: bool,
    entries: Vec<HistoryEntry>,
    /// Number of entries after filtering (== entries.len() here).
    total: usize,
}

/// Query parameters for `GET /api/history` and the export endpoint (§12):
/// free-text search plus favorite / world / service / status / date
/// filters. All are optional; absent means "no restriction".
#[derive(Debug, Deserialize, Default)]
struct HistoryQuery {
    q: Option<String>,
    favorite: Option<bool>,
    world: Option<String>,
    service: Option<String>,
    status: Option<String>,
    /// `YYYY-MM-DD` (or `YYYY/MM/DD`), inclusive.
    from: Option<String>,
    to: Option<String>,
}

fn history_filter_from_query(query: &HistoryQuery) -> Result<HistoryFilter, ApiError> {
    let parse = |value: &Option<String>, name: &str| -> Result<Option<(i32, u32, u32)>, ApiError> {
        match value {
            None => Ok(None),
            Some(v) => parse_query_date(v).map(Some).ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    format!("'{name}' must be a YYYY-MM-DD date"),
                )
            }),
        }
    };
    Ok(HistoryFilter {
        query: query.q.clone(),
        favorite: query.favorite,
        world: query.world.clone(),
        service: query.service.clone(),
        status: query.status.clone(),
        from: parse(&query.from, "from")?,
        to: parse(&query.to, "to")?,
    })
}

/// `PATCH /api/history/{id}` body: the favorite flag to set. When omitted
/// the flag is toggled.
#[derive(Debug, Deserialize, Default)]
struct FavoritePatchRequest {
    #[serde(default)]
    favorite: Option<bool>,
}

#[derive(Debug, Serialize)]
struct DeleteHistoryResponse {
    ok: bool,
    deleted: usize,
    remaining: usize,
}

#[derive(Debug, Serialize)]
struct DeleteOneHistoryResponse {
    ok: bool,
    deleted: u64,
    remaining: usize,
}

#[derive(Debug, Deserialize)]
struct DetailedModeRequest {
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct DetailedModeResponse {
    detailed_log_mode: bool,
}

#[derive(Debug, Serialize)]
struct ImportHistoryResponse {
    added: usize,
    total: usize,
}

#[derive(Debug, Serialize)]
struct CurrentVideo {
    url: String,
    status: String,
    browser_muted: bool,
}

/// `GET /api/status` (DESIGN.md §12): monitoring state, WS connections,
/// current video, config generation, and the last config error, if any.
#[derive(Debug, Serialize)]
struct StatusApiResponse {
    monitoring: bool,
    connected_clients: usize,
    current_video: Option<CurrentVideo>,
    config_generation: u64,
    config_error: Option<String>,
    using_defaults: bool,
    version: &'static str,
    autostart_enabled: bool,
    autostart_path_mismatch: bool,
    config_path: Option<String>,
    history_path: Option<String>,
}

#[derive(Debug, Serialize)]
struct ConfigApiResponse {
    generation: u64,
    config: Config,
    /// Set on PUT / reload when the port changed (client shows a restart
    /// notice); absent on plain GET.
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_required: Option<bool>,
}

#[derive(Debug, Serialize)]
struct MonitoringApiResponse {
    monitoring: bool,
}

#[derive(Debug, Serialize)]
struct AutostartApiResponse {
    enabled: bool,
    registered_path: Option<String>,
    path_mismatch: bool,
    supported: bool,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // `enabled` is read only on Windows (Linux returns 501 first).
struct AutostartApiRequest {
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct RejectedDomainsApiResponse {
    events: Vec<RejectedEvent>,
    pending_count: usize,
}

/// `POST /api/rejected-domains/{id}/allow` body: whether to reprocess the
/// event's latest URL immediately (the UI only offers this when the URL
/// was detected within the last 5 minutes, §5.2).
#[derive(Debug, Deserialize, Default)]
struct AllowRequest {
    #[serde(default)]
    reprocess: bool,
}

#[derive(Debug, Serialize)]
struct AllowApiResponse {
    ok: bool,
    domain: String,
    generation: u64,
    reprocessed: bool,
    pending_count: usize,
}

/// `POST /api/rejected-domains/{id}/ignore` body: `suppress_future`
/// mutes future toasts for the host (the event stays listed, §5.2).
#[derive(Debug, Deserialize, Default)]
struct IgnoreRequest {
    #[serde(default)]
    suppress_future: bool,
}

#[derive(Debug, Serialize)]
struct IgnoreApiResponse {
    ok: bool,
    suppressed: bool,
    pending_count: usize,
}

/// Builds the `axum::Router` for `/`, `/ws`, and the `/api/*` endpoints.
/// Every request passes Host validation; mutating requests additionally
/// require same-origin and the per-process CSRF token (DESIGN.md §14).
/// `port` is the actually bound local port, used for Host/Origin checks.
pub fn build_router(state: AppState, port: u16) -> Router {
    let defense = Arc::new(ApiDefense::new(port, state.csrf_token.clone()));
    Router::new()
        .route("/", get(relay_page_handler))
        .route("/ws", get(ws_handler))
        .route("/api/status", get(status_handler))
        .route("/api/config", get(get_config_handler).put(put_config_handler))
        .route("/api/config/reload", post(reload_config_handler))
        .route("/api/history", get(history_handler).delete(delete_history_handler))
        .route(
            "/api/history/:id",
            patch(patch_history_handler).delete(delete_one_history_handler),
        )
        .route("/api/history/stats", get(history_stats_handler))
        .route("/api/history/export", get(export_history_handler))
        .route("/api/history/import", post(import_history_handler))
        .route("/api/detailed-mode", post(detailed_mode_handler))
        .route("/api/monitoring/pause", post(pause_monitoring_handler))
        .route("/api/monitoring/resume", post(resume_monitoring_handler))
        .route(
            "/api/autostart",
            get(get_autostart_handler).post(set_autostart_handler),
        )
        .route("/api/shutdown", post(shutdown_handler))
        .route("/api/rejected-domains", get(rejected_domains_handler))
        .route(
            "/api/rejected-domains/:id/allow",
            post(allow_rejected_domain_handler),
        )
        .route(
            "/api/rejected-domains/:id/ignore",
            post(ignore_rejected_domain_handler),
        )
        .route(
            "/api/update",
            get(get_update_handler).post(post_update_handler),
        )
        .layer(middleware::from_fn_with_state(
            defense,
            api_defense_middleware,
        ))
        .with_state(state)
}

/// Binds the local relay server exclusively to `127.0.0.1:<port>`.
pub async fn bind_local_server(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(addr).await
}

async fn relay_page_handler(State(state): State<AppState>) -> Html<String> {
    // Embed the per-process CSRF token so the management UI can call
    // mutating APIs (DESIGN.md §14).
    //
    // Replace ONLY the meta tag's placeholder. relay.html also uses
    // "__CSRF_TOKEN__" as a sentinel inside csrfHeaders()
    // (`token !== "__CSRF_TOKEN__"`), which must stay intact: a blanket
    // replace rewrote the sentinel to the real token, making the check
    // always false so the UI sent no CSRF header at all (every mutating
    // UI call then got 403).
    Html(RELAY_HTML.replacen(
        "content=\"__CSRF_TOKEN__\"",
        &format!("content=\"{}\"", state.csrf_token),
        1,
    ))
}

async fn status_handler(State(state): State<AppState>) -> Json<StatusApiResponse> {
    let snapshot = state.config_service.snapshot();
    let current_video = {
        let event = state.latest_event.read().await.clone();
        let status = state.latest_status.read().await.clone();
        event.map(|e| CurrentVideo {
            url: e.url,
            status: status
                .as_ref()
                .map(|s| s.status.clone())
                .unwrap_or_else(|| "loading".to_string()),
            browser_muted: status.as_ref().map(|s| s.browser_muted).unwrap_or(false),
        })
    };
    // Autostart state is read from the registry itself (DESIGN.md §4), so
    // an entry disabled outside the app is reported correctly.
    let autostart = std::env::current_exe()
        .ok()
        .map(|exe| autostart::get_status(&exe))
        .unwrap_or_else(AutostartStatus::disabled);
    Json(StatusApiResponse {
        monitoring: state.monitoring_active.load(Ordering::SeqCst),
        connected_clients: state.connected_clients.load(Ordering::SeqCst),
        current_video,
        config_generation: state.config_service.generation(),
        config_error: snapshot.config_error.clone(),
        using_defaults: snapshot.using_defaults,
        version: env!("CARGO_PKG_VERSION"),
        autostart_enabled: autostart.enabled,
        autostart_path_mismatch: autostart.path_mismatch,
        config_path: state
            .config_path
            .as_ref()
            .map(|p| p.display().to_string()),
        history_path: state
            .history_path
            .as_ref()
            .map(|p| p.display().to_string()),
    })
}

/// Pushes the current monitoring/playback/warning state to the tray thread
/// (no-op when no tray is running). Used by the pause/resume handlers and
/// by main's status publisher.
pub async fn push_tray_status(state: &AppState) {
    let Some(tx) = &state.tray_status_tx else {
        return;
    };
    let playback = state
        .latest_status
        .read()
        .await
        .as_ref()
        .map(|s| match s.status.as_str() {
            "playing" => TrayPlayback::Playing,
            "failed" => TrayPlayback::Failed,
            "loading" => TrayPlayback::Loading,
            _ => TrayPlayback::Idle,
        })
        .unwrap_or(TrayPlayback::Idle);
    let warning = state.config_service.snapshot().config_error.is_some();
    let _ = tx.send(TrayStatus {
        monitoring: state.monitoring_active.load(Ordering::SeqCst),
        playback,
        warning,
    });
}

async fn get_config_handler(State(state): State<AppState>) -> Json<ConfigApiResponse> {
    let snapshot = state.config_service.snapshot();
    Json(ConfigApiResponse {
        generation: snapshot.generation,
        config: snapshot.config.clone(),
        restart_required: None,
    })
}

/// Applies a config snapshot to the live server-side state that the
/// handlers read (allowed domains, cooldown, detailed-log mode). The log
/// watcher and dispatcher pick the snapshot up in Stage 1 (hot reload).
pub async fn apply_config_snapshot(state: &AppState, snapshot: &ConfigSnapshot) {
    *state.allowed_domains.write().await = snapshot.config.allowed_domains.clone();
    state
        .cooldown_sec
        .store(snapshot.config.cooldown_sec, Ordering::SeqCst);
    state
        .detailed_log_mode
        .store(snapshot.config.detailed_log_mode, Ordering::SeqCst);
}

async fn put_config_handler(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<ConfigApiResponse>, ApiError> {
    // Optional optimistic-concurrency guard (DESIGN.md §7.1): when the
    // client sends the generation it based its edit on, a mismatch means
    // an external edit happened in between and the client must reload.
    let requested_generation = body.get("generation").and_then(|g| g.as_u64());
    let current = state.config_service.snapshot();
    if let Some(generation) = requested_generation {
        if generation != current.generation {
            return Err(ApiError::conflict(format!(
                "Config has changed (current generation is {}); reload and retry",
                current.generation
            )));
        }
    }

    // Merge semantics: fields absent from the request keep their current
    // values, so a partial PUT cannot silently reset unrelated settings.
    // (A nested object that is present replaces the whole section.)
    let serde_json::Value::Object(patch) = body else {
        return Err(ApiError::invalid_config(
            None,
            "Config body must be a JSON object",
        ));
    };
    let mut merged = serde_json::to_value(current.config.clone())
        .map_err(|e| ApiError::invalid_config(None, format!("Invalid config JSON: {e}")))?;
    if let Some(obj) = merged.as_object_mut() {
        for (key, value) in patch {
            obj.insert(key, value);
        }
    }
    let new_config: Config = serde_json::from_value(merged).map_err(|e| {
        ApiError::invalid_config(None, format!("Invalid config JSON: {e}"))
    })?;
    new_config.validate().map_err(|e| {
        ApiError::invalid_config(Some(e.field), e.message)
    })?;

    let restart_required = new_config.local_server_port != current.config.local_server_port;
    let snapshot = state.config_service.save(new_config).await.map_err(|e| {
        config_error_to_api_error(e)
    })?;
    apply_config_snapshot(&state, &snapshot).await;
    let _ = state.ui_tx.send(RelayUiMessage::ConfigChanged {
        generation: snapshot.generation,
        restart_required,
    });
    info!(
        "Configuration saved (generation {})",
        snapshot.generation
    );
    Ok(Json(ConfigApiResponse {
        generation: snapshot.generation,
        config: snapshot.config.clone(),
        restart_required: Some(restart_required),
    }))
}

async fn reload_config_handler(
    State(state): State<AppState>,
) -> Result<Json<ConfigApiResponse>, ApiError> {
    let before = state.config_service.snapshot();
    match state.config_service.reload().await {
        Ok(snapshot) => {
            let restart_required =
                snapshot.config.local_server_port != before.config.local_server_port;
            apply_config_snapshot(&state, &snapshot).await;
            let _ = state.ui_tx.send(RelayUiMessage::ConfigChanged {
                generation: snapshot.generation,
                restart_required,
            });
            info!(
                "Configuration reloaded from disk (generation {})",
                snapshot.generation
            );
            Ok(Json(ConfigApiResponse {
                generation: snapshot.generation,
                config: snapshot.config.clone(),
                restart_required: Some(restart_required),
            }))
        }
        // The previous good snapshot keeps running; the error is recorded
        // in the snapshot and visible via GET /api/status.
        Err(err) => Err(config_error_to_api_error(err)),
    }
}

fn config_error_to_api_error(err: ConfigError) -> ApiError {
    match err {
        ConfigError::Validation(v) => ApiError::invalid_config(Some(v.field), v.message),
        ConfigError::Json(err) => {
            ApiError::invalid_config(None, format!("Invalid config JSON: {err}"))
        }
        ConfigError::Io(err) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_load_error",
            err.to_string(),
        ),
    }
}

/// Pauses URL detection only (DESIGN.md §12); history viewing and the API
/// keep working. CSRF-protected by the middleware.
async fn pause_monitoring_handler(
    State(state): State<AppState>,
) -> Json<MonitoringApiResponse> {
    state.monitoring_active.store(false, Ordering::SeqCst);
    state.relay_drivers.lock().unwrap().pending = None;
    let _ = state.ui_tx.send(state.status_changed_message());
    push_tray_status(&state).await;
    info!("Monitoring paused");
    Json(MonitoringApiResponse { monitoring: false })
}

async fn resume_monitoring_handler(
    State(state): State<AppState>,
) -> Json<MonitoringApiResponse> {
    state.monitoring_active.store(true, Ordering::SeqCst);
    let _ = state.ui_tx.send(state.status_changed_message());
    push_tray_status(&state).await;
    info!("Monitoring resumed");
    Json(MonitoringApiResponse { monitoring: true })
}

fn autostart_response() -> AutostartApiResponse {
    let status = std::env::current_exe()
        .ok()
        .map(|exe| autostart::get_status(&exe))
        .unwrap_or_else(AutostartStatus::disabled);
    AutostartApiResponse {
        enabled: status.enabled,
        registered_path: status.registered_path,
        path_mismatch: status.path_mismatch,
        #[cfg(windows)]
        supported: true,
        #[cfg(not(windows))]
        supported: false,
    }
}

async fn get_autostart_handler() -> Json<AutostartApiResponse> {
    Json(autostart_response())
}

async fn set_autostart_handler(
    Json(req): Json<AutostartApiRequest>,
) -> Result<Json<AutostartApiResponse>, ApiError> {
    #[cfg(not(windows))]
    {
        let _ = req;
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_platform",
            "Automatic startup is only supported on Windows",
        ));
    }
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "exe_path_error",
                e.to_string(),
            )
        })?;
        autostart::set_enabled(req.enabled, &exe).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "autostart_error",
                e,
            )
        })?;
        info!("Autostart set to {}", req.enabled);
        Ok(Json(autostart_response()))
    }
}

/// Graceful shutdown requested by `--quit` (via the running server).
/// Responds immediately; the actual shutdown signal is sent after a short
/// delay so the response is flushed first. CSRF-protected by the middleware.
async fn shutdown_handler(State(state): State<AppState>) -> Json<serde_json::Value> {
    let tx = state.shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tx.send(true);
    });
    info!("Shutdown requested via API");
    Json(json!({ "ok": true }))
}

fn can_reprocess(last_seen: u64, now: u64) -> bool {
    now.checked_sub(last_seen).is_some_and(|age| age <= 300)
}

/// `GET /api/rejected-domains` (DESIGN.md §12): pending events first
/// (newest first), then ignored ones, plus the pending count.
async fn rejected_domains_handler(State(state): State<AppState>) -> Json<RejectedDomainsApiResponse> {
    let store = state.rejected_store.lock().await;
    Json(RejectedDomainsApiResponse {
        events: sorted_events(&store),
        pending_count: store.pending_count(),
    })
}

/// Persists the rejected-domains store (same pattern as `persist_history`:
/// snapshot under the store lock, write under the save lock so a newer
/// snapshot can never be overwritten by an older one racing it).
pub async fn persist_rejected(state: &AppState) {
    let Some(path) = state.rejected_domains_path.clone() else {
        // No path (unit tests without one, or an in-memory store): the
        // events still live in memory for this process.
        return;
    };
    let _guard = state.rejected_save_lock.lock().await;
    let snapshot = {
        let store = state.rejected_store.lock().await;
        store.clone()
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = snapshot.save(&path) {
            warn!(
                "Failed to save rejected domains {}: {err}",
                path.display()
            );
        }
    })
    .await;
}

/// Broadcasts the current `status_changed` message (monitoring state +
/// pending rejected-domain count) to WS clients.
pub async fn broadcast_status_changed(state: &AppState) {
    let _ = state.ui_tx.send(state.status_changed_message());
}

/// `GET /api/update` (DESIGN.md §12, Stage 4): current update state —
/// current version, latest known version, last check time, skipped
/// version, and whether an update is available. Read-only; no fetch.
async fn get_update_handler(State(state): State<AppState>) -> Json<UpdateStatus> {
    Json(view_update_status(&state).await)
}

/// `POST /api/update` (DESIGN.md §12, Stage 4): runs a manual update
/// check now and returns the fresh state. CSRF-protected by the
/// middleware. A manual check never re-sends the toast — the UI shows
/// the returned state instead.
async fn post_update_handler(State(state): State<AppState>) -> Json<UpdateStatus> {
    Json(run_update_check(&state, true).await)
}

fn not_found_error(code: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, code, message)
}

/// `POST /api/rejected-domains/{id}/allow` (DESIGN.md §5.2): adds the
/// event's host to `allowed_domains`, saves `config.json` atomically
/// (generation bump + `config_changed` broadcast), drops the event, and
/// optionally reprocesses its latest URL immediately through the
/// dispatcher. CSRF-protected by the middleware.
async fn allow_rejected_domain_handler(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<AllowRequest>>,
) -> Result<Json<AllowApiResponse>, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    // Serialize competing approvals. The event remains pending if saving fails.
    let mut store = state.rejected_store.lock().await;
    let Some(event) = store.events.iter().find(|event| event.id == id) else {
        return Err(not_found_error(
            "rejected_event_not_found",
            format!("No rejected-domain event with id '{id}'"),
        ));
    };

    let domain = event.host.clone();
    if !crate::config::is_valid_domain(&domain) {
        return Err(ApiError::invalid_config(
            Some("allowed_domains".to_string()),
            format!("'{domain}' is not a valid domain"),
        ));
    }

    // Add the domain to the allow-list and save atomically (DESIGN.md §5.2).
    let mut new_config = state.config_service.snapshot().config.clone();
    if !new_config.allowed_domains.iter().any(|d| d == &domain) {
        new_config.allowed_domains.push(domain.clone());
    }
    let snapshot = state
        .config_service
        .save(new_config)
        .await
        .map_err(config_error_to_api_error)?;
    let event = store.allow(&id).expect("event held under the same store lock");
    drop(store);
    apply_config_snapshot(&state, &snapshot).await;
    let _ = state.ui_tx.send(RelayUiMessage::ConfigChanged {
        generation: snapshot.generation,
        restart_required: false,
    });

    state.sync_rejected_pending_count().await;
    persist_rejected(&state).await;
    let pending_count = state.rejected_pending_count.load(Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::RejectedDomain {
        event: event.clone(),
        pending_count,
    });
    broadcast_status_changed(&state).await;

    // Immediate reprocessing (§5.2): feed the latest URL back through the
    // dispatcher as if freshly detected. The watcher cooldown does not
    // apply here — the user explicitly asked for it.
    let mut reprocessed = false;
    if req.reprocess && can_reprocess(event.last_seen_unix, now_unix()) {
        if let Some(tx) = &state.event_tx {
            let url_event = UrlDetectedEvent {
                url: event.url.clone(),
                source_file: "rejected-domains".to_string(),
                line_number: 0,
                log_timestamp: None,
                event_id: None,
                catch_up: false,
            };
            if tx
                .send(RelayEvent::UrlDetected {
                    event: url_event,
                    world_name: event.world_name.clone(),
                    record_history: true, started: std::time::Instant::now(),
                })
                .await
                .is_ok()
            {
                reprocessed = true;
            }
        }
    }

    info!("Allowed rejected domain {domain} (generation {})", snapshot.generation);
    Ok(Json(AllowApiResponse {
        ok: true,
        domain,
        generation: snapshot.generation,
        reprocessed,
        pending_count,
    }))
}

/// `POST /api/rejected-domains/{id}/ignore` (DESIGN.md §5.2): closes the
/// event without touching the allow-list. With `suppress_future`, the host
/// joins the notification-suppression list (toasts only; the event stays
/// listed and allow-able). CSRF-protected by the middleware.
async fn ignore_rejected_domain_handler(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<IgnoreRequest>>,
) -> Result<Json<IgnoreApiResponse>, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let closed = {
        let mut store = state.rejected_store.lock().await;
        store.ignore(&id, req.suppress_future)
    };
    let Some((event, suppressed)) = closed else {
        return Err(not_found_error(
            "rejected_event_not_found",
            format!("No rejected-domain event with id '{id}'"),
        ));
    };

    state.sync_rejected_pending_count().await;
    persist_rejected(&state).await;
    let pending_count = state.rejected_pending_count.load(Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::RejectedDomain {
        event,
        pending_count,
    });
    broadcast_status_changed(&state).await;

    info!(
        "Ignored rejected-domain event {id} (suppress_future={})",
        req.suppress_future
    );
    Ok(Json(IgnoreApiResponse {
        ok: true,
        suppressed,
        pending_count,
    }))
}

/// `GET /api/history` (DESIGN.md §12): entries newest-first, filtered by
/// the query parameters (`q`, `favorite`, `world`, `service`, `status`,
/// `from`, `to`). Unfiltered, this is the full history.
async fn history_handler(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<HistoryApiResponse>, ApiError> {
    let filter = history_filter_from_query(&query)?;
    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let entries: Vec<HistoryEntry> = {
        let guard = state.history.read().await;
        filter_history(guard.iter(), &filter)
            .into_iter()
            .cloned()
            .collect()
    };
    let total = entries.len();
    Ok(Json(HistoryApiResponse {
        detailed_log_mode: detailed,
        entries,
        total,
    }))
}

/// `PATCH /api/history/{id}` (DESIGN.md §12): set (or toggle) the
/// favorite flag, persist immediately, and broadcast `favorite_changed`
/// so other tabs update in place. CSRF-protected by the middleware.
async fn patch_history_handler(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    body: Option<Json<FavoritePatchRequest>>,
) -> Result<Json<HistoryEntry>, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    // Same lock order as persist_history. Publish only a durable change.
    let _save = state.history_save_lock.lock().await;
    let mut guard = state.history.write().await;
    let Some(index) = guard.iter().position(|e| e.id == id) else {
        return Err(not_found_error(
            "history_entry_not_found",
            format!("No history entry with id '{id}'"),
        ));
    };
    let mut updated = guard[index].clone();
    updated.favorite = req.favorite.unwrap_or(!updated.favorite);
    updated.favorite_at = updated.favorite.then(|| format_unix_local(now_unix()));
    if let Some(path) = state.history_path.clone() {
        let mut entries: Vec<_> = guard.iter().cloned().collect();
        entries[index] = updated.clone();
        tokio::task::spawn_blocking(move || save_history_file(&path, &entries))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result)
            .map_err(|err| {
                warn!("Failed to save favorite: {err}");
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "history_save_failed",
                              "Could not save the favorite")
            })?;
    }
    guard[index] = updated.clone();
    let _ = state
        .ui_tx
        .send(RelayUiMessage::FavoriteChanged { entry: updated.clone() });
    info!("History entry {id} favorite set to {}", updated.favorite);
    Ok(Json(updated))
}

/// `DELETE /api/history/{id}` (DESIGN.md §12): removes one entry and
/// persists. CSRF-protected by the middleware.
async fn delete_one_history_handler(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<DeleteOneHistoryResponse>, ApiError> {
    let (removed, remaining, snapshot) = {
        let mut guard = state.history.write().await;
        let Some(pos) = guard.iter().position(|e| e.id == id) else {
            return Err(not_found_error(
                "history_entry_not_found",
                format!("No history entry with id '{id}'"),
            ));
        };
        guard.remove(pos);
        let snapshot: Vec<HistoryEntry> = guard.iter().cloned().collect();
        (true, snapshot.len(), snapshot)
    };
    let _ = removed;
    persist_history(&state).await;
    broadcast_history_snapshot(&state, snapshot).await;
    info!("Deleted history entry {id}");
    Ok(Json(DeleteOneHistoryResponse {
        ok: true,
        deleted: id,
        remaining,
    }))
}

/// `DELETE /api/history` (DESIGN.md §12): removes every non-favorite
/// entry; favorites are always kept. The UI confirms first.
/// CSRF-protected by the middleware.
async fn delete_history_handler(
    State(state): State<AppState>,
) -> Json<DeleteHistoryResponse> {
    let (deleted, remaining, snapshot) = {
        let mut guard = state.history.write().await;
        let before = guard.len();
        guard.retain(|e| e.favorite);
        let remaining = guard.len();
        let snapshot: Vec<HistoryEntry> = guard.iter().cloned().collect();
        (before - remaining, remaining, snapshot)
    };
    persist_history(&state).await;
    broadcast_history_snapshot(&state, snapshot).await;
    info!("Bulk-deleted {deleted} non-favorite history entries");
    Json(DeleteHistoryResponse {
        ok: true,
        deleted,
        remaining,
    })
}

/// Broadcasts the full history list after a delete, so clients reload
/// their list without a separate fetch.
async fn broadcast_history_snapshot(state: &AppState, entries: Vec<HistoryEntry>) {
    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::HistorySnapshot {
        detailed_log_mode: detailed,
        entries,
    });
}

/// `GET /api/history/stats` (DESIGN.md §12): world / video / period /
/// status aggregates, computed on demand from the current history (§9.2).
/// Optional `from` / `to` (`YYYY-MM-DD`) add a `range_count` for that
/// inclusive date range.
async fn history_stats_handler(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<crate::history_stats::HistoryStats>, ApiError> {
    let filter = history_filter_from_query(&query)?;
    let today = today_ymd();
    let range = match (filter.from, filter.to) {
        (None, None) => None,
        (from, to) => Some((
            from.unwrap_or((1970, 1, 1)),
            to.unwrap_or(today),
        )),
    };
    let entries: Vec<HistoryEntry> = state.history.read().await.iter().cloned().collect();
    Ok(Json(compute_history_stats(&entries, today, range)))
}

/// `GET /api/history/export` (DESIGN.md §10): downloads the filtered
/// history as JSON or CSV (`?format=json|csv`, default json). The filter
/// parameters are the same as `GET /api/history`, so the file matches
/// what the screen shows.
async fn export_history_handler(
    State(state): State<AppState>,
    Query(query): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let format = ExportFormat::from_param(query.format.as_deref()).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "format must be 'json' or 'csv'",
        )
    })?;
    let filter = history_filter_from_query(&query.history_query())?;
    let entries: Vec<HistoryEntry> = {
        let guard = state.history.read().await;
        filter_history(guard.iter(), &filter)
            .into_iter()
            .cloned()
            .collect()
    };
    let doc = build_export(
        &entries,
        format,
        &now_export_timestamp(),
        ExportOptions {
            mask: query.mask.unwrap_or(false),
        },
    );
    info!(
        "Exported {} history entries as {} ({})",
        entries.len(),
        format.extension(),
        doc.filename
    );
    // Build the response explicitly so the export content type and
    // disposition are exactly as set (the `(HeaderMap, Vec<u8>)` tuple
    // response lets the body type override the content type).
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, doc.content_type)
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", doc.filename),
        )
        .body(axum::body::Body::from(doc.bytes))
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "export_error",
                e.to_string(),
            )
        })
}

/// Query for the export endpoint: a `format` plus the same filter fields
/// as `GET /api/history` (`?format=csv&favorite=true&world=...`). The
/// fields are duplicated rather than `#[serde(flatten)]`-ed because
/// flatten does not parse reliably with `serde_urlencoded`.
#[derive(Debug, Deserialize, Default)]
struct ExportQuery {
    format: Option<String>,
    q: Option<String>,
    favorite: Option<bool>,
    world: Option<String>,
    service: Option<String>,
    status: Option<String>,
    from: Option<String>,
    to: Option<String>,
    /// `mask=true` replaces URLs, world names, and titles with stable
    /// tokens. Off by default.
    mask: Option<bool>,
}

impl ExportQuery {
    fn history_query(&self) -> HistoryQuery {
        HistoryQuery {
            q: self.q.clone(),
            favorite: self.favorite,
            world: self.world.clone(),
            service: self.service.clone(),
            status: self.status.clone(),
            from: self.from.clone(),
            to: self.to.clone(),
        }
    }
}

async fn import_history_handler(
    State(state): State<AppState>,
) -> Result<Json<ImportHistoryResponse>, (StatusCode, String)> {
    let Some(log_dir) = state.log_dir.clone() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "VRChat log directory is not configured".to_string(),
        ));
    };

    let import_guard = state.history_import_lock.clone().lock_owned().await;
    let allowed = state.allowed_domains.read().await.clone();
    let cooldown = state.cooldown_sec.load(Ordering::SeqCst);
    let checkpoint_path = state.import_checkpoint_path.clone();
    let cursor_path = state.log_cursor_path.clone();

    let ImportScan { candidates, checkpoints } = tokio::task::spawn_blocking(move || {
        let mut scan_options = ImportScanOptions::new(&allowed, cooldown);
        if let Some(path) = checkpoint_path {
            scan_options = scan_options.with_checkpoints(path);
        }
        if let Some(path) = cursor_path {
            scan_options = scan_options.with_cursors(path);
        }
        scan_past_logs_with_options(&log_dir, &scan_options)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let commit_state = state.clone();
    let (added, enrich_targets, total) = tokio::task::spawn_blocking(move || {
        // Keep the guard with the write even if the HTTP client disconnects.
        let _import = import_guard;
        let (added, enrich_targets, total) = {
            // Match the lock order of favorite writes and history persistence.
            // No history lock is held during the potentially long log scan.
            let _save = commit_state.history_save_lock.blocking_lock();
            let mut guard = commit_state.history.blocking_write();
            let mut snapshot: Vec<_> = guard.iter().cloned().collect();
            let (added, enrich_targets) = merge_imported_history(&mut snapshot, candidates, || {
                commit_state.next_history_id.fetch_add(1, Ordering::SeqCst)
            });
            if let Some(path) = commit_state.history_path.as_deref() {
                // Even if the import dedupes against memory, its checkpoint
                // must not assume those entries were saved by another caller.
                if added > 0 || checkpoints.is_some() {
                    save_import_history_file(path, &snapshot)?;
                }
            }
            let total = snapshot.len();
            *guard = snapshot.iter().cloned().collect();
            let _ = commit_state.ui_tx.send(RelayUiMessage::HistorySnapshot {
                detailed_log_mode: detailed,
                entries: snapshot,
            });
            (added, enrich_targets, total)
        };

        // A failed auxiliary write leaves durable history and old progress.
        // A retry dedupes against the saved history, including after restart.
        if let Some((path, store)) = checkpoints {
            if commit_state.history_path.is_some() {
                if let Err(err) = store.save(&path) {
                    warn!("Failed to save import checkpoint: {err}");
                }
            }
        }
        Ok::<_, std::io::Error>((added, enrich_targets, total))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|err| {
        warn!("Failed to save imported playback history: {err}");
        (StatusCode::INTERNAL_SERVER_ERROR, "Could not save playback history".to_string())
    })?;

    if detailed && !enrich_targets.is_empty() {
        let st = state.clone();
        tokio::spawn(async move {
            enrich_batch_metadata(st, enrich_targets.into_iter().take(MAX_IMPORT_ENRICH_COUNT).collect()).await;
        });
    }

    info!("Imported {added} playback history entries from past VRChat logs (total={total})");
    Ok(Json(ImportHistoryResponse { added, total }))
}

async fn detailed_mode_handler(
    State(state): State<AppState>,
    Json(req): Json<DetailedModeRequest>,
) -> Result<Json<DetailedModeResponse>, ApiError> {
    // Persist the same flag the settings form edits before notifying clients.
    let _ = put_config_handler(
        State(state.clone()),
        Json(serde_json::json!({ "detailed_log_mode": req.enabled })),
    ).await?;
    let _ = state.ui_tx.send(RelayUiMessage::DetailedMode {
        enabled: req.enabled,
    });
    info!("Detailed log mode set to {}", req.enabled);

    if req.enabled {
        let missing: Vec<(u64, String)> = {
            let guard = state.history.read().await;
            guard
                .iter()
                .filter(|e| e.metadata.title.is_none())
                .take(MAX_IMPORT_ENRICH_COUNT)
                .map(|e| (e.id, e.metadata_url().to_string()))
                .collect()
        };

        if !missing.is_empty() {
            let st = state.clone();
            tokio::spawn(async move {
                enrich_batch_metadata(st, missing).await;
            });
        }
    }

    Ok(Json(DetailedModeResponse {
        detailed_log_mode: req.enabled,
    }))
}

async fn enrich_batch_metadata(state: AppState, targets: Vec<(u64, String)>) {
    let sem = state.metadata_semaphore.clone();
    let mut handles = Vec::with_capacity(targets.len());

    for (id, url) in targets {
        let permit = Arc::clone(&sem);
        let st = state.clone();
        handles.push(tokio::spawn(async move {
            let Ok(_guard) = permit.acquire_owned().await else {
                return;
            };
            let meta = fetch_video_metadata(&st.metadata_client, &url).await;
            let updated = {
                let mut guard = st.history.write().await;
                if let Some(entry) = guard.iter_mut().find(|e| e.id == id) {
                    entry.metadata = meta;
                    Some(entry.clone())
                } else {
                    None
                }
            };
            if let Some(entry) = updated {
                let _ = st.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    persist_history(&state).await;
}

/// Fetches video metadata in the background and broadcasts the updated history card.
pub async fn enrich_history_metadata(state: AppState, entry_id: u64, url: String) {
    // Bound concurrency the same way as batch enrich so rapid video switches
    // cannot pile up unbounded fetch tasks.
    let _permit = state.metadata_semaphore.clone().acquire_owned().await.ok();
    let meta = fetch_video_metadata(&state.metadata_client, &url).await;
    let updated = {
        let mut guard = state.history.write().await;
        if let Some(entry) = guard.iter_mut().find(|e| e.id == entry_id) {
            entry.metadata = meta;
            Some(entry.clone())
        } else {
            None
        }
    };

    if let Some(entry) = updated {
        let _ = state.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
        persist_history(&state).await;
    }
}

/// Inserts a new history entry at the front of `state.history` (bounded to
/// `MAX_HISTORY_ENTRIES`, favorites kept preferentially, §9.1).
pub async fn push_history_entry(state: &AppState, mut entry: HistoryEntry) {
    // Every stored entry carries a content id, so a replayed line (resume
    // catch-up, a second import, a restart) cannot create a duplicate.
    entry.ensure_event_id();
    {
        let mut guard = state.history.write().await;
        if !entry.event_id.is_empty()
            && guard.iter().any(|e| e.event_id == entry.event_id)
        {
            debug!(
                "Ignoring duplicate history entry {} ({}:{})",
                entry.event_id, entry.source_file, entry.line_number
            );
            return;
        }
        guard.push_front(entry.clone());
        trim_history_deque(&mut guard);
    }
    let _ = state.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
    persist_history(state).await;
}

pub async fn persist_history(state: &AppState) {
    let Some(path) = state.history_path.clone() else {
        return;
    };
    // Serialize snapshot + write so concurrent callers cannot let an older
    // snapshot overwrite a newer one.
    let _guard = state.history_save_lock.lock().await;
    let entries: Vec<HistoryEntry> = state.history.read().await.iter().cloned().collect();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = save_history_file(&path, &entries) {
            warn!("Failed to save playback history {}: {err}", path.display());
        }
    })
    .await;
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

struct ClientCountGuard {
    state: AppState,
    id: usize,
}

impl ClientCountGuard {
    fn new(state: AppState) -> Self {
        let prev = state.connected_clients.fetch_add(1, Ordering::SeqCst);
        info!("WebSocket client connected (active={})", prev + 1);
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        Self { state, id: NEXT.fetch_add(1, Ordering::Relaxed) }
    }
}

impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.state.relay_drivers.lock().unwrap().remove(self.id);
        self.state.relay_wake.send_replace(());
        let prev = self.state.connected_clients.fetch_sub(1, Ordering::SeqCst);
        info!(
            "WebSocket client disconnected (active={})",
            prev.saturating_sub(1)
        );
    }
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let _guard = ClientCountGuard::new(state.clone());
    let mut rx = state.tx.subscribe();
    let mut status_rx = state.status_tx.subscribe();
    let mut ui_rx = state.ui_tx.subscribe();
    let mut nav_rx = state.relay_wake.subscribe();

    // Replay data for display only. Never replay a consumed navigation.
    let latest = { state.latest_event.read().await.clone() };
    if let Some(event) = latest {
        if let Ok(payload) = serde_json::to_string(&event) {
            if socket.send(Message::Text(payload)).await.is_err() {
                return;
            }
        }
    }

    let latest_status = { state.latest_status.read().await.clone() };
    if let Some(st) = latest_status {
        if let Ok(payload) = serde_json::to_string(&st) {
            if socket.send(Message::Text(payload)).await.is_err() {
                return;
            }
        }
    }

    let snapshot = state.relay_drivers.lock().unwrap().snapshot();
    if let Some(snapshot) = snapshot {
        if let Ok(payload) = serde_json::to_string(&snapshot) {
            if socket.send(Message::Text(payload)).await.is_err() {
                return;
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum PlaybackResult { NavigationRequested, PopupBlocked, TargetLost, OperationFailed }
    impl PlaybackResult {
        fn wire(&self) -> &'static str {
            match self {
                Self::NavigationRequested => "navigation_requested",
                Self::PopupBlocked => "popup_blocked",
                Self::TargetLost => "target_lost",
                Self::OperationFailed => "operation_failed",
            }
        }
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum DriverMessage {
        PlaybackResult { event_id: String, result: PlaybackResult },
        DriverReady {
            has_target: bool,
            csrf: String,
            #[serde(default)]
            manual: bool,
        },
    }

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(event) => {
                        match serde_json::to_string(&event) {
                            Ok(payload) => {
                                if socket.send(Message::Text(payload)).await.is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!("Failed to serialize UrlDetectedEvent: {err}");
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("WebSocket client lagged, skipped {skipped} event(s)");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            status_result = status_rx.recv() => {
                match status_result {
                    Ok(st) => {
                        if let Ok(payload) = serde_json::to_string(&st) {
                            if socket.send(Message::Text(payload)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
            ui_result = ui_rx.recv() => {
                match ui_result {
                    Ok(msg) => {
                        if let Ok(payload) = serde_json::to_string(&msg) {
                            if socket.send(Message::Text(payload)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let snapshot = state.relay_drivers.lock().unwrap().snapshot();
                        if let Some(snapshot) = snapshot {
                            if let Ok(payload) = serde_json::to_string(&snapshot) {
                                if socket.send(Message::Text(payload)).await.is_err() { break; }
                            }
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            Ok(()) = nav_rx.changed() => {
                let latest = state.latest_event.read().await;
                let allowed = state.allowed_domains.read().await;
                let candidate = {
                    let mut drivers = state.relay_drivers.lock().unwrap();
                    drivers.take(_guard.id).and_then(|nav| {
                        if nav.started.elapsed() > crate::PLAYBACK_WINDOW
                            || !state.monitoring_active.load(Ordering::SeqCst)
                            || latest.as_ref() != Some(&nav.event)
                            || crate::url_filter::validate_url(&nav.event.url, &allowed).is_err()
                        {
                            return None;
                        }
                        let id = nav.event.event_id.clone()?;
                        if !drivers.permits(&nav, state.cooldown_sec.load(Ordering::SeqCst)) {
                            if let Some(snapshot) = drivers.set_result(id, "cooldown") { let _ = state.ui_tx.send(snapshot); }
                            return None;
                        }
                        drivers.record(&nav);
                        let allow_new = drivers.begin_send(_guard.id, id.clone());
                        if let Some(snapshot) = drivers.set_result(id, "result_unknown") { let _ = state.ui_tx.send(snapshot); }
                        Some((nav, allow_new))
                    })
                };
                drop(allowed);
                drop(latest);
                let Some((nav, allow_new)) = candidate else { continue };

                let msg = RelayUiMessage::PlaybackFallback { event: nav.event, allow_new };
                if let Ok(payload) = serde_json::to_string(&msg) {
                    // Do not replay even when the write fails after starting.
                    if socket.send(Message::Text(payload)).await.is_err() {
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str(&text) {
                            Ok(DriverMessage::DriverReady { has_target, manual, csrf }) => {
                                if csrf.as_str() != state.csrf_token.as_str() { continue; }
                                state.relay_drivers.lock().unwrap().ready(_guard.id, has_target, manual);
                                state.relay_wake.send_replace(());
                            }
                            Ok(DriverMessage::PlaybackResult { event_id, result }) => {
                                let latest = state.latest_event.read().await;
                                if latest.as_ref().and_then(|e| e.event_id.as_deref()) != Some(event_id.as_str()) {
                                    continue;
                                }
                                let mut drivers = state.relay_drivers.lock().unwrap();
                                if drivers.accept_result(_guard.id, &event_id) {
                                    if let Some(snapshot) = drivers.set_result(event_id, result.wire()) { let _ = state.ui_tx.send(snapshot); }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::config_service::ConfigService;
    use crate::metadata::VideoMetadata;
    use crate::models::UrlDetectedEvent;

    #[test]
    fn reprocess_window_includes_exactly_five_minutes() {
        assert!(can_reprocess(100, 399));
        assert!(can_reprocess(100, 400));
        assert!(!can_reprocess(100, 401));
        assert!(!can_reprocess(101, 100));
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_srv_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Reads the per-process CSRF token the server embedded in `GET /`.
    async fn fetch_csrf_token(client: &reqwest::Client, addr: SocketAddr) -> String {
        let html = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let marker = "name=\"csrf-token\" content=\"";
        let start = html.find(marker).expect("csrf-token meta tag") + marker.len();
        let end = html[start..].find('"').unwrap() + start;
        html[start..end].to_string()
    }

    async fn start_test_server(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state, addr.port());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (addr, task)
    }

    #[tokio::test]
    async fn relay_server_serves_html_and_streams_ws_events() {
        let state = AppState::new(16);
        let first_event = UrlDetectedEvent {
            url: "https://www.youtube.com/watch?v=initial".to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: 10,
            log_timestamp: None,
            event_id: None,
            catch_up: false,
        };
        *state.latest_event.write().await = Some(first_event.clone());

        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone(), addr.port());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Verify GET / returns HTML containing target window name and controls
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            addr.port()
        );
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("vrchat_watch_target"));
        assert!(resp.contains("manual-open-btn"));
        assert!(resp.contains("detailed-mode-btn"));
        assert!(resp.contains("import-history-btn"));
        assert!(resp.contains("groupConsecutiveEntries"));
        // The CSRF token is embedded in the page's meta tag, while the
        // csrfHeaders() sentinel ("__CSRF_TOKEN__") stays intact so the
        // UI actually sends the header.
        assert!(resp.contains("csrf-token"));
        let meta = format!(
            "content=\"{}\"",
            state.csrf_token
        );
        assert!(resp.contains(&meta));
        assert!(resp.contains("token !== \"__CSRF_TOKEN__\""));

        // Verify WebSocket connects, replays initial event, broadcasts new event, and cleans up count
        let ws_url = format!("ws://{addr}/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        let msg1 = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let decoded1: UrlDetectedEvent = serde_json::from_str(&msg1.into_text().unwrap()).unwrap();
        assert_eq!(decoded1, first_event);
        assert_eq!(state.connected_clients.load(Ordering::SeqCst), 1);

        let second_event = UrlDetectedEvent {
            url: "https://youtu.be/next".to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: 42,
            log_timestamp: None,
            event_id: None,
            catch_up: false,
        };
        state.tx.send(second_event.clone()).unwrap();

        let msg2 = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let decoded2: UrlDetectedEvent = serde_json::from_str(&msg2.into_text().unwrap()).unwrap();
        assert_eq!(decoded2, second_event);

        drop(ws);
        // Allow server handler drop guard to run
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.connected_clients.load(Ordering::SeqCst), 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn history_import_and_detailed_mode_endpoints_work() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("vrchat_srv_import_{nanos}"));
        let log_dir = temp.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("output_log_2026-12-14_22-00-00.txt"),
            "2026.12.14 22:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/g36bSA2LGpg'\n",
        )
        .unwrap();

        let mut state = AppState::with_detailed_mode(16, false);
        state.log_dir = Some(log_dir);
        state.history_path = Some(temp.join("playback_history.json"));
        *state.allowed_domains.write().await =
            vec!["youtu.be".to_string(), "youtube.com".to_string()];

        push_history_entry(
            &state,
            HistoryEntry::new(
                1,
                "https://youtu.be/manual".to_string(),
                "output_log_1.txt".to_string(),
                100,
                "2026/12/14 23:40:00".to_string(),
                "playing".to_string(),
                true,
                Some("Test World".to_string()),
                VideoMetadata {
                    title: Some("Sample Video".to_string()),
                    author: Some("Creator".to_string()),
                    site_name: Some("YouTube".to_string()),
                    thumbnail_url: Some("https://i.ytimg.com/vi/manual/hqdefault.jpg".to_string()),
                },
            ),
        )
        .await;
        state.next_history_id.store(2, Ordering::SeqCst);

        let (addr, server_task) = start_test_server(state.clone()).await;

        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // Mutating endpoints reject requests without the CSRF token.
        let no_token = client
            .post(format!("http://{addr}/api/history/import"))
            .send()
            .await
            .unwrap();
        assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

        let imported: serde_json::Value = client
            .post(format!("http://{addr}/api/history/import"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(imported["added"], 1);
        assert_eq!(imported["total"], 2);
        assert!(temp.join("playback_history.json").exists());

        let hist: serde_json::Value = client
            .get(format!("http://{addr}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hist["detailed_log_mode"], false);
        assert_eq!(hist["entries"].as_array().unwrap().len(), 2);

        let toggled: serde_json::Value = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "enabled": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(toggled["detailed_log_mode"], true);
        assert!(state.detailed_log_mode.load(Ordering::SeqCst));

        server_task.abort();
        let _ = fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn status_and_config_endpoints() {
        let dir = temp_dir("statuscfg");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service = svc;
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["monitoring"], true);
        assert_eq!(status["connected_clients"], 0);
        assert_eq!(status["current_video"], serde_json::Value::Null);
        assert_eq!(status["config_generation"], 1);
        assert_eq!(status["config_error"], serde_json::Value::Null);
        assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));

        let cfg: serde_json::Value = client
            .get(format!("http://{addr}/api/config"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cfg["generation"], 1);
        assert_eq!(cfg["config"]["schema_version"], 2);
        assert_eq!(cfg["config"]["cooldown_sec"], 15);
        assert_eq!(cfg["config"]["detailed_log_mode"], false);

        let token = fetch_csrf_token(&client, addr).await;

        // PUT without the CSRF token is rejected before validation.
        let no_token = client
            .put(format!("http://{addr}/api/config"))
            .json(&serde_json::json!({ "cooldown_sec": 30 }))
            .send()
            .await
            .unwrap();
        assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

        // Invalid value: 400 with the design error shape.
        let bad = client
            .put(format!("http://{addr}/api/config"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "cooldown_sec": 99999 }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let bad_body: serde_json::Value = bad.json().await.unwrap();
        assert_eq!(bad_body["error"]["code"], "invalid_config");
        assert_eq!(bad_body["error"]["field"], "cooldown_sec");

        // Stale generation: 409 conflict.
        let conflict = client
            .put(format!("http://{addr}/api/config"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "generation": 99, "cooldown_sec": 30 }))
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(
            conflict.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "config_conflict"
        );

        // Valid PUT: generation bumps, file persists, live state follows,
        // and fields not mentioned keep their current values (merge).
        let updated: serde_json::Value = client
            .put(format!("http://{addr}/api/config"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({
                "generation": 1,
                "cooldown_sec": 30,
                "allowed_domains": ["example.com"]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated["generation"], 2);
        assert_eq!(updated["config"]["cooldown_sec"], 30);
        assert_eq!(updated["config"]["local_server_port"], 8765);
        assert_eq!(updated["config"]["tab_control_mode"], "local_relay");
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["cooldown_sec"], 30);
        assert_eq!(state.cooldown_sec.load(Ordering::SeqCst), 30);
        assert_eq!(
            *state.allowed_domains.read().await,
            vec!["example.com".to_string()]
        );

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["config_generation"], 2);

        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn admin_api_defense_rejects_bad_host_origin_and_csrf() {
        let state = AppState::with_detailed_mode(16, false);
        let (addr, server_task) = start_test_server(state).await;
        let client = reqwest::Client::new();

        // Bad Host header via raw TCP.
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"GET /api/status HTTP/1.1\r\nHost: evil.example:9999\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        assert!(resp.contains("403 Forbidden"), "{resp}");
        assert!(resp.contains("forbidden_host"));

        // Missing Host header (HTTP/1.0 style) is also rejected.
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"GET /api/status HTTP/1.0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        // hyper echoes the HTTP/1.0 request version in the status line.
        assert!(resp.contains("403 Forbidden"), "{resp}");

        let token = fetch_csrf_token(&client, addr).await;
        let payload = serde_json::json!({ "enabled": true });

        // Wrong Origin on a mutating request.
        let resp = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .header("X-CSRF-Token", &token)
            .header("Origin", "https://evil.example")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "forbidden_origin"
        );

        // Missing CSRF token.
        let resp = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "missing_csrf_token"
        );

        // Wrong CSRF token.
        let resp = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .header("X-CSRF-Token", "not-the-token")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "invalid_csrf_token"
        );

        // Correct token, no Origin (non-browser client): allowed.
        let resp = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .header("X-CSRF-Token", &token)
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // GET endpoints need no token.
        let resp = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        server_task.abort();
    }

    #[tokio::test]
    async fn config_reload_endpoint() {
        let dir = temp_dir("reload");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service = svc;
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // External edit, then reload.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 25 }"#).unwrap();
        let reloaded: serde_json::Value = client
            .post(format!("http://{addr}/api/config/reload"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reloaded["generation"], 2);
        assert_eq!(reloaded["config"]["cooldown_sec"], 25);
        assert_eq!(state.cooldown_sec.load(Ordering::SeqCst), 25);

        // Reload without a token is rejected.
        let resp = client
            .post(format!("http://{addr}/api/config/reload"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Bad external edit: reload fails, old config keeps running, and
        // the error is visible via GET /api/status.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 99999 }"#).unwrap();
        let resp = client
            .post(format!("http://{addr}/api/config/reload"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "invalid_config"
        );

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["config_generation"], 2);
        assert!(status["config_error"]
            .as_str()
            .unwrap()
            .contains("cooldown_sec"));
        let cfg: serde_json::Value = client
            .get(format!("http://{addr}/api/config"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cfg["config"]["cooldown_sec"], 25);

        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn monitoring_pause_resume_endpoints() {
        let state = AppState::with_detailed_mode(16, false);
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // Pause without a token is rejected by the middleware.
        let resp = client
            .post(format!("http://{addr}/api/monitoring/pause"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(state.monitoring_active.load(Ordering::SeqCst));

        let paused: serde_json::Value = client
            .post(format!("http://{addr}/api/monitoring/pause"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused["monitoring"], false);
        assert!(!state.monitoring_active.load(Ordering::SeqCst));

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["monitoring"], false);

        let resumed: serde_json::Value = client
            .post(format!("http://{addr}/api/monitoring/resume"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["monitoring"], true);
        assert!(state.monitoring_active.load(Ordering::SeqCst));

        server_task.abort();
    }

    /// Restores the original HKCU Run value for VrchatlogWatcher when
    /// dropped, so the autostart endpoint test never leaves the test
    /// binary registered (or clobbers a previously registered real exe
    /// path). Windows only; a no-op elsewhere.
    #[cfg(windows)]
    struct AutostartRestoreGuard(Option<String>);

    #[cfg(windows)]
    impl AutostartRestoreGuard {
        fn capture() -> Self {
            Self(crate::autostart::read_run_value())
        }
    }

    #[cfg(windows)]
    impl Drop for AutostartRestoreGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => {
                    let _ = crate::autostart::write_run_value(value);
                }
                None => {
                    let _ = crate::autostart::delete_run_value();
                }
            }
        }
    }

    #[tokio::test]
    async fn autostart_endpoints() {
        let state = AppState::with_detailed_mode(16, false);
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();

        // Snapshot the original HKCU Run value before the test touches
        // it, and restore it on drop — even if an assertion below
        // panics. Without this the test binary stays registered in
        // HKCU Run after the run (seen in the Windows test report).
        #[cfg(windows)]
        let _autostart_restore = AutostartRestoreGuard::capture();

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/autostart"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if cfg!(windows) {
            assert_eq!(status["supported"], true);
        } else {
            assert_eq!(status["supported"], false);
            assert_eq!(status["enabled"], false);
            assert_eq!(status["path_mismatch"], false);
        }

        let token = fetch_csrf_token(&client, addr).await;
        let resp = client
            .post(format!("http://{addr}/api/autostart"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "enabled": true }))
            .send()
            .await
            .unwrap();
        if cfg!(windows) {
            assert_eq!(resp.status(), StatusCode::OK);
        } else {
            assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
            assert_eq!(
                resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
                "unsupported_platform"
            );
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn shutdown_endpoint_signals_shutdown() {
        let state = AppState::with_detailed_mode(16, false);
        let mut shutdown_rx = state.shutdown_rx.clone();
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // Without a token the shutdown request is rejected.
        let resp = client
            .post(format!("http://{addr}/api/shutdown"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!*shutdown_rx.borrow());

        let body: serde_json::Value = client
            .post(format!("http://{addr}/api/shutdown"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["ok"], true);

        tokio::time::timeout(Duration::from_secs(2), shutdown_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*shutdown_rx.borrow());

        server_task.abort();
    }

    #[tokio::test]
    async fn rejected_domains_empty_and_status_paths() {
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_path = Some(std::path::PathBuf::from("/tmp/fake/config.json"));
        state.history_path = Some(std::path::PathBuf::from("/tmp/fake/history.json"));
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();

        let rejected: serde_json::Value = client
            .get(format!("http://{addr}/api/rejected-domains"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rejected["events"], serde_json::json!([]));
        assert_eq!(rejected["pending_count"], 0);

        let status: serde_json::Value = client
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // These fields read shared HKCU state on Windows. Its value can
        // change while autostart_endpoints exercises the real Run key.
        if cfg!(windows) {
            assert!(status["autostart_enabled"].is_boolean());
            assert!(status["autostart_path_mismatch"].is_boolean());
        } else {
            assert_eq!(status["autostart_enabled"], false);
            assert_eq!(status["autostart_path_mismatch"], false);
        }
        assert_eq!(status["config_path"], "/tmp/fake/config.json");
        assert_eq!(status["history_path"], "/tmp/fake/history.json");

        server_task.abort();
    }

    /// Seeds one pending rejected-domain event in the store and returns its id.
    async fn seed_rejected_event(state: &AppState, url: &str) -> String {
        let id = {
            let mut store = state.rejected_store.lock().await;
            let outcome = store
                .record(url, Some("Test World".to_string()), now_unix(), format_unix_local(now_unix()))
                .expect("seed URL must be eligible");
            outcome.event.id
        };
        // The store guard above is dropped before syncing, or the sync
        // would deadlock re-locking the same tokio Mutex.
        state.sync_rejected_pending_count().await;
        id
    }

    #[tokio::test]
    async fn rejected_domains_allow_adds_domain_and_reprocesses() {
        let dir = temp_dir("rejectedallow");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service = svc;
        state.rejected_domains_path = Some(dir.join("rejected_domains.json"));
        // Observe reprocessing through the dispatcher queue.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<RelayEvent>(8);
        state.event_tx = Some(event_tx);
        let id = seed_rejected_event(&state, "https://example.com/watch/1").await;
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // A WS client subscribed before the allow must receive the
        // `rejected_domain` event the handler broadcasts.
        let ws_url = format!("ws://{addr}/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        // GET lists the seeded event.
        let listed: serde_json::Value = client
            .get(format!("http://{addr}/api/rejected-domains"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["pending_count"], 1);
        assert_eq!(listed["events"].as_array().unwrap().len(), 1);
        assert_eq!(listed["events"][0]["host"], "example.com");
        assert_eq!(listed["events"][0]["state"], "pending");
        assert_eq!(listed["events"][0]["count"], 1);

        // Allow without a token is rejected by the middleware.
        let resp = client
            .post(format!("http://{addr}/api/rejected-domains/{id}/allow"))
            .json(&serde_json::json!({ "reprocess": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Allow with reprocess: domain lands in config.json, the event is
        // gone, and the URL is fed back to the dispatcher.
        let allowed: serde_json::Value = client
            .post(format!("http://{addr}/api/rejected-domains/{id}/allow"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "reprocess": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(allowed["ok"], true);
        assert_eq!(allowed["domain"], "example.com");
        assert_eq!(allowed["generation"], 2);
        assert_eq!(allowed["reprocessed"], true);
        assert_eq!(allowed["pending_count"], 0);

        // The allow also broadcasts `rejected_domain` (and `config_changed`)
        // over the WS; the rejected_domain one carries the removed event.
        let mut saw_rejected = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let value: serde_json::Value =
                serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if value["kind"] == "rejected_domain" {
                assert_eq!(value["event"]["host"], "example.com");
                assert_eq!(value["pending_count"], 0);
                saw_rejected = true;
                break;
            }
        }
        assert!(saw_rejected, "expected a rejected_domain WS event");

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(on_disk["allowed_domains"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "example.com"));
        assert!(dir.join("rejected_domains.json").exists());

        let reprocessed = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match reprocessed {
            RelayEvent::UrlDetected { event, world_name, .. } => {
                assert_eq!(event.url, "https://example.com/watch/1");
                assert_eq!(event.source_file, "rejected-domains");
                assert_eq!(world_name.as_deref(), Some("Test World"));
            }
            other => panic!("unexpected reprocessed event: {other:?}"),
        }

        // The event is gone from the list now.
        let listed: serde_json::Value = client
            .get(format!("http://{addr}/api/rejected-domains"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["pending_count"], 0);
        assert_eq!(listed["events"], serde_json::json!([]));

        // Allowing the same id again is a 404.
        let resp = client
            .post(format!("http://{addr}/api/rejected-domains/{id}/allow"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "rejected_event_not_found"
        );

        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejected_domains_ignore_closes_and_suppresses() {
        let dir = temp_dir("rejectedignore");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service = svc;
        state.rejected_domains_path = Some(dir.join("rejected_domains.json"));
        let id = seed_rejected_event(&state, "https://noisy.example/v/1").await;
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // Plain ignore: event closes, allow-list untouched.
        let ignored: serde_json::Value = client
            .post(format!("http://{addr}/api/rejected-domains/{id}/ignore"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ignored["ok"], true);
        assert_eq!(ignored["suppressed"], false);
        assert_eq!(ignored["pending_count"], 0);

        let listed: serde_json::Value = client
            .get(format!("http://{addr}/api/rejected-domains"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["events"][0]["state"], "ignored");
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(!on_disk["allowed_domains"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "noisy.example"));

        // A second event for the same host, ignored with suppress_future:
        // the host lands on the suppression list (persisted), while the
        // event itself stays listed as ignored.
        let id2 = seed_rejected_event(&state, "https://noisy.example/v/2").await;
        let ignored2: serde_json::Value = client
            .post(format!("http://{addr}/api/rejected-domains/{id2}/ignore"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "suppress_future": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ignored2["suppressed"], true);
        assert_eq!(ignored2["pending_count"], 0);
        assert!(state
            .rejected_store
            .lock()
            .await
            .is_suppressed("noisy.example"));
        let persisted: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join("rejected_domains.json")).unwrap(),
        )
        .unwrap();
        assert!(persisted["suppressed_hosts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h == "noisy.example"));

        // Ignore without a token is rejected; unknown id is a 404.
        let resp = client
            .post(format!("http://{addr}/api/rejected-domains/{id2}/ignore"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = client
            .post(format!("http://{addr}/api/rejected-domains/rej-999/ignore"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_favorite_stats_export_and_delete_endpoints() {
        let dir = temp_dir("histstage3");
        let mut state = AppState::with_detailed_mode(16, false);
        state.history_path = Some(dir.join("playback_history.json"));

        let seed = |id: u64, url: &str, world: &str, detected_at: &str, status: &str| {
            HistoryEntry::new(
                id,
                url.to_string(),
                "output_log_1.txt".to_string(),
                1,
                detected_at.to_string(),
                status.to_string(),
                false,
                Some(world.to_string()),
                VideoMetadata::default(),
            )
        };
        push_history_entry(
            &state,
            seed(1, "https://youtu.be/aaa111", "World A", "2026/12/15 10:00:00", "playing"),
        )
        .await;
        push_history_entry(
            &state,
            seed(2, "https://youtu.be/bbb222", "World A", "2026/12/15 11:00:00", "failed"),
        )
        .await;
        push_history_entry(
            &state,
            seed(3, "https://www.nicovideo.jp/watch/sm9", "World B", "2026/12/15 12:00:00", "playing"),
        )
        .await;
        state.next_history_id.store(4, Ordering::SeqCst);

        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // Filtered reads.
        let all: serde_json::Value = client
            .get(format!("http://{addr}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(all["total"], 3);
        assert_eq!(all["entries"][0]["content_key"], "nicovideo:sm9");
        assert_eq!(all["entries"][1]["service"], "youtube");
        assert_eq!(
            all["entries"][1]["canonical_url"],
            "https://www.youtube.com/watch?v=bbb222"
        );
        assert_eq!(all["entries"][2]["favorite"], false);

        let world_a: serde_json::Value = client
            .get(format!("http://{addr}/api/history?world=World%20A"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(world_a["total"], 2);

        let by_query: serde_json::Value = client
            .get(format!("http://{addr}/api/history?q=bbb222"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(by_query["total"], 1);
        assert_eq!(by_query["entries"][0]["id"], 2);

        let favs: serde_json::Value = client
            .get(format!("http://{addr}/api/history?favorite=true"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(favs["total"], 0);

        // PATCH without a token is rejected.
        let resp = client
            .patch(format!("http://{addr}/api/history/1"))
            .json(&serde_json::json!({ "favorite": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // PATCH with a token sets the favorite and stamps favorite_at.
        let patched: serde_json::Value = client
            .patch(format!("http://{addr}/api/history/1"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "favorite": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(patched["favorite"], true);
        assert!(patched["favorite_at"].is_string());

        // Toggle with an empty body flips it back.
        let toggled: serde_json::Value = client
            .patch(format!("http://{addr}/api/history/1"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(toggled["favorite"], false);
        assert_eq!(toggled["favorite_at"], serde_json::Value::Null);
        // Set it again for the delete/export checks below.
        client
            .patch(format!("http://{addr}/api/history/1"))
            .header("X-CSRF-Token", &token)
            .json(&serde_json::json!({ "favorite": true }))
            .send()
            .await
            .unwrap();

        // Favorite persists to disk.
        let on_disk: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join("playback_history.json")).unwrap(),
        )
        .unwrap();
        let disk_entry = on_disk
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == 1)
            .unwrap();
        assert_eq!(disk_entry["favorite"], true);
        assert!(disk_entry["favorite_at"].is_string());

        // Stats: world + video + status aggregates.
        let stats: serde_json::Value = client
            .get(format!("http://{addr}/api/history/stats"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stats["total"], 3);
        assert_eq!(stats["favorites"], 1);
        assert_eq!(stats["by_world"][0]["world_name"], "World A");
        assert_eq!(stats["by_world"][0]["play_count"], 2);
        assert_eq!(stats["by_world"][0]["top_videos"][0]["content_key"], "youtube:bbb222");
        assert_eq!(stats["by_video"].as_array().unwrap().len(), 3);
        assert_eq!(stats["status"]["playing"], 2);
        assert_eq!(stats["status"]["failed"], 1);

        // Export: JSON document shape.
        let exported = client
            .get(format!("http://{addr}/api/history/export?format=json"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            exported.headers().get("content-type").unwrap(),
            "application/json; charset=utf-8"
        );
        assert!(exported
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"vrchatlogwatcher-history-"));
        let json_doc: serde_json::Value = exported.json().await.unwrap();
        assert_eq!(json_doc["schema_version"], 1);
        assert_eq!(json_doc["count"], 3);
        assert_eq!(json_doc["entries"][0]["service"], "nicovideo");

        // Export: CSV has a BOM, RFC 4180 header, and honors the filter.
        let csv_resp = client
            .get(format!("http://{addr}/api/history/export?format=csv&favorite=true"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            csv_resp.headers().get("content-type").unwrap(),
            "text/csv; charset=utf-8"
        );
        let csv_text = csv_resp.text().await.unwrap();
        assert!(csv_text.starts_with('\u{feff}'));
        assert!(csv_text.contains("detected_at,world_name,title,service,canonical_url,original_url,playback_status,favorite"));
        let csv_lines: Vec<&str> = csv_text
            .trim_start_matches('\u{feff}')
            .lines()
            .collect();
        assert_eq!(csv_lines.len(), 2); // header + the one favorite
        assert!(csv_lines[1].contains("youtube:aaa111") || csv_lines[1].contains("https://youtu.be/aaa111"));

        // Masked export (opt-in): no raw URL, world, or title leaks, and
        // the same value always maps to the same token.
        let masked_resp = client
            .get(format!("http://{addr}/api/history/export?format=json&mask=true"))
            .send()
            .await
            .unwrap();
        let masked_text = masked_resp.text().await.unwrap();
        assert!(!masked_text.contains("youtu.be"));
        assert!(!masked_text.contains("nicovideo.jp"));
        assert!(!masked_text.contains("World A"));
        assert!(!masked_text.contains("Video A"));
        let masked_doc: serde_json::Value = serde_json::from_str(&masked_text).unwrap();
        assert_eq!(masked_doc["masked"], true);
        assert_eq!(masked_doc["count"], 3);
        let masked_entries = masked_doc["entries"].as_array().unwrap();
        assert!(masked_entries
            .iter()
            .all(|e| e["original_url"].as_str().unwrap_or("").starts_with("url-")));

        // Unknown format is a 400.
        let resp = client
            .get(format!("http://{addr}/api/history/export?format=xml"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // DELETE one entry (unknown id is a 404; no token is a 403).
        let resp = client
            .delete(format!("http://{addr}/api/history/2"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = client
            .delete(format!("http://{addr}/api/history/999"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let deleted: serde_json::Value = client
            .delete(format!("http://{addr}/api/history/2"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(deleted["ok"], true);
        assert_eq!(deleted["deleted"], 2);
        assert_eq!(deleted["remaining"], 2);

        // Bulk delete removes only non-favorites (id 3); the favorite (id 1) stays.
        let bulk: serde_json::Value = client
            .delete(format!("http://{addr}/api/history"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bulk["deleted"], 1);
        assert_eq!(bulk["remaining"], 1);
        let remaining: serde_json::Value = client
            .get(format!("http://{addr}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(remaining["total"], 1);
        assert_eq!(remaining["entries"][0]["id"], 1);

        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_api_get_post_and_skip_flow() {
        use crate::update_checker::{mock_github_server, test_next_release_tag};

        let tag = test_next_release_tag();
        let release_path = format!("releases/tag/{tag}");

        let dir = temp_dir("update_api");
        let app_state_path = dir.join("app_state.json");
        let release = serde_json::json!({
            "tag_name": tag.as_str(),
            "name": tag.as_str(),
            "html_url": format!("https://github.com/ok69/VrchatlogWatcher/{release_path}"),
            "prerelease": false,
            "draft": false,
            "published_at": "2026-12-20T10:00:00Z"
        })
        .to_string();
        let (mock_addr, _seen, mock_task) = mock_github_server(200, release).await;

        let mut state = AppState::with_detailed_mode(16, false);
        state.update_api_base = format!("http://{mock_addr}");
        state.app_state_path = Some(app_state_path);
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // GET before any check: current version, nothing known yet.
        let before: serde_json::Value = client
            .get(format!("http://{addr}/api/update"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(before["current_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(before["latest_version"], serde_json::Value::Null);
        assert_eq!(before["update_available"], false);
        assert_eq!(before["checking"], false);

        // POST without the CSRF token is rejected by the middleware.
        let no_token = client
            .post(format!("http://{addr}/api/update"))
            .send()
            .await
            .unwrap();
        assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

        // POST runs a manual check against the mock GitHub API.
        let checked: serde_json::Value = client
            .post(format!("http://{addr}/api/update"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(checked["latest_version"], tag.as_str());
        assert!(checked["latest_url"]
            .as_str()
            .unwrap()
            .contains(release_path.as_str()));
        assert_eq!(checked["latest_prerelease"], false);
        assert_eq!(checked["update_available"], true);
        assert!(checked["last_checked_at"].as_str().is_some());

        // GET now reports the same state without fetching again.
        let after: serde_json::Value = client
            .get(format!("http://{addr}/api/update"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(after["latest_version"], tag.as_str());
        assert_eq!(after["update_available"], true);

        // Skip via PUT /api/config (the UI's skip path): the next GET
        // shows the version as skipped without another check.
        let cfg: serde_json::Value = client
            .get(format!("http://{addr}/api/config"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut payload = cfg["config"].clone();
        payload["updates"]["skipped_version"] = serde_json::json!(tag.as_str());
        payload["generation"] = cfg["generation"].clone();
        let saved: serde_json::Value = client
            .put(format!("http://{addr}/api/config"))
            .header("X-CSRF-Token", &token)
            .json(&payload)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(saved["config"]["updates"]["skipped_version"], tag.as_str());

        let skipped: serde_json::Value = client
            .get(format!("http://{addr}/api/update"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(skipped["latest_version"], tag.as_str());
        assert_eq!(skipped["update_available"], false);
        assert_eq!(skipped["skipped_version"], tag.as_str());

        mock_task.abort();
        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_api_manual_check_failure_is_recorded_not_fatal() {
        use crate::update_checker::mock_github_server;

        let dir = temp_dir("update_api_fail");
        let (mock_addr, _seen, mock_task) = mock_github_server(
            403,
            r#"{"message":"API rate limit exceeded"}"#.to_string(),
        )
        .await;
        let mut state = AppState::with_detailed_mode(16, false);
        state.update_api_base = format!("http://{mock_addr}");
        state.app_state_path = Some(dir.join("app_state.json"));
        let (addr, server_task) = start_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let token = fetch_csrf_token(&client, addr).await;

        // The endpoint still answers 200; the failure is in the payload.
        let resp = client
            .post(format!("http://{addr}/api/update"))
            .header("X-CSRF-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let checked: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(checked["update_available"], false);
        assert!(checked["error"].as_str().unwrap().contains("403"));
        assert!(checked["last_checked_at"].as_str().is_some());

        mock_task.abort();
        server_task.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn allow_save_error_keeps_pending_event_for_retry() {
        let dir = temp_dir("retry_allow");
        let path = dir.join("config.json");
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service = ConfigService::load_or_create(&path);
        let id = seed_rejected_event(&state, "https://retry.invalid/test").await;
        let tmp = path.with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(allow_rejected_domain_handler(State(state.clone()), Path(id.clone()), None).await.is_err());
        assert_eq!(state.rejected_store.lock().await.pending_count(), 1);
        std::fs::remove_dir(tmp).unwrap();
        assert!(allow_rejected_domain_handler(State(state.clone()), Path(id), None).await.is_ok());
        assert_eq!(state.rejected_store.lock().await.pending_count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn favorite_write_failure_does_not_change_memory() {
        let dir = temp_dir("favorite_failure");
        let mut state = AppState::with_detailed_mode(16, false);
        state.history_path = Some(dir.join("history.json"));
        std::fs::create_dir(dir.join("history.json.tmp")).unwrap();
        let entry = HistoryEntry::new(1, "https://media.invalid/v".into(), "test".into(),
            1, "2026/12/16 00:00:00".into(), "unknown".into(), false, None, Default::default());
        state.history.write().await.push_front(entry);
        assert!(patch_history_handler(State(state.clone()), Path(1), None).await.is_err());
        assert!(!state.history.read().await[0].favorite);
        let _ = std::fs::remove_dir_all(dir);
    }
}
