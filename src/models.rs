use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize},
    Arc,
};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, Mutex, RwLock, Semaphore};

use crate::config_service::ConfigService;
use crate::metadata::{build_metadata_client, VideoMetadata};
use crate::notifications::Notifier;
use crate::rejected_events::{RejectedEvent, RejectedEventStore};
use crate::security::generate_csrf_token;
use crate::tray::TrayStatus;
use crate::update_checker::{UpdateStatus, GITHUB_API_BASE};
use crate::url_filter::PlaybackOutcome;

/// Events flowing from the log watcher to the dispatcher.
#[derive(Debug)]
pub enum RelayEvent {
    UrlDetected {
        event: UrlDetectedEvent,
        world_name: Option<String>,
        record_history: bool,
        started: std::time::Instant,
    },
    PlaybackOutcome(PlaybackOutcome, String),
    PlaybackUncertain(String),
    InvalidatePlayback,
    /// A URL rejected by the allow-list, kept as a rejected-domain event
    /// (DESIGN.md §5). The dispatcher records it, not the watcher, so
    /// file I/O and toasts stay out of the log-polling thread.
    RejectedUrl {
        url: String,
        host: String,
        world_name: Option<String>,
    },
}

/// Detected video URL event with log traceability metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UrlDetectedEvent {
    pub url: String,
    pub source_file: String,
    pub line_number: usize,
    /// Timestamp of the log event (`YYYY/MM/DD HH:MM:SS`), when the line
    /// carried one. Catch-up history entries keep the original time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_timestamp: Option<String>,
    /// Content-addressed id of the log line this URL came from
    /// (`crate::event_id`). Makes re-imports and catch-up replays
    /// idempotent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// True when the event was recovered from data written while the tool
    /// was not watching: history only, never an automatic browser open,
    /// toast, or mute.
    #[serde(default)]
    pub catch_up: bool,
}

/// Real-time VRChat playback and browser mute status pushed to the relay page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackStatusMessage {
    pub kind: String,
    pub status: String,
    pub browser_muted: bool,
}

/// Single playback history entry displayed in the relay UI.
/// `url` is always the original URL from the log; `canonical_url`,
/// `content_key`, and `service` are the Stage 3 normalization (§8).
/// New fields are all `#[serde(default)]` so old `playback_history.json`
/// files load unchanged and are backfilled on load (§13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: u64,
    pub url: String,
    #[serde(default)]
    pub canonical_url: String,
    #[serde(default)]
    pub content_key: String,
    #[serde(default)]
    pub service: String,
    pub source_file: String,
    pub line_number: usize,
    pub detected_at: String,
    pub playback_status: String,
    pub browser_muted: bool,
    #[serde(default)]
    pub world_name: Option<String>,
    pub metadata: VideoMetadata,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub favorite_at: Option<String>,
    #[serde(default)]
    pub play_count_key: String,
    /// Deterministic content id (SHA-256). Missing in pre-v0.2.1 files and
    /// backfilled on load; see [`crate::event_id`].
    #[serde(default)]
    pub event_id: String,
}

impl HistoryEntry {
    /// Builds an entry, deriving the normalization fields from `url`.
    pub fn new(
        id: u64,
        url: String,
        source_file: String,
        line_number: usize,
        detected_at: String,
        playback_status: String,
        browser_muted: bool,
        world_name: Option<String>,
        metadata: VideoMetadata,
    ) -> Self {
        let norm = crate::url_normalizer::normalize_url(&url);
        Self {
            id,
            url,
            canonical_url: norm.canonical_url,
            content_key: norm.content_key.clone(),
            service: norm.service,
            source_file,
            line_number,
            detected_at,
            playback_status,
            browser_muted,
            world_name,
            metadata,
            favorite: false,
            favorite_at: None,
            play_count_key: norm.content_key,
            event_id: String::new(),
        }
    }

    /// Fills normalization fields missing from an old history file, using
    /// the original URL. Entries already normalized are left untouched.
    pub fn backfill_normalization(&mut self) {
        if !self.content_key.is_empty() {
            return;
        }
        let norm = crate::url_normalizer::normalize_url(&self.url);
        self.canonical_url = norm.canonical_url;
        self.content_key = norm.content_key.clone();
        self.service = norm.service;
        self.play_count_key = norm.content_key;
    }

    /// Fills `event_id` when it is missing: an old history file, or an entry
    /// created from a path without a byte range. Deterministic, so loading
    /// the same file twice yields the same ids.
    pub fn ensure_event_id(&mut self) {
        if self.event_id.is_empty() {
            self.event_id = crate::event_id::legacy_id(
                &self.source_file,
                self.line_number,
                &self.url,
                &self.detected_at,
            );
        }
    }

    /// Aggregation key for stats: the content key when known, else the URL.
    pub fn aggregate_key(&self) -> &str {
        if self.play_count_key.is_empty() {
            if self.content_key.is_empty() {
                &self.url
            } else {
                &self.content_key
            }
        } else {
            &self.play_count_key
        }
    }

    /// URL used for metadata fetching: the canonical URL when known, else
    /// the original URL. The browser still opens the original URL.
    pub fn metadata_url(&self) -> &str {
        if self.canonical_url.is_empty() {
            &self.url
        } else {
            &self.canonical_url
        }
    }
}

/// History & mode updates pushed over WebSocket to the relay UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum RelayUiMessage {
    #[serde(rename = "playback_fallback")]
    PlaybackFallback { event: UrlDetectedEvent, allow_new: bool },
    #[serde(rename = "snapshot")]
    RelaySnapshot {
        revision: u64,
        event_id: String,
        result: String,
        current: Option<UrlDetectedEvent>,
        playback: Option<PlaybackStatusMessage>,
        audio: String,
    },
    #[serde(rename = "history_snapshot")]
    HistorySnapshot {
        detailed_log_mode: bool,
        entries: Vec<HistoryEntry>,
    },
    #[serde(rename = "history_upsert")]
    HistoryUpsert { entry: HistoryEntry },
    #[serde(rename = "detailed_mode")]
    DetailedMode { enabled: bool },
    /// Configuration changed (DESIGN.md §12.1). `restart_required` is true
    /// when the new config changes the local server port.
    #[serde(rename = "config_changed")]
    ConfigChanged {
        generation: u64,
        restart_required: bool,
    },
    /// Monitoring paused/resumed (DESIGN.md §12.1). `rejected_pending_count`
    /// is included when the sender knows it, so the rejected-domains badge
    /// stays fresh without a separate fetch.
    #[serde(rename = "status_changed")]
    StatusChanged {
        monitoring: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejected_pending_count: Option<usize>,
    },
    /// A rejected-domain event was recorded or updated (DESIGN.md §12.1).
    /// Clients reload the rejected-domains list on this message.
    #[serde(rename = "rejected_domain")]
    RejectedDomain {
        event: RejectedEvent,
        pending_count: usize,
    },
    /// A history entry's favorite flag changed (DESIGN.md §12.1). Other
    /// tabs update the entry in place instead of reloading the list.
    #[serde(rename = "favorite_changed")]
    FavoriteChanged { entry: HistoryEntry },
}

/// Shared application state for the local relay HTTP/WebSocket server.
#[derive(Clone)]
pub struct AppState {
    pub tx: broadcast::Sender<UrlDetectedEvent>,
    pub status_tx: broadcast::Sender<PlaybackStatusMessage>,
    pub ui_tx: broadcast::Sender<RelayUiMessage>,
    pub connected_clients: Arc<AtomicUsize>,
    pub relay_wake: Arc<tokio::sync::watch::Sender<()>>,
    pub relay_drivers: Arc<std::sync::Mutex<crate::relay_driver::RelayDrivers>>,
    pub latest_event: Arc<RwLock<Option<UrlDetectedEvent>>>,
    pub latest_status: Arc<RwLock<Option<PlaybackStatusMessage>>>,
    pub history: Arc<RwLock<VecDeque<HistoryEntry>>>,
    pub next_history_id: Arc<AtomicU64>,
    pub detailed_log_mode: Arc<AtomicBool>,
    pub metadata_client: reqwest::Client,
    /// Serializes history file writes so a newer snapshot can never be
    /// overwritten by an older one racing it.
    pub history_save_lock: Arc<Mutex<()>>,
    /// Keeps concurrent imports from scanning the same checkpoint state.
    pub history_import_lock: Arc<Mutex<()>>,
    /// Bounds concurrent metadata fetches (shared by single + batch enrich).
    pub metadata_semaphore: Arc<Semaphore>,
    pub history_path: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
    /// Allowed domains, kept in sync with the current config snapshot so
    /// the import endpoint follows config changes without a restart.
    pub allowed_domains: Arc<RwLock<Vec<String>>>,
    /// Cooldown in seconds, kept in sync with the current config snapshot.
    pub cooldown_sec: Arc<AtomicU64>,
    /// Generation-numbered configuration (DESIGN.md §7.1).
    pub config_service: ConfigService,
    /// Per-process CSRF token for mutating admin APIs (DESIGN.md §14).
    pub csrf_token: Arc<String>,
    /// Whether the log watcher is running (pause/resume lands in Stage 1).
    pub monitoring_active: Arc<AtomicBool>,
    /// Graceful-shutdown trigger: set by Ctrl+C handling or
    /// `POST /api/shutdown`, watched by the server, watcher and dispatcher.
    pub shutdown_tx: watch::Sender<bool>,
    /// Receiver side of the shutdown trigger (cloned by main).
    pub shutdown_rx: watch::Receiver<bool>,
    /// Sends tray icon status updates to the tray thread, if one runs
    /// (Windows). `None` on Linux / when no tray is active.
    pub tray_status_tx: Option<std::sync::mpsc::Sender<TrayStatus>>,
    /// Pending rejected-domain events (Stage 2 fills this; Stage 1 keeps 0).
    /// Shown in the tray menu and the rejected-domains tab.
    pub rejected_pending_count: Arc<AtomicUsize>,
    /// Path of the loaded `config.json` (shown in the info tab).
    pub config_path: Option<PathBuf>,
    /// Rejected-domain event store (DESIGN.md §5), persisted to
    /// `rejected_domains.json` next to `config.json`.
    pub rejected_store: Arc<tokio::sync::Mutex<RejectedEventStore>>,
    /// Serializes rejected-domains file writes.
    pub rejected_save_lock: Arc<Mutex<()>>,
    /// Path of `rejected_domains.json` (shown in the info tab later).
    pub rejected_domains_path: Option<PathBuf>,
    /// Deduplicating toast sender (DESIGN.md §6).
    pub notifier: Arc<Notifier>,
    /// Sender into the dispatcher's event queue, used by the allow API to
    /// reprocess a just-allowed URL immediately (§5.2).
    pub event_tx: Option<tokio::sync::mpsc::Sender<RelayEvent>>,
    /// Latest known update-check state (Stage 4, DESIGN.md §11),
    /// served by `GET /api/update` and shown in the info tab.
    pub update_status: Arc<RwLock<UpdateStatus>>,
    /// Serializes update checks so two triggers cannot fetch concurrently.
    pub update_check_lock: Arc<Mutex<()>>,
    /// GitHub API base URL for update checks (overridable for tests).
    pub update_api_base: String,
    /// Path of `app_state.json` (update bookkeeping lives here).
    pub app_state_path: Option<PathBuf>,
    /// Path of `import_checkpoints.json` (sparse past-log import progress).
    pub import_checkpoint_path: Option<PathBuf>,
    /// Path of `log_cursors.json` (read so imported event ids match the
    /// live watcher's source generation).
    pub log_cursor_path: Option<PathBuf>,
}

impl AppState {
    /// Creates a new `AppState` with broadcast channels of the given capacity.
    #[allow(dead_code)]
    pub fn new(channel_capacity: usize) -> Self {
        Self::with_detailed_mode(channel_capacity, true)
    }

    pub fn with_detailed_mode(channel_capacity: usize, detailed_log_mode: bool) -> Self {
        let (tx, _) = broadcast::channel(channel_capacity);
        let (status_tx, _) = broadcast::channel(channel_capacity);
        let (ui_tx, _) = broadcast::channel(channel_capacity);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Self {
            tx,
            status_tx,
            ui_tx,
            connected_clients: Arc::new(AtomicUsize::new(0)),
            relay_drivers: Default::default(),
            relay_wake: Arc::new(watch::channel(()).0),
            latest_event: Arc::new(RwLock::new(None)),
            latest_status: Arc::new(RwLock::new(None)),
            history: Arc::new(RwLock::new(VecDeque::new())),
            next_history_id: Arc::new(AtomicU64::new(1)),
            detailed_log_mode: Arc::new(AtomicBool::new(detailed_log_mode)),
            metadata_client: build_metadata_client(),
            history_save_lock: Arc::new(Mutex::new(())),
            history_import_lock: Arc::new(Mutex::new(())),
            metadata_semaphore: Arc::new(Semaphore::new(4)),
            history_path: None,
            log_dir: None,
            allowed_domains: Arc::new(RwLock::new(Vec::new())),
            cooldown_sec: Arc::new(AtomicU64::new(15)),
            config_service: ConfigService::from_config(crate::config::Config::default()),
            csrf_token: Arc::new(generate_csrf_token()),
            monitoring_active: Arc::new(AtomicBool::new(true)),
            shutdown_tx,
            shutdown_rx,
            tray_status_tx: None,
            rejected_pending_count: Arc::new(AtomicUsize::new(0)),
            config_path: None,
            rejected_store: Arc::new(tokio::sync::Mutex::new(RejectedEventStore::new())),
            rejected_save_lock: Arc::new(Mutex::new(())),
            rejected_domains_path: None,
            notifier: Arc::new(Notifier::new()),
            event_tx: None,
            update_status: Arc::new(RwLock::new(UpdateStatus::default())),
            update_check_lock: Arc::new(Mutex::new(())),
            update_api_base: GITHUB_API_BASE.to_string(),
            app_state_path: None,
            import_checkpoint_path: None,
            log_cursor_path: None,
        }
    }

    /// Refreshes the cached pending rejected-domain count from the store
    /// (tray menu + tab badge read this atomically).
    pub async fn sync_rejected_pending_count(&self) {
        let count = self.rejected_store.lock().await.pending_count();
        self.rejected_pending_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// Builds the `status_changed` WS message with the current monitoring
    /// state and pending rejected-domain count.
    pub fn status_changed_message(&self) -> RelayUiMessage {
        RelayUiMessage::StatusChanged {
            monitoring: self.monitoring_active.load(std::sync::atomic::Ordering::SeqCst),
            rejected_pending_count: Some(
                self.rejected_pending_count
                    .load(std::sync::atomic::Ordering::SeqCst),
            ),
        }
    }
}
