use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize},
    Arc,
};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex, RwLock, Semaphore};

use crate::metadata::{build_metadata_client, VideoMetadata};

/// Detected video URL event with log traceability metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UrlDetectedEvent {
    pub url: String,
    pub source_file: String,
    pub line_number: usize,
}

/// Real-time VRChat playback and browser mute status pushed to the relay page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackStatusMessage {
    pub kind: String,
    pub status: String,
    pub browser_muted: bool,
}

/// Single playback history entry displayed in the relay UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: u64,
    pub url: String,
    pub source_file: String,
    pub line_number: usize,
    pub detected_at: String,
    pub playback_status: String,
    pub browser_muted: bool,
    #[serde(default)]
    pub world_name: Option<String>,
    pub metadata: VideoMetadata,
}

/// History & mode updates pushed over WebSocket to the relay UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum RelayUiMessage {
    #[serde(rename = "history_snapshot")]
    HistorySnapshot {
        detailed_log_mode: bool,
        entries: Vec<HistoryEntry>,
    },
    #[serde(rename = "history_upsert")]
    HistoryUpsert { entry: HistoryEntry },
    #[serde(rename = "detailed_mode")]
    DetailedMode { enabled: bool },
}

/// Shared application state for the local relay HTTP/WebSocket server.
#[derive(Clone)]
pub struct AppState {
    pub tx: broadcast::Sender<UrlDetectedEvent>,
    pub status_tx: broadcast::Sender<PlaybackStatusMessage>,
    pub ui_tx: broadcast::Sender<RelayUiMessage>,
    pub connected_clients: Arc<AtomicUsize>,
    pub latest_event: Arc<RwLock<Option<UrlDetectedEvent>>>,
    pub latest_status: Arc<RwLock<Option<PlaybackStatusMessage>>>,
    pub history: Arc<RwLock<VecDeque<HistoryEntry>>>,
    pub next_history_id: Arc<AtomicU64>,
    pub detailed_log_mode: Arc<AtomicBool>,
    pub metadata_client: reqwest::Client,
    /// Serializes history file writes so a newer snapshot can never be
    /// overwritten by an older one racing it.
    pub history_save_lock: Arc<Mutex<()>>,
    /// Bounds concurrent metadata fetches (shared by single + batch enrich).
    pub metadata_semaphore: Arc<Semaphore>,
    pub history_path: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
    pub allowed_domains: Vec<String>,
    pub cooldown_sec: u64,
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
        Self {
            tx,
            status_tx,
            ui_tx,
            connected_clients: Arc::new(AtomicUsize::new(0)),
            latest_event: Arc::new(RwLock::new(None)),
            latest_status: Arc::new(RwLock::new(None)),
            history: Arc::new(RwLock::new(VecDeque::new())),
            next_history_id: Arc::new(AtomicU64::new(1)),
            detailed_log_mode: Arc::new(AtomicBool::new(detailed_log_mode)),
            metadata_client: build_metadata_client(),
            history_save_lock: Arc::new(Mutex::new(())),
            metadata_semaphore: Arc::new(Semaphore::new(4)),
            history_path: None,
            log_dir: None,
            allowed_domains: Vec::new(),
            cooldown_sec: 15,
        }
    }
}
