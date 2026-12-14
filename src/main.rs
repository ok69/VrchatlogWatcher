mod audio_control;
mod browser;
mod cdp;
mod config;
mod history_store;
mod log_watcher;
mod metadata;
mod models;
mod server;
mod url_filter;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::audio_control::BrowserAudioController;
use crate::cdp::CdpController;
use crate::config::{default_config_path, Config, TabControlMode};
use crate::history_store::{
    default_history_path, extract_entering_room, load_history_file, MAX_HISTORY_ENTRIES,
};
use crate::log_watcher::{LogLine, LogWatcher};
use crate::metadata::quick_metadata_hint;
use crate::models::{
    AppState, HistoryEntry, PlaybackStatusMessage, RelayUiMessage, UrlDetectedEvent,
};
use crate::server::{enrich_history_metadata, persist_history, push_history_entry};
use crate::url_filter::{
    detect_playback_outcome, validate_url, PlaybackOutcome, UrlDebouncer, UrlExtractor,
};

enum RelayEvent {
    UrlDetected {
        event: UrlDetectedEvent,
        world_name: Option<String>,
    },
    PlaybackOutcome(PlaybackOutcome),
}

#[tokio::main]
async fn main() {
    init_logging();

    let config_path = parse_config_arg().unwrap_or_else(default_config_path);
    let (config, created) = match Config::load_or_create(&config_path) {
        Ok(res) => res,
        Err(err) => {
            error!(
                "Failed to load or create config file {}: {err}",
                config_path.display()
            );
            std::process::exit(1);
        }
    };

    if created {
        info!("Generated default config.json at {}", config_path.display());
    } else {
        info!("Loaded configuration from {}", config_path.display());
    }

    let mode = match config.control_mode() {
        Ok(m) => m,
        Err(err) => {
            error!("{err}");
            std::process::exit(1);
        }
    };

    let Some(log_dir) = config.resolve_log_dir() else {
        error!(
            "Could not resolve VRChat log directory automatically. Please set 'log_dir' in {}.",
            config_path.display()
        );
        std::process::exit(1);
    };

    let history_path = default_history_path(&config_path);

    info!(
        "Starting vrchat-url-relay (mode={:?}, log_dir={}, history_file={}, cooldown={}s, auto_mute_browser={}, detailed_log_mode={})",
        mode,
        log_dir.display(),
        history_path.display(),
        config.cooldown_sec,
        config.auto_mute_browser,
        config.detailed_log_mode
    );

    let mut state = AppState::with_detailed_mode(64, config.detailed_log_mode);
    state.history_path = Some(history_path.clone());
    state.log_dir = Some(log_dir.clone());
    state.allowed_domains = config.allowed_domains.clone();
    state.cooldown_sec = config.cooldown_sec;

    match load_history_file(&history_path) {
        Ok(mut loaded) => {
            if loaded.len() > MAX_HISTORY_ENTRIES {
                loaded.truncate(MAX_HISTORY_ENTRIES);
            }
            let max_id = loaded.iter().map(|e| e.id).max().unwrap_or(0);
            state.next_history_id.store(max_id + 1, Ordering::SeqCst);
            let count = loaded.len();
            *state.history.write().await = loaded.into_iter().collect();
            if count > 0 {
                info!("Loaded {count} playback history entries from {}", history_path.display());
            }
        }
        Err(err) => {
            warn!("Failed to load playback history {}: {err}", history_path.display());
        }
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server_handle = if mode == TabControlMode::LocalRelay {
        let listener = match server::bind_local_server(config.local_server_port).await {
            Ok(l) => l,
            Err(err) => {
                error!(
                    "Failed to bind local relay server on 127.0.0.1:{}: {err}",
                    config.local_server_port
                );
                std::process::exit(1);
            }
        };
        let local_addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| format!("127.0.0.1:{}", config.local_server_port));
        info!("Local relay server listening at http://{local_addr}/");

        let router = server::build_router(state.clone());
        let mut server_shutdown = shutdown_rx.clone();
        Some(tokio::spawn(async move {
            let graceful = axum::serve(listener, router).with_graceful_shutdown(async move {
                while !*server_shutdown.borrow() {
                    if server_shutdown.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(err) = graceful.await {
                error!("Local relay server error: {err}");
            }
        }))
    } else {
        None
    };

    let (event_tx, event_rx) = mpsc::channel::<RelayEvent>(128);

    let watcher_config = config.clone();
    let watcher_shutdown = shutdown_rx.clone();
    let watcher_handle = tokio::task::spawn_blocking(move || {
        run_log_watcher_loop(log_dir, watcher_config, event_tx, watcher_shutdown);
    });

    let dispatch_handle = tokio::spawn(run_dispatcher(config, mode, state, event_rx));

    if let Err(err) = tokio::signal::ctrl_c().await {
        warn!("Failed to listen for Ctrl+C: {err}");
    }
    info!("Shutdown signal received, stopping...");
    let _ = shutdown_tx.send(true);

    let _ = watcher_handle.await;
    let _ = dispatch_handle.await;
    if let Some(handle) = server_handle {
        let _ = handle.await;
    }

    info!("Shutdown complete.");
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn parse_config_arg() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            return args.next().map(PathBuf::from);
        }
        if let Some(s) = arg.to_str() {
            if let Some(path) = s.strip_prefix("--config=") {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

fn current_local_datetime() -> String {
    #[cfg(windows)]
    {
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!(
            "{:04}/{:02}/{:02} {:02}:{:02}:{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() % 86400)
            .unwrap_or(0);
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("-- {h:02}:{m:02}:{s:02}")
    }
}

fn run_log_watcher_loop(
    log_dir: PathBuf,
    config: Config,
    event_tx: mpsc::Sender<RelayEvent>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let poll_interval = Duration::from_millis(config.poll_interval_ms.max(10));
    let file_check_interval = Duration::from_secs(config.file_check_interval_sec.max(1));

    let mut watcher = LogWatcher::new(log_dir);
    watcher.initialize();

    let extractor = UrlExtractor::new();
    let mut debouncer = UrlDebouncer::new(Duration::from_secs(config.cooldown_sec));
    let mut current_world: Option<String> = None;
    let mut last_file_check = Instant::now();

    while !*shutdown_rx.borrow() {
        if last_file_check.elapsed() >= file_check_interval {
            let drained = watcher.check_for_newer_file();
            process_lines(
                drained,
                &extractor,
                &config.allowed_domains,
                &mut debouncer,
                &mut current_world,
                &event_tx,
            );
            last_file_check = Instant::now();
        }

        let lines = watcher.poll_lines();
        process_lines(
            lines,
            &extractor,
            &config.allowed_domains,
            &mut debouncer,
            &mut current_world,
            &event_tx,
        );

        std::thread::sleep(poll_interval);
    }
}

fn process_lines(
    lines: Vec<LogLine>,
    extractor: &UrlExtractor,
    allowed_domains: &[String],
    debouncer: &mut UrlDebouncer,
    current_world: &mut Option<String>,
    event_tx: &mpsc::Sender<RelayEvent>,
) {
    for line in lines {
        if let Some(room) = extract_entering_room(&line.content) {
            *current_world = Some(room);
        }

        if let Some(raw_url) = extractor.extract(&line.content) {
            match validate_url(&raw_url, allowed_domains) {
                Ok(valid_url) => {
                    if !debouncer.check_and_record(&valid_url, Instant::now()) {
                        debug!(
                            "Debounced duplicate URL within cooldown: {} ({}:{})",
                            valid_url, line.source_file, line.line_number
                        );
                        continue;
                    }

                    let event = UrlDetectedEvent {
                        url: valid_url,
                        source_file: line.source_file,
                        line_number: line.line_number,
                    };
                    if event_tx
                        .blocking_send(RelayEvent::UrlDetected {
                            event,
                            world_name: current_world.clone(),
                        })
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                Err(reason) => {
                    warn!(
                        "Rejected URL '{raw_url}' from {}:{} ({reason})",
                        line.source_file, line.line_number
                    );
                }
            }
        }

        if let Some(outcome) = detect_playback_outcome(&line.content) {
            if event_tx
                .blocking_send(RelayEvent::PlaybackOutcome(outcome))
                .is_err()
            {
                break;
            }
        }
    }
}

async fn publish_status(state: &AppState, status: &str, browser_muted: bool) {
    let msg = PlaybackStatusMessage {
        kind: "playback_status".to_string(),
        status: status.to_string(),
        browser_muted,
    };
    *state.latest_status.write().await = Some(msg.clone());
    let _ = state.status_tx.send(msg);
}

async fn update_history_playback_status(
    state: &AppState,
    entry_id: u64,
    playback_status: &str,
    browser_muted: bool,
) {
    let updated = {
        let mut guard = state.history.write().await;
        if let Some(entry) = guard.iter_mut().find(|e| e.id == entry_id) {
            entry.playback_status = playback_status.to_string();
            entry.browser_muted = browser_muted;
            Some(entry.clone())
        } else {
            None
        }
    };
    if let Some(entry) = updated {
        let _ = state.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
        persist_history(state).await;
    }
}

async fn run_dispatcher(
    config: Config,
    mode: TabControlMode,
    state: AppState,
    mut event_rx: mpsc::Receiver<RelayEvent>,
) {
    let mut cdp = CdpController::new(config.cdp_endpoint.clone());
    let mut audio = BrowserAudioController::new(&config.browser_command);
    if config.auto_mute_browser {
        info!(
            "Browser auto-mute enabled (target processes: {:?})",
            audio.target_process_names()
        );
    }

    let mut last_relay_launch: Option<Instant> = None;
    let relay_launch_guard = Duration::from_secs(3);

    let mut last_url_at: Option<Instant> = None;
    let mut active_history_id: Option<u64> = None;
    let mut last_outcome: Option<PlaybackOutcome> = None;
    let playback_window = Duration::from_secs(60);
    let mut mute_rechecks: VecDeque<tokio::time::Instant> = VecDeque::new();

    loop {
        let next_recheck = mute_rechecks.front().copied();

        tokio::select! {
            maybe_event = event_rx.recv() => {
                let Some(relay_event) = maybe_event else {
                    break;
                };

                match relay_event {
                    RelayEvent::UrlDetected { event, world_name } => {
                        info!(
                            "Detected URL: {} [source={}:{}]",
                            event.url, event.source_file, event.line_number
                        );
                        last_url_at = Some(Instant::now());
                        last_outcome = None;
                        mute_rechecks.clear();

                        let current_muted = audio.last_applied_mute().unwrap_or(false);
                        let entry_id = state.next_history_id.fetch_add(1, Ordering::SeqCst);
                        active_history_id = Some(entry_id);

                        let entry = HistoryEntry {
                            id: entry_id,
                            url: event.url.clone(),
                            source_file: event.source_file.clone(),
                            line_number: event.line_number,
                            detected_at: current_local_datetime(),
                            playback_status: "loading".to_string(),
                            browser_muted: current_muted,
                            world_name,
                            metadata: quick_metadata_hint(&event.url),
                        };

                        match mode {
                            TabControlMode::LocalRelay => {
                                {
                                    let mut latest = state.latest_event.write().await;
                                    *latest = Some(event.clone());
                                }
                                let _ = state.tx.send(event.clone());

                                let active_clients = state.connected_clients.load(Ordering::SeqCst);
                                let recently_launched = last_relay_launch
                                    .map(|t| t.elapsed() < relay_launch_guard)
                                    .unwrap_or(false);

                                if active_clients == 0 && !recently_launched {
                                    let relay_url =
                                        format!("http://127.0.0.1:{}/", config.local_server_port);
                                    info!("No active relay tab connected; opening {relay_url}");
                                    if let Err(err) =
                                        browser::open_url(&config.browser_command, &relay_url)
                                    {
                                        error!("{err}");
                                    } else {
                                        last_relay_launch = Some(Instant::now());
                                    }
                                }

                                push_history_entry(&state, entry).await;
                                publish_status(&state, "loading", current_muted).await;

                                if state.detailed_log_mode.load(Ordering::SeqCst) {
                                    let st = state.clone();
                                    let target_url = event.url.clone();
                                    tokio::spawn(async move {
                                        enrich_history_metadata(st, entry_id, target_url).await;
                                    });
                                }
                            }
                            TabControlMode::Cdp => {
                                if let Err(err) = cdp.navigate(&event.url).await {
                                    error!("CDP navigation failed: {err}");
                                }
                            }
                            TabControlMode::NewTab => {
                                if let Err(err) =
                                    browser::open_url(&config.browser_command, &event.url)
                                {
                                    error!("{err}");
                                }
                            }
                        }
                    }
                    RelayEvent::PlaybackOutcome(outcome) => {
                        let within_window = last_url_at
                            .map(|t| t.elapsed() <= playback_window)
                            .unwrap_or(false);
                        if !within_window {
                            continue;
                        }

                        match outcome {
                            PlaybackOutcome::Succeeded => {
                                if last_outcome == Some(PlaybackOutcome::Succeeded) {
                                    continue;
                                }
                                last_outcome = Some(PlaybackOutcome::Succeeded);
                                info!("VRChat playback succeeded");

                                let mut muted = false;
                                if config.auto_mute_browser {
                                    match audio.set_muted(true) {
                                        Ok(count) => {
                                            info!("Muted browser audio ({count} session(s))");
                                            muted = true;
                                        }
                                        Err(err) => {
                                            warn!("Failed to mute browser audio: {err}");
                                        }
                                    }
                                    let now = tokio::time::Instant::now();
                                    mute_rechecks.clear();
                                    mute_rechecks.push_back(now + Duration::from_millis(1500));
                                    mute_rechecks.push_back(now + Duration::from_millis(3500));
                                }

                                if mode == TabControlMode::LocalRelay {
                                    publish_status(&state, "playing", muted).await;
                                    if let Some(id) = active_history_id {
                                        update_history_playback_status(&state, id, "playing", muted)
                                            .await;
                                    }
                                }
                            }
                            PlaybackOutcome::Failed => {
                                mute_rechecks.clear();
                                if last_outcome == Some(PlaybackOutcome::Failed) {
                                    continue;
                                }
                                last_outcome = Some(PlaybackOutcome::Failed);
                                info!("VRChat playback failed");

                                if config.auto_mute_browser {
                                    match audio.set_muted(false) {
                                        Ok(count) => {
                                            info!("Unmuted browser audio ({count} session(s))");
                                        }
                                        Err(err) => {
                                            warn!("Failed to unmute browser audio: {err}");
                                        }
                                    }
                                }

                                if mode == TabControlMode::LocalRelay {
                                    publish_status(&state, "failed", false).await;
                                    if let Some(id) = active_history_id {
                                        update_history_playback_status(&state, id, "failed", false)
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ = async {
                if let Some(deadline) = next_recheck {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if next_recheck.is_some() => {
                mute_rechecks.pop_front();
                if config.auto_mute_browser && last_outcome == Some(PlaybackOutcome::Succeeded) {
                    if let Err(err) = audio.set_muted(true) {
                        debug!("Browser mute recheck failed: {err}");
                    }
                }
            }
        }
    }

    if config.auto_mute_browser && audio.last_applied_mute() == Some(true) {
        if let Err(err) = audio.set_muted(false) {
            warn!("Failed to restore browser unmute on shutdown: {err}");
        } else {
            info!("Restored browser audio (unmuted) on shutdown.");
        }
    }
}
