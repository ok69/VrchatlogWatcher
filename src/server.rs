use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::history_store::{
    merge_imported_history, save_history_file, scan_past_logs, MAX_HISTORY_ENTRIES,
};
use crate::metadata::fetch_video_metadata;
use crate::models::{AppState, HistoryEntry, RelayUiMessage};

const MAX_IMPORT_ENRICH_COUNT: usize = 60;

const RELAY_HTML: &str = include_str!("relay.html");

#[derive(Debug, Serialize)]
struct HistoryApiResponse {
    detailed_log_mode: bool,
    entries: Vec<HistoryEntry>,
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

/// Builds the `axum::Router` for `/`, `/ws`, `/api/history`, `/api/history/import`, and `/api/detailed-mode`.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(relay_page_handler))
        .route("/ws", get(ws_handler))
        .route("/api/history", get(history_handler))
        .route("/api/history/import", post(import_history_handler))
        .route("/api/detailed-mode", post(detailed_mode_handler))
        .with_state(state)
}

/// Binds the local relay server exclusively to `127.0.0.1:<port>`.
pub async fn bind_local_server(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(addr).await
}

async fn relay_page_handler() -> Html<&'static str> {
    Html(RELAY_HTML)
}

async fn history_handler(State(state): State<AppState>) -> Json<HistoryApiResponse> {
    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let entries = state.history.read().await.iter().cloned().collect();
    Json(HistoryApiResponse {
        detailed_log_mode: detailed,
        entries,
    })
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

    let allowed = state.allowed_domains.clone();
    let cooldown = state.cooldown_sec;

    let candidates = tokio::task::spawn_blocking(move || scan_past_logs(&log_dir, &allowed, cooldown))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let (added, enrich_targets, snapshot, total) = {
        let mut guard = state.history.write().await;
        let mut vec: Vec<HistoryEntry> = guard.iter().cloned().collect();
        let (added, enrich_targets) = merge_imported_history(&mut vec, candidates, || {
            state.next_history_id.fetch_add(1, Ordering::SeqCst)
        });
        *guard = vec.iter().cloned().collect();
        let total = guard.len();
        (added, enrich_targets, vec, total)
    };

    if added > 0 {
        persist_history(&state).await;
    }

    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::HistorySnapshot {
        detailed_log_mode: detailed,
        entries: snapshot,
    });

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
) -> Json<DetailedModeResponse> {
    state.detailed_log_mode.store(req.enabled, Ordering::SeqCst);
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
                .map(|e| (e.id, e.url.clone()))
                .collect()
        };

        if !missing.is_empty() {
            let st = state.clone();
            tokio::spawn(async move {
                enrich_batch_metadata(st, missing).await;
            });
        }
    }

    Json(DetailedModeResponse {
        detailed_log_mode: req.enabled,
    })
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

/// Inserts a new history entry at the front of `state.history` (bounded to `MAX_HISTORY_ENTRIES`).
pub async fn push_history_entry(state: &AppState, entry: HistoryEntry) {
    {
        let mut guard = state.history.write().await;
        guard.push_front(entry.clone());
        while guard.len() > MAX_HISTORY_ENTRIES {
            guard.pop_back();
        }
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
}

impl ClientCountGuard {
    fn new(state: AppState) -> Self {
        let prev = state.connected_clients.fetch_add(1, Ordering::SeqCst);
        info!("WebSocket client connected (active={})", prev + 1);
        Self { state }
    }
}

impl Drop for ClientCountGuard {
    fn drop(&mut self) {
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

    // Replay the latest event on connect so the very first browser launch does not
    // miss the URL that triggered opening the relay tab.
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
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(_)) => {
                        debug!("Ignoring incoming WebSocket message from relay client");
                    }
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
    use crate::metadata::VideoMetadata;
    use crate::models::UrlDetectedEvent;

    #[tokio::test]
    async fn relay_server_serves_html_and_streams_ws_events() {
        let state = AppState::new(16);
        let first_event = UrlDetectedEvent {
            url: "https://www.youtube.com/watch?v=initial".to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: 10,
        };
        *state.latest_event.write().await = Some(first_event.clone());

        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Verify GET / returns HTML containing target window name and controls
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("vrchat_watch_target"));
        assert!(resp.contains("manual-open-btn"));
        assert!(resp.contains("detailed-mode-btn"));
        assert!(resp.contains("import-history-btn"));
        assert!(resp.contains("groupConsecutiveEntries"));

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
        state.allowed_domains = vec!["youtu.be".to_string(), "youtube.com".to_string()];

        push_history_entry(
            &state,
            HistoryEntry {
                id: 1,
                url: "https://youtu.be/manual".to_string(),
                source_file: "output_log_1.txt".to_string(),
                line_number: 100,
                detected_at: "2026/12/14 23:40:00".to_string(),
                playback_status: "playing".to_string(),
                browser_muted: true,
                world_name: Some("Test World".to_string()),
                metadata: VideoMetadata {
                    title: Some("Sample Video".to_string()),
                    author: Some("Creator".to_string()),
                    site_name: Some("YouTube".to_string()),
                    thumbnail_url: Some("https://i.ytimg.com/vi/manual/hqdefault.jpg".to_string()),
                },
            },
        )
        .await;
        state.next_history_id.store(2, Ordering::SeqCst);

        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::new();
        let imported: serde_json::Value = client
            .post(format!("http://{addr}/api/history/import"))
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
}
