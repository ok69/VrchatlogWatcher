mod app_state;
mod audio_control;
mod autostart;
mod browser;
mod relay_driver;
mod cdp;
mod config;
mod config_service;
mod config_watcher;
mod data_file;
mod event_id;
mod file_identity;
mod history_export;
mod history_stats;
mod history_store;
mod import_checkpoint;
mod json_store;
mod log_cursor;
mod log_watcher;
mod metadata;
mod models;
mod notifications;
mod platform;
mod rejected_events;
mod security;
mod server;
mod time_utils;
mod tray;
mod update_checker;
mod url_filter;
mod url_normalizer;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::app_state::{default_app_state_path, load_app_state, save_app_state};
use crate::audio_control::BrowserAudioController;
use crate::cdp::CdpController;
use crate::config::{default_config_path, Config, TabControlMode};
use crate::config_service::ConfigService;
use crate::history_store::{
    default_history_path, extract_entering_room, load_history_file, parse_vrchat_timestamp,
    save_history_file, trim_history,
};
use crate::import_checkpoint::default_import_checkpoint_path;
use crate::log_cursor::{default_cursor_path, CursorStore};
use crate::log_watcher::{LogEvent, LogWatcher, CATCH_UP_MAX_AGE_SECS};
use crate::metadata::quick_metadata_hint;
use crate::models::{
    AppState, HistoryEntry, PlaybackStatusMessage, RelayEvent, RelayUiMessage,
    UrlDetectedEvent,
};
use crate::notifications::{parse_toast_arg, NotificationKind};
use crate::rejected_events::{
    default_rejected_domains_path, format_unix_local, now_unix, rejection_eligible,
    RejectedEventStore,
};
use crate::server::{enrich_history_metadata, persist_history, persist_rejected, push_history_entry};
use crate::time_utils::now_local_naive_secs;
use crate::tray::{TrayCommand, TrayStatus};
use crate::url_filter::{
    detect_playback_outcome, validate_url, PlaybackOutcome, RejectReason, UrlDebouncer,
    UrlExtractor,
};
use crate::url_normalizer::{is_same_service_host, normalize_url};

struct CliArgs {
    /// Keep the console visible and log to it (default on Windows is tray
    /// residence with the console hidden).
    console: bool,
    /// Open the settings tab in the running instance (or start one).
    open_settings: bool,
    /// Ask the running instance to shut down gracefully.
    quit: bool,
    /// Management-UI tab to open, from a toast click (`toast:<tab>`).
    toast_tab: Option<String>,
    config: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut args = CliArgs {
        console: false,
        open_settings: false,
        quit: false,
        toast_tab: None,
        config: None,
    };
    let mut iter = std::env::args_os().skip(1).peekable();
    // Protocol launches accept exactly one tab URI and no CLI options.
    if iter.peek().map(|a| a.as_os_str()) == Some(std::ffi::OsStr::new("--notification")) {
        iter.next();
        let uri = iter.next().unwrap_or_default();
        let tab = uri.to_str().and_then(parse_toast_arg);
        if tab.is_none() || iter.next().is_some() {
            std::process::exit(2);
        }
        args.toast_tab = tab.map(str::to_owned);
        return args;
    }
    while let Some(arg) = iter.next() {
        if arg == "--console" {
            args.console = true;
        } else if arg == "--open-settings" {
            args.open_settings = true;
        } else if arg == "--quit" {
            args.quit = true;
        } else if arg == "--config" {
            args.config = iter.next().map(PathBuf::from);
        } else if let Some(s) = arg.to_str() {
            if let Some(path) = s.strip_prefix("--config=") {
                args.config = Some(PathBuf::from(path));
            } else if let Some(tab) = parse_toast_arg(s) {
                args.toast_tab = Some(tab.to_string());
            }
        }
    }
    args
}

fn main() {
    // Standalone maintenance must never initialize config or register again.
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("--unregister-notifications"))
    {
        if std::env::args_os().len() != 2 {
            std::process::exit(2);
        }
        if let Err(err) = notifications::toast_windows::unregister() {
            eprintln!("Notification cleanup failed: {err}");
            std::process::exit(1);
        }
        println!("Notification registration removed or already absent.");
        return;
    }
    init_logging();
    // Keep the MTA alive until Tokio has joined all blocking toast tasks.
    #[cfg(windows)]
    let toast_mta = notifications::toast_windows::ToastMta::acquire();
    #[cfg(windows)]
    run(toast_mta.is_some());
    #[cfg(not(windows))]
    run(true);
}

#[tokio::main]
async fn run(notifications_available: bool) {
    let args = parse_args();
    let config_path = args.config.clone().unwrap_or_else(default_config_path);
    let config_existed = config_path.exists();
    // ConfigService: invalid config uses the last good copy or defaults (the error is
    // recorded and visible via GET /api/status) instead of exiting, and an
    // old file is migrated with a .bak kept (DESIGN.md §7.1, §13).
    let config_service = ConfigService::load_or_create(&config_path);
    let snapshot = config_service.snapshot();
    let config = snapshot.config.clone();
    // ConfigService logs which fallback was actually used on error.
    if snapshot.config_error.is_none() {
        if config_existed {
            info!("Loaded configuration from {}", config_path.display());
        } else {
            info!("Generated default config.json at {}", config_path.display());
        }
    }

    let mode = match config.control_mode() {
        Ok(m) => m,
        Err(err) => {
            error!("{err}");
            std::process::exit(1);
        }
    };

    // Single instance (Windows, DESIGN.md §3.1): a second process defers
    // to the running one instead of starting a second server. This check
    // runs before hiding the console so --quit/--open-settings output
    // stays visible.
    let _single_instance = match platform::SingleInstanceGuard::try_acquire() {
        Some(guard) => guard,
        None => {
            handle_existing_instance(&args, &config).await;
            return;
        }
    };

    // --quit with no running instance: nothing to stop.
    if args.quit {
        println!("No running VrchatlogWatcher instance found.");
        return;
    }

    // Normal Windows launch hides the console and lives in the tray;
    // --console keeps the old console workflow.
    if !args.console {
        platform::hide_console_if_needed();
    }

    // Toast registration (Windows): explicit AUMID + Start Menu shortcut
    // so toasts are delivered under the app's identity. Best effort;
    // failures only degrade toasts to log lines.
    if config.notifications.enabled {
        notifications::ensure_toast_registration();
    }

    let Some(log_dir) = config.resolve_log_dir() else {
        error!(
            "Could not resolve VRChat log directory automatically. Please set 'log_dir' in {}.",
            config_path.display()
        );
        std::process::exit(1);
    };

    let history_path = default_history_path(&config_path);
    // Resume cursors (per log source) live next to the other state files.
    let cursor_path = default_cursor_path(&config_path);

    info!(
        "Starting vrchat-url-relay (mode={:?}, log_dir={}, history_file={}, cursor_file={}, cooldown={}s, auto_mute_browser={}, detailed_log_mode={}, catch_up_on_startup={})",
        mode,
        log_dir.display(),
        history_path.display(),
        cursor_path.display(),
        config.cooldown_sec,
        config.auto_mute_browser,
        config.detailed_log_mode,
        config.catch_up_on_startup
    );

    let mut state = AppState::with_detailed_mode(64, config.detailed_log_mode);
    if !notifications_available {
        state.notifier = Arc::new(notifications::Notifier::disabled());
    }
    state.config_service = config_service.clone();
    state.csrf_token = std::sync::Arc::new(security::generate_csrf_token());
    state.history_path = Some(history_path.clone());
    state.log_dir = Some(log_dir.clone());
    state.config_path = Some(config_path.clone());
    *state.allowed_domains.write().await = config.allowed_domains.clone();
    state.cooldown_sec.store(config.cooldown_sec, Ordering::SeqCst);

    // Rejected-domain events (DESIGN.md §5): persisted next to config.json
    // so they survive a restart; expired events are pruned on load.
    let rejected_domains_path = default_rejected_domains_path(&config_path);
    {
        let loaded = RejectedEventStore::load(&rejected_domains_path);
        *state.rejected_store.lock().await = loaded;
    }
    state.rejected_domains_path = Some(rejected_domains_path);
    state.sync_rejected_pending_count().await;
    state.app_state_path = Some(default_app_state_path(&config_path));
    state.import_checkpoint_path = Some(default_import_checkpoint_path(&config_path));
    state.log_cursor_path = Some(cursor_path.clone());

    match load_history_file(&history_path) {
        Ok(mut loaded) => {
            // Favorites survive the cap (§9.1).
            let before = loaded.len();
            trim_history(&mut loaded);
            if loaded.len() != before {
                if let Err(err) = save_history_file(&history_path, &loaded) {
                    warn!("Failed to persist trimmed history {}: {err}", history_path.display());
                }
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

    // Tray (Windows only; a stub on Linux). The tray thread reports menu
    // choices back over `tray_cmd_rx` and receives icon status updates.
    let (tray_status_tx, tray_status_rx) = std::sync::mpsc::channel::<TrayStatus>();
    state.tray_status_tx = Some(tray_status_tx);
    let (tray_cmd_tx, mut tray_cmd_rx) = mpsc::channel::<TrayCommand>(32);
    let _tray_handle = tray::spawn_tray(
        tray_status_rx,
        tray_cmd_tx,
        state.monitoring_active.clone(),
        state.rejected_pending_count.clone(),
    );

    let relay_base_url = if mode == TabControlMode::LocalRelay {
        Some(format!("http://127.0.0.1:{}", config.local_server_port))
    } else {
        None
    };
    let tray_state = state.clone();
    let tray_base_url = relay_base_url.clone();
    let tray_cmd_task = tokio::spawn(async move {
        handle_tray_commands(&mut tray_cmd_rx, &tray_state, tray_base_url).await;
    });

    // Update checker (Stage 4, DESIGN.md §11): background task, 30 s
    // after startup (when enabled) and then every `interval_hours`.
    // Notification only; a failed check never stops log watching.
    let update_state = state.clone();
    let update_check_task = tokio::spawn(async move {
        update_checker::run_update_checker_loop(update_state).await;
    });

    // Observe config changes: keep the server-side live state (allowed
    // domains, cooldown, detailed mode) in sync and refresh the tray icon
    // (a config error turns it red). The watcher/dispatcher subscribe to
    // the same broadcast themselves (Stage 1 hot reload).
    {
        let mut config_rx = config_service.subscribe();
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                match config_rx.recv().await {
                    Ok(generation) => {
                        info!("Configuration updated (generation {generation})");
                        let snap = state.config_service.snapshot();
                        server::apply_config_snapshot(&state, &snap).await;
                        server::push_tray_status(&state).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    // External-edit hot reload: poll config.json for changes (DESIGN.md §7.2).
    {
        let svc = config_service.clone();
        let path = config_path.clone();
        let shutdown = state.shutdown_rx.clone();
        tokio::spawn(async move {
            config_watcher::run_config_watcher(
                svc,
                path,
                Duration::from_secs(1),
                Duration::from_millis(500),
                shutdown,
            )
            .await;
        });
    }

    // The dispatcher event queue is created before the server so the
    // allow API's `AppState` copy already carries the sender: the allow
    // handler reprocesses just-allowed URLs through this queue.
    let (event_tx, event_rx) = mpsc::channel::<RelayEvent>(128);
    state.event_tx = Some(event_tx.clone());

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

        let bound_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(config.local_server_port);
        let router = server::build_router(state.clone(), bound_port);
        let mut server_shutdown = state.shutdown_rx.clone();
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

    // First launch: open the management UI once to introduce the settings
    // (DESIGN.md §4). Only when the local server exists to serve it.
    if mode == TabControlMode::LocalRelay {
        maybe_open_first_launch_ui(&config, &config_path, &relay_base_url);
    }
    if args.open_settings {
        open_relay_page(&state, &relay_base_url, Some("settings"));
    }
    // Toast click (`toast:<tab>`): open the management UI at that tab.
    if let Some(tab) = &args.toast_tab {
        open_relay_page(&state, &relay_base_url, Some(tab));
    }

    // A config problem at startup is a monitoring error (§6): notify once
    // so the user notices even if the tray icon's warning is missed.
    if let Some(err) = &snapshot.config_error {
        let state = state.clone();
        let err = err.clone();
        tokio::spawn(async move {
            let settings = state.config_service.snapshot().config.notifications.clone();
            state
                .notifier
                .notify(
                    &settings,
                    NotificationKind::MonitoringError,
                    "config",
                    "設定ファイルに問題があります",
                    &err,
                )
                .await;
        });
    }

    let watcher_config_service = config_service.clone();
    let watcher_monitoring = state.monitoring_active.clone();
    let watcher_shutdown = state.shutdown_rx.clone();
    let watcher_handle = tokio::task::spawn_blocking(move || {
        run_log_watcher_loop(
            log_dir,
            Some(cursor_path),
            watcher_config_service,
            watcher_monitoring,
            event_tx,
            watcher_shutdown,
            #[cfg(test)]
            None,
        );
    });

    let dispatch_handle = tokio::spawn(run_dispatcher(
        config_service.clone(),
        state.clone(),
        event_rx,
    ));

    // Shutdown comes from Ctrl+C, the tray menu, or POST /api/shutdown.
    {
        let mut shutdown_rx = state.shutdown_rx.clone();
        tokio::select! {
            _ = async {
                match tokio::signal::ctrl_c().await {
                    Ok(()) => {}
                    Err(err) => {
                        warn!("Failed to listen for Ctrl+C: {err}");
                        std::future::pending::<()>().await;
                    }
                }
            } => {
                info!("Shutdown signal received (Ctrl+C), stopping...");
            }
            _ = async {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                info!("Shutdown requested, stopping...");
            }
        }
    }
    let _ = state.shutdown_tx.send(true);
    tray::request_tray_exit();
    tray_cmd_task.abort();
    update_check_task.abort();

    let _ = watcher_handle.await;
    let _ = dispatch_handle.await;
    if let Some(handle) = server_handle {
        let _ = handle.await;
    }

    info!("Shutdown complete.");
}

/// Handles a second process (Windows single-instance, DESIGN.md §3.1):
/// `--quit` asks the running server to shut down; otherwise the running
/// instance's management UI is opened and this process exits.
async fn handle_existing_instance(args: &CliArgs, config: &Config) {
    let base = format!("http://127.0.0.1:{}", config.local_server_port);
    if args.quit {
        match request_running_shutdown(&base).await {
            Ok(()) => println!("Shutdown requested from the running instance."),
            Err(err) => {
                eprintln!("Could not ask the running instance to quit: {err}");
                std::process::exit(1);
            }
        }
        return;
    }
    let url = if args.open_settings {
        format!("{base}/?tab=settings")
    } else if let Some(tab) = &args.toast_tab {
        // Toast click: the running instance opens the matching tab (§6).
        format!("{base}/?tab={tab}")
    } else {
        format!("{base}/")
    };
    match browser::open_url(&config.browser_command, &url) {
        Ok(()) => println!("Opened {url} (an instance is already running)."),
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}

/// Fetches the CSRF token from the running server's relay page and posts
/// `POST /api/shutdown` (coordinator decision: no named pipe; the local
/// HTTP server is the IPC channel).
async fn request_running_shutdown(base: &str) -> Result<(), String> {
    let client = reqwest::Client::new();
    let html = client
        .get(format!("{base}/"))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let marker = "name=\"csrf-token\" content=\"";
    let start = html
        .find(marker)
        .ok_or_else(|| "CSRF token not found on the relay page".to_string())?
        + marker.len();
    let end = html[start..]
        .find('"')
        .ok_or_else(|| "Malformed CSRF token on the relay page".to_string())?
        + start;
    let token = &html[start..end];
    let resp = client
        .post(format!("{base}/api/shutdown"))
        .header("X-CSRF-Token", token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("server replied {}", resp.status()))
    }
}

/// First-launch guidance (DESIGN.md §4): open the settings tab once and
/// record it in `app_state.json` so it never repeats.
fn maybe_open_first_launch_ui(
    config: &Config,
    config_path: &std::path::Path,
    relay_base_url: &Option<String>,
) {
    if !config.ui.open_on_first_launch {
        return;
    }
    let app_state_path = default_app_state_path(config_path);
    let mut app_state = load_app_state(&app_state_path);
    if app_state.first_launch_shown {
        return;
    }
    if let Some(base) = relay_base_url {
        let url = format!("{base}/?tab=settings");
        match browser::open_url(&config.browser_command, &url) {
            Ok(()) => info!("Opened first-launch guidance ({url})"),
            Err(err) => warn!("Could not open first-launch guidance: {err}"),
        }
    }
    app_state.first_launch_shown = true;
    if let Err(err) = save_app_state(&app_state_path, &app_state) {
        warn!("Could not save app state {}: {err}", app_state_path.display());
    }
}

/// Opens the relay page (optionally at one management-UI tab) in the
/// default browser. No-op with a warning when the local server is not
/// running (cdp / new_tab modes).
fn open_relay_page(state: &AppState, base: &Option<String>, tab: Option<&str>) {
    let Some(base) = base else {
        warn!("Local relay server is not running in this mode; cannot open management UI");
        return;
    };
    let url = match tab {
        Some(tab) => format!("{base}/?tab={tab}"),
        None => format!("{base}/"),
    };
    let browser_command = state
        .config_service
        .snapshot()
        .config
        .browser_command
        .clone();
    if let Err(err) = browser::open_url(&browser_command, &url) {
        warn!("Failed to open {url}: {err}");
    }
}

async fn handle_tray_commands(
    rx: &mut mpsc::Receiver<TrayCommand>,
    state: &AppState,
    relay_base_url: Option<String>,
) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            TrayCommand::OpenRelay => open_relay_page(state, &relay_base_url, None),
            TrayCommand::OpenSettings => {
                open_relay_page(state, &relay_base_url, Some("settings"))
            }
            TrayCommand::OpenRejected => {
                open_relay_page(state, &relay_base_url, Some("rejected"))
            }
            TrayCommand::OpenInfo => {
                open_relay_page(state, &relay_base_url, Some("info"))
            }
            TrayCommand::CheckUpdate => {
                // Stage 4: run a manual check, then show the result in
                // the info tab. The check runs on its own task so a slow
                // network never blocks other tray commands; a manual
                // check never re-sends the toast (the UI shows the state).
                let st = state.clone();
                let url = relay_base_url.clone();
                tokio::spawn(async move {
                    update_checker::run_update_check(&st, true).await;
                    open_relay_page(&st, &url, Some("info"));
                });
            }
            TrayCommand::ToggleMonitoring => {
                let paused = state.monitoring_active.load(Ordering::SeqCst);
                state.monitoring_active.store(!paused, Ordering::SeqCst);
                if !paused { state.relay_drivers.lock().unwrap().pending = None; }
                let _ = state.ui_tx.send(state.status_changed_message());
                server::push_tray_status(state).await;
                info!(
                    "Monitoring {} from tray",
                    if paused { "resumed" } else { "paused" }
                );
            }
            TrayCommand::Quit => {
                info!("Quit requested from tray");
                let _ = state.shutdown_tx.send(true);
            }
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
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

/// Applies a fresh config snapshot to the watcher loop's live state
/// (DESIGN.md §7.2). Immediate items (allowed_domains, cooldown) take
/// effect at once; re-initialisation items (log_dir, poll/file-check
/// intervals) rebuild or retime the loop.
fn apply_watcher_config(
    current: &mut Config,
    new_config: &Config,
    watcher: &mut LogWatcher,
    debouncer: &mut UrlDebouncer,
    poll_interval: &mut Duration,
    file_check_interval: &mut Duration,
    current_log_dir: &mut PathBuf,
) {
    if new_config.cooldown_sec != current.cooldown_sec {
        debouncer.set_cooldown(Duration::from_secs(new_config.cooldown_sec));
    }
    if new_config.poll_interval_ms != current.poll_interval_ms {
        *poll_interval = Duration::from_millis(new_config.poll_interval_ms.max(10));
    }
    if new_config.file_check_interval_sec != current.file_check_interval_sec {
        *file_check_interval =
            Duration::from_secs(new_config.file_check_interval_sec.max(1));
    }
    if new_config.catch_up_on_startup != current.catch_up_on_startup {
        watcher.set_catch_up_enabled(new_config.catch_up_on_startup);
    }
    if let Some(new_dir) = new_config.resolve_log_dir() {
        if new_dir != *current_log_dir {
            info!(
                "log_dir changed ({} -> {}); re-opening the log watcher",
                current_log_dir.display(),
                new_dir.display()
            );
            // Keep the cursor table: switching directories must not lose
            // the committed offsets of already-watched sources.
            watcher.set_log_dir(new_dir.clone());
            watcher.initialize();
            *current_log_dir = new_dir;
        }
    }
    *current = new_config.clone();
}

fn run_log_watcher_loop(
    initial_log_dir: PathBuf,
    cursor_path: Option<PathBuf>,
    config_service: ConfigService,
    monitoring_active: Arc<std::sync::atomic::AtomicBool>,
    event_tx: mpsc::Sender<RelayEvent>,
    shutdown_rx: watch::Receiver<bool>,
    #[cfg(test)] ready: Option<std::sync::mpsc::Sender<()>>,
) {
    let mut config = config_service.snapshot().config.clone();
    let mut config_rx = config_service.subscribe();
    let mut current_log_dir = initial_log_dir.clone();
    let mut poll_interval = Duration::from_millis(config.poll_interval_ms.max(10));
    let mut file_check_interval = Duration::from_secs(config.file_check_interval_sec.max(1));

    // Resume from the committed offsets of the previous run instead of
    // seeking to the end of the newest log (catch-up at startup).
    let cursors = match cursor_path.as_deref() {
        Some(path) => CursorStore::load(path),
        None => CursorStore::default(),
    };
    let mut watcher = LogWatcher::with_cursor_store(
        initial_log_dir,
        cursors,
        cursor_path,
        config.catch_up_on_startup,
    );
    watcher.initialize();
    #[cfg(test)]
    if let Some(ready) = ready {
        let _ = ready.send(());
    }

    let extractor = UrlExtractor::new();
    let mut debouncer = UrlDebouncer::new(Duration::from_secs(config.cooldown_sec));
    let mut current_world: Option<String> = None;
    let mut last_file_check = Instant::now();
    let mut resolution = PlaybackTracker::default();
    let mut pending = Vec::new();
    let mut waiting_since = None;
    let mut pause_logged = false;

    while !*shutdown_rx.borrow() {
        // Pick up config changes without blocking the loop.
        loop {
            match config_rx.try_recv() {
                Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    let new_config = config_service.snapshot().config.clone();
                    if config.log_dir != new_config.log_dir {
                        pending.clear();
                        waiting_since = None;
                        if resolution.active.is_some() { let _ = event_tx.blocking_send(RelayEvent::InvalidatePlayback); }
                        resolution = Default::default();
                    }
                    apply_watcher_config(
                        &mut config,
                        &new_config,
                        &mut watcher,
                        &mut debouncer,
                        &mut poll_interval,
                        &mut file_check_interval,
                        &mut current_log_dir,
                    );
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            }
        }

        // Pause suspends URL detection only: offsets keep advancing so a
        // resume sees only fresh lines.
        let paused = !monitoring_active.load(Ordering::SeqCst);
        if paused && !pause_logged {
            info!("Monitoring paused; URL detection suspended");
            pause_logged = true;
        } else if !paused {
            pause_logged = false;
        }

        if last_file_check.elapsed() >= file_check_interval {
            pending.extend(watcher.check_for_newer_file());
            last_file_check = Instant::now();
        }
        pending.extend(watcher.poll_events());
        if paused {
            pending.clear();
            waiting_since = None;
            resolution = Default::default();
        } else {
            // The two following headers can be confirmed on a later poll.
            // Keep only the incomplete suffix; unmatched requests fall back.
            let mut ready = pending.len();
            if let Some(index) = pending.iter().enumerate().rev().take(2)
                .find(|(_, e)| e.lines.first().is_some_and(|l| crate::url_filter::playlist_request(&l.content)))
                .map(|(i, _)| i)
            {
                if waiting_since.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(1) {
                    ready = index;
                }
            }
            if ready == pending.len() {
                waiting_since = None;
            }
            process_events(
                &pending[..ready],
                &extractor,
                &mut resolution,
                &config.allowed_domains,
                &mut debouncer,
                &mut current_world,
                &event_tx,
            );
            pending.drain(..ready);
        }

        std::thread::sleep(poll_interval);
    }
}

/// A playlist match cannot span a rotation, a gap, or a catch-up boundary.
fn track_after(events: &[LogEvent], index: usize) -> Option<String> {
    let request = events.get(index)?;
    let line = request.lines.first()?;
    if !crate::url_filter::playlist_request(&line.content) {
        return None;
    }
    let pair = events.get(index + 1..index + 3)?;
    for (i, next) in pair.iter().enumerate() {
        if next.source_file != request.source_file || next.generation != request.generation
            || next.catch_up != request.catch_up || next.first_line_number() != line.line_number + i + 1
        {
            return None;
        }
    }
    crate::url_filter::playlist_track(
        &line.content, &pair[0].lines.first()?.content, &pair[1].lines.first()?.content,
    )
}

const PLAYBACK_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct PlaybackTracker {
    resolution: crate::url_filter::Resolution,
    active: Option<Attempt>,
    previous: Option<(Instant, i64)>,
    recent: VecDeque<(Instant, String)>,
}

struct Attempt {
    event: UrlDetectedEvent,
    generation: u64,
    started: Instant,
    timestamp: i64,
    terminal: bool,
}

impl PlaybackTracker {
    fn invalidate(&mut self) {
        if let Some(old) = self.active.take() {
            self.previous = Some((old.started, old.timestamp));
            self.recent.retain(|(at, _)| at.elapsed() <= PLAYBACK_WINDOW);
            self.recent.push_back((old.started, old.event.url));
        }
    }

    fn observe(&mut self, source: &str, generation: u64, number: usize, timestamp: i64,
               line: &str) -> Option<RelayEvent> {
        let outcome = detect_playback_outcome(line)?;
        let a = self.active.as_mut()?;
        if a.terminal || a.event.source_file != source || a.generation != generation
            || number <= a.event.line_number || a.started.elapsed() > PLAYBACK_WINDOW
            || !(0..=60).contains(&(timestamp - a.timestamp))
        {
            return None;
        }
        // Never guess which player failed when attempts overlap. A URL in
        // the diagnostic is evidence only, never a navigation destination.
        let mut tagged = false;
        for word in line.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')')) {
            if word.contains("://") {
                if word.trim_end_matches([',', '.']) != a.event.url {
                    return None;
                }
                tagged = true;
            }
        }
        let ambiguous = if tagged {
            self.recent.iter().any(|(at, url)| at.elapsed() <= PLAYBACK_WINDOW && *url == a.event.url)
        } else {
            self.previous.is_some_and(|(at, ts)| at.elapsed() <= PLAYBACK_WINDOW && timestamp - ts <= 60)
        };
        if ambiguous {
            return Some(RelayEvent::PlaybackUncertain(a.event.event_id.clone()?));
        }
        a.terminal = true;
        Some(RelayEvent::PlaybackOutcome(outcome, a.event.event_id.clone()?))
    }
}

/// Handles confirmed log events. Events are the unit of log semantics: a
/// header plus its continuation lines, so a URL, a world change, and a
/// playback outcome that belong together stay together.
fn process_events(
    events: &[LogEvent],
    extractor: &UrlExtractor,
    tracker: &mut PlaybackTracker,
    allowed_domains: &[String],
    debouncer: &mut UrlDebouncer,
    current_world: &mut Option<String>,
    event_tx: &mpsc::Sender<RelayEvent>,
) {
    // One clock reading per batch: catch-up age checks compare the event's
    // own log timestamp against local wall-clock time.
    let now_naive = now_local_naive_secs();
    'events: for (index, event) in events.iter().enumerate() {
        if tracker.active.as_ref().is_some_and(|a|
            a.generation != event.generation || a.event.source_file != event.source_file)
        {
            *tracker = Default::default();
            if event_tx.blocking_send(RelayEvent::InvalidatePlayback).is_err() { break 'events; }
        }
        let header_ts = event
            .lines
            .first()
            .and_then(|line| parse_vrchat_timestamp(&line.content));

        // Catch-up data may go into history only. Events older than the
        // five-minute window are not reprocessed at all (the same window
        // used when a rejected domain is reprocessed).
        if event.catch_up {
            tracker.invalidate();
            if let Some((_, ts_secs)) = header_ts {
                if crate::time_utils::age_secs_from_naive(ts_secs, now_naive)
                    > CATCH_UP_MAX_AGE_SECS
                {
                    debug!(
                        "Skipping catch-up event older than {}s ({}:{})",
                        CATCH_UP_MAX_AGE_SECS,
                        event.source_file,
                        event.first_line_number()
                    );
                    continue;
                }
            }
        }

        for line in &event.lines {
            let parsed_ts = parse_vrchat_timestamp(&line.content);

            if let Some(room) = extract_entering_room(&line.content) {
                if tracker.active.is_some() && event_tx.blocking_send(RelayEvent::InvalidatePlayback).is_err() { break 'events; }
                *tracker = Default::default();
                *current_world = Some(room);
            }

            if let Some(mut raw_url) = tracker.resolution.input(
                extractor, &line.source_file, event.generation, line.line_number, &line.content,
            ) {
                if line.line_number == event.first_line_number() {
                    raw_url = track_after(events, index).unwrap_or(raw_url);
                }
                let timestamp = parsed_ts.as_ref().or(header_ts.as_ref()).map(|t| t.1);
                match validate_url(&raw_url, allowed_domains) {
                    Ok(valid_url) => {
                        let norm = normalize_url(&valid_url);
                        // Re-validate the canonical URL (§8): normalization
                        // must not smuggle in a host outside the allow-list.
                        // A same-service host alias (youtu.be ->
                        // www.youtube.com) is trusted because the mapping is
                        // hardcoded in the normalizer.
                        let canonical_ok =
                            match validate_url(&norm.canonical_url, allowed_domains) {
                                Ok(_) => true,
                                Err(RejectReason::DomainNotAllowed(_)) => {
                                    let canon_host = url::Url::parse(&norm.canonical_url)
                                        .ok()
                                        .and_then(|u| u.host_str().map(str::to_string));
                                    let orig_host = url::Url::parse(&valid_url)
                                        .ok()
                                        .and_then(|u| u.host_str().map(str::to_string));
                                    matches!((canon_host, orig_host), (Some(c), Some(o)) if is_same_service_host(&o, &c))
                                }
                                Err(_) => false,
                            };
                        if !canonical_ok {
                            warn!(
                                "Rejected URL '{raw_url}' from {}:{} (normalized form is outside allowed_domains)",
                                line.source_file, line.line_number
                            );
                            continue;
                        }

                        let started = Instant::now();
                        let same_source_key = tracker.active.as_ref().filter(|a|
                            a.generation == event.generation && a.event.source_file == line.source_file
                            && normalize_url(&a.event.url).content_key == norm.content_key);
                        if same_source_key.is_some_and(|a| !a.terminal && a.started.elapsed() <= PLAYBACK_WINDOW) {
                            continue;
                        }
                        let record_history = debouncer.check_and_record(&norm.content_key, started);
                        if event.catch_up && !record_history {
                            continue;
                        }
                        if !record_history && same_source_key.is_some()
                            && !line.content.contains("Attempting to resolve URL")
                        {
                            continue; // A lone duplicate after terminal is not proof of a retry.
                        }

                        let detected = UrlDetectedEvent {
                            url: valid_url,
                            source_file: line.source_file.clone(),
                            line_number: line.line_number,
                            log_timestamp: parsed_ts.as_ref().map(|(label, _)| label.clone()),
                            event_id: Some(crate::event_id::content_id(
                                event.generation,
                                line.start_offset,
                                line.end_offset,
                                &line.raw_hash,
                            )),
                            catch_up: event.catch_up,
                        };
                        tracker.invalidate();
                        if let Some(timestamp) = timestamp.filter(|_| !event.catch_up) {
                            tracker.active = Some(Attempt {
                                event: detected.clone(),
                                generation: event.generation,
                                started,
                                timestamp,
                                terminal: false,
                            });
                        }
                        if event_tx
                            .blocking_send(RelayEvent::UrlDetected {
                                event: detected,
                                world_name: current_world.clone(),
                                record_history, started,
                            })
                            .is_err()
                        {
                            break 'events;
                        }
                        continue;
                    }
                    Err(reason) => {
                        if tracker.active.is_some() {
                            tracker.invalidate();
                            if event_tx.blocking_send(RelayEvent::InvalidatePlayback).is_err() { break 'events; }
                        }
                        // A domain rejection is kept as a rejected-domain
                        // event (§5.1) when it is eligible for one-click
                        // allow; other rejections stay a log warning only.
                        if event.catch_up {
                            // Stale rejections are not worth a toast or an
                            // entry in the rejected-domains tab.
                            debug!(
                                "Skipping rejected URL from catch-up data ({}:{})",
                                line.source_file, line.line_number
                            );
                            continue;
                        }
                        if let RejectReason::DomainNotAllowed(host) = &reason {
                            if rejection_eligible(&raw_url).as_deref() == Some(host.as_str()) {
                                if event_tx
                                    .blocking_send(RelayEvent::RejectedUrl {
                                        url: raw_url.clone(),
                                        host: host.clone(),
                                        world_name: current_world.clone(),
                                    })
                                    .is_err()
                                {
                                    break 'events;
                                }
                                continue;
                            }
                        }
                        warn!(
                            "Rejected URL '{raw_url}' from {}:{} ({reason})",
                            line.source_file, line.line_number
                        );
                    }
                }
            }

            // Catch-up must never fire auto-mute or a status change.
            if event.catch_up {
                continue;
            }
            let Some((_, ts)) = parsed_ts.as_ref().or(header_ts.as_ref()) else { continue };
            if let Some(result) = tracker.observe(
                &line.source_file, event.generation, line.line_number, *ts, &line.content,
            ) {
                if event_tx
                    .blocking_send(result)
                    .is_err()
                {
                    break 'events;
                }
            }
        }
    }
}

async fn publish_status(state: &AppState, status: &str, browser_muted: bool, audio: &str) {
    let msg = PlaybackStatusMessage {
        kind: "playback_status".to_string(),
        status: status.to_string(),
        browser_muted,
    };
    *state.latest_status.write().await = Some(msg.clone());
    let _ = state.status_tx.send(msg.clone());
    let current = state.latest_event.read().await.clone();
    if let Some(snapshot) = state.relay_drivers.lock().unwrap().display(current, msg, audio) {
        let _ = state.ui_tx.send(snapshot);
    }
    server::push_tray_status(state).await;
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

/// Applies a fresh config snapshot to the dispatcher's live state
/// (DESIGN.md §7.2): browser_command / cdp_endpoint / tab_control_mode
/// take effect from the next dispatch; the audio controller keeps its
/// last-applied mute so a shutdown restore still works after a change.
fn apply_dispatcher_config(
    live: &mut Config,
    new_config: &Config,
    mode: &mut TabControlMode,
    cdp: &mut CdpController,
    audio: &mut BrowserAudioController,
) {
    if new_config.browser_command != live.browser_command {
        audio.update_browser_command(&new_config.browser_command);
    }
    if new_config.cdp_endpoint != live.cdp_endpoint {
        cdp.set_endpoint(new_config.cdp_endpoint.clone());
    }
    if let Ok(m) = new_config.control_mode() {
        *mode = m;
    }
    *live = new_config.clone();
}

async fn run_dispatcher(
    config_service: ConfigService,
    state: AppState,
    mut event_rx: mpsc::Receiver<RelayEvent>,
) {
    let mut live_config = config_service.snapshot().config.clone();
    let mut config_rx = config_service.subscribe();
    let mut mode = live_config
        .control_mode()
        .unwrap_or(TabControlMode::LocalRelay);
    let mut cdp = CdpController::new(live_config.cdp_endpoint.clone());
    let mut audio = BrowserAudioController::new(&live_config.browser_command);
    if live_config.auto_mute_browser {
        info!(
            "Browser auto-mute enabled (target processes: {:?})",
            audio.target_process_names()
        );
    }

    let mut last_url_at: Option<Instant> = None;
    let mut active_history_id: Option<u64> = None;
    let mut last_outcome: Option<PlaybackOutcome> = None;
    let mut relay_cooldown = relay_driver::RelayCooldown::default();
    let mut previous_target = None;
    let mut consecutive = false;
    let mut mute_rechecks: VecDeque<tokio::time::Instant> = VecDeque::new();

    // Shutdown signal (Ctrl+C, tray quit, POST /api/shutdown). The
    // dispatcher must watch it explicitly: the event channel can never
    // close on its own because AppState holds a sender clone
    // (state.event_tx), so without this branch the dispatcher waited on
    // event_rx.recv() forever and the process never exited after tray
    // quit — leaving the browser muted as well.
    let mut shutdown_rx = state.shutdown_rx.clone();

    loop {
        let next_recheck = mute_rechecks.front().copied();

        tokio::select! {
            _ = async {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                info!("Dispatcher shutting down.");
                break;
            }
            config_result = config_rx.recv() => {
                match config_result {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        let new_config = config_service.snapshot().config.clone();
                        // Register on enable, but keep existing notification links on disable.
                        if new_config.notifications.enabled && !live_config.notifications.enabled {
                            notifications::ensure_toast_registration();
                        }
                        if (live_config.auto_mute_browser && !new_config.auto_mute_browser)
                            || live_config.browser_command != new_config.browser_command
                        {
                            mute_rechecks.clear();
                            match audio.set_muted(false) {
                                Ok(report) => info!("Browser restore on config change: {report:?}"),
                                Err(err) => warn!("Could not restore browser audio: {err}"),
                            }
                        }
                        apply_dispatcher_config(
                            &mut live_config,
                            &new_config,
                            &mut mode,
                            &mut cdp,
                            &mut audio,
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            maybe_event = event_rx.recv() => {
                let Some(relay_event) = maybe_event else {
                    break;
                };

                match relay_event {
                    RelayEvent::UrlDetected { event, world_name, record_history, started } => {
                        info!(
                            "Detected URL: {} [source={}:{}]",
                            event.url, event.source_file, event.line_number
                        );
                        if event.catch_up {
                            // Resume catch-up: the URL was written while the
                            // tool was not watching. Record it for history
                            // only — no browser tab, no toast, no mute.
                            let norm = normalize_url(&event.url);
                            let entry_id =
                                state.next_history_id.fetch_add(1, Ordering::SeqCst);
                            let mut entry = HistoryEntry::new(
                                entry_id,
                                event.url.clone(),
                                event.source_file.clone(),
                                event.line_number,
                                event
                                    .log_timestamp
                                    .clone()
                                    .unwrap_or_else(current_local_datetime),
                                "unknown".to_string(),
                                false,
                                world_name,
                                quick_metadata_hint(&norm.canonical_url),
                            );
                            entry.event_id = event.event_id.clone().unwrap_or_default();
                            info!(
                                "Catch-up: {} recorded in history only ({}:{})",
                                event.url, event.source_file, event.line_number
                            );
                            push_history_entry(&state, entry).await;
                            continue;
                        }
                        // Video-changed toast (§6): off by default; the
                        // notifier itself gates on the settings, and the
                        // send is async so the dispatch never blocks.
                        {
                            let settings = live_config.notifications.clone();
                            state
                                .notifier
                                .notify(
                                    &settings,
                                    NotificationKind::VideoChanged,
                                    &event.url,
                                    "動画が切り替わりました",
                                    &event.url,
                                )
                                .await;
                        }
                        last_url_at = Some(started);
                        let key = normalize_url(&event.url).content_key;
                        consecutive = previous_target.as_ref() == Some(&key);
                        previous_target = Some(key);
                        last_outcome = None;
                        mute_rechecks.clear();

                        let current_muted = audio.last_applied_mute().unwrap_or(false);
                        let entry_id = state.next_history_id.fetch_add(1, Ordering::SeqCst);
                        active_history_id = record_history.then_some(entry_id);

                        // The browser opens the original URL (event.url);
                        // the canonical URL is used for metadata and
                        // history display only (§8, coordinator decision).
                        let norm = normalize_url(&event.url);
                        let mut entry = HistoryEntry::new(
                            entry_id,
                            event.url.clone(),
                            event.source_file.clone(),
                            event.line_number,
                            current_local_datetime(),
                            "loading".to_string(),
                            current_muted,
                            world_name,
                            quick_metadata_hint(&norm.canonical_url),
                        );
                        entry.event_id = event.event_id.clone().unwrap_or_default();
                        // Metadata is fetched for the canonical URL so the
                        // same video always gets the same result (§8).
                        // Computed before `entry` is moved into history.
                        let enrich_url = entry.metadata_url().to_string();

                        state.relay_drivers.lock().unwrap().pending = None;
                        *state.latest_event.write().await = Some(event.clone());
                        if mode == TabControlMode::LocalRelay {
                            let _ = state.tx.send(event);
                            if record_history { push_history_entry(&state, entry).await; }
                            publish_status(&state, "loading", current_muted, "").await;
                            if record_history && live_config.detailed_log_mode {
                                let st = state.clone();
                                let target_url = enrich_url.clone();
                                tokio::spawn(async move {
                                    enrich_history_metadata(st, entry_id, target_url).await;
                                });
                            }
                        }
                    }
                    RelayEvent::InvalidatePlayback => {
                        state.relay_drivers.lock().unwrap().pending = None;
                        last_url_at = None;
                        last_outcome = None;
                        active_history_id = None;
                        previous_target = None;
                        mute_rechecks.clear();
                    }
                    RelayEvent::RejectedUrl {
                        url,
                        host,
                        world_name,
                    } => {
                        state.relay_drivers.lock().unwrap().pending = None;
                        // Record the rejection (§5.1): aggregate per host,
                        // persist, push the WS events, and toast unless the
                        // host is on the suppression list.
                        let now = now_unix();
                        let outcome = {
                            let mut store = state.rejected_store.lock().await;
                            store.record(&url, world_name, now, format_unix_local(now))
                        };
                        if let Some(outcome) = outcome {
                            state.sync_rejected_pending_count().await;
                            persist_rejected(&state).await;
                            let pending_count =
                                state.rejected_pending_count.load(Ordering::SeqCst);
                            let _ = state.ui_tx.send(RelayUiMessage::RejectedDomain {
                                event: outcome.event.clone(),
                                pending_count,
                            });
                            server::broadcast_status_changed(&state).await;
                            if outcome.is_new {
                                info!(
                                    "New rejected domain {host} (pending={pending_count})"
                                );
                            } else {
                                info!(
                                    "Rejected URL from {host} ({} detection(s), pending={pending_count})",
                                    outcome.event.count
                                );
                            }
                            if !outcome.suppressed {
                                let settings = live_config.notifications.clone();
                                let title = format!("拒否ドメインを検出: {host}");
                                let body = format!(
                                    "{host} の動画 URL を検出しました（{}件）",
                                    outcome.event.count
                                );
                                state
                                    .notifier
                                    .notify(
                                        &settings,
                                        NotificationKind::RejectedDomain,
                                        &host,
                                        &title,
                                        &body,
                                    )
                                    .await;
                            }
                        }
                    }
                    RelayEvent::PlaybackUncertain(id) => {
                        let latest = state.latest_event.read().await;
                        if last_outcome.is_none() && latest.as_ref().and_then(|e| e.event_id.as_ref()) == Some(&id) {
                            if let Some(snapshot) = state.relay_drivers.lock().unwrap().set_result(id, "ambiguous") {
                                let _ = state.ui_tx.send(snapshot);
                            }
                        }
                    }
                    RelayEvent::PlaybackOutcome(outcome, attempt_id) => {
                        let Some(started) = last_url_at else { continue };
                        if started.elapsed() > PLAYBACK_WINDOW || last_outcome.is_some()
                            || !state.monitoring_active.load(Ordering::SeqCst)
                        {
                            continue;
                        }
                        let Some(event) = state.latest_event.read().await.clone() else { continue };
                        if event.event_id.as_ref() != Some(&attempt_id)
                            || validate_url(&event.url, &live_config.allowed_domains).is_err()
                        {
                            continue;
                        }

                        match outcome {
                            PlaybackOutcome::Succeeded => {
                                last_outcome = Some(PlaybackOutcome::Succeeded);
                                info!("VRChat playback succeeded");

                                let mut muted = false;
                                let mut audio_state = "off";
                                if live_config.auto_mute_browser {
                                    match audio.set_muted(true) {
                                        Ok(report) => {
                                            info!("Browser mute scan: {report:?}");
                                            (muted, audio_state) = report.mute_status();
                                        }
                                        Err(err) => {
                                            audio_state = "unknown";
                                            warn!("Failed to mute browser audio: {err}");
                                        }
                                    }
                                    let now = tokio::time::Instant::now();
                                    mute_rechecks.clear();
                                    mute_rechecks.push_back(now + Duration::from_millis(1500));
                                    mute_rechecks.push_back(now + Duration::from_millis(3500));
                                }

                                if mode == TabControlMode::LocalRelay {
                                    publish_status(&state, "playing", muted, audio_state).await;
                                    if let Some(id) = active_history_id {
                                        update_history_playback_status(&state, id, "playing", muted)
                                            .await;
                                    }
                                }
                            }
                            PlaybackOutcome::Failed => {
                                mute_rechecks.clear();
                                last_outcome = Some(PlaybackOutcome::Failed);
                                info!("VRChat playback failed");

                                // Playback-failed toast (§6), deduped per URL.
                                {
                                    let failed_url = {
                                        let latest = state.latest_event.read().await;
                                        latest
                                            .as_ref()
                                            .map(|e| e.url.clone())
                                            .unwrap_or_default()
                                    };
                                    let target = if failed_url.is_empty() {
                                        "playback".to_string()
                                    } else {
                                        failed_url.clone()
                                    };
                                    let body = if failed_url.is_empty() {
                                        "動画の再生に失敗しました".to_string()
                                    } else {
                                        failed_url
                                    };
                                    let settings = live_config.notifications.clone();
                                    state
                                        .notifier
                                        .notify(
                                            &settings,
                                            NotificationKind::PlaybackFailed,
                                            &target,
                                            "再生に失敗しました",
                                            &body,
                                        )
                                        .await;
                                }

                                if live_config.auto_mute_browser {
                                    match audio.set_muted(false) {
                                        Ok(report) => {
                                            info!("Browser restore scan: {report:?}");
                                            if report.failed > 0 {
                                                warn!("Browser audio restore not confirmed for every matched session");
                                            }
                                        }
                                        Err(err) => {
                                            warn!("Failed to unmute browser audio: {err}");
                                        }
                                    }
                                }

                                if mode == TabControlMode::LocalRelay {
                                    publish_status(&state, "failed", false, "").await;
                                    if let Some(id) = active_history_id {
                                        update_history_playback_status(&state, id, "failed", false)
                                            .await;
                                    }
                                }
                            }
                        }

                        // A correlated terminal result requests at most one navigation.
                        let key = normalize_url(&event.url).content_key;
                        if (outcome == PlaybackOutcome::Failed || live_config.open_on_success)
                            && (mode == TabControlMode::LocalRelay || relay_cooldown.allows(&key, started, consecutive, Duration::from_secs(live_config.cooldown_sec)))
                        {
                            // At most one request per resolved attempt. The clock
                            // is the detection/start time, not the later failure time.
                            if mode != TabControlMode::LocalRelay { relay_cooldown.record(key, started); }
                            match mode {
                                TabControlMode::LocalRelay => {
                                    let open_management = state.relay_drivers.lock().unwrap()
                                        .request(relay_driver::Navigation { started, event, consecutive });
                                    state.relay_wake.send_replace(());
                                    if open_management {
                                        let relay_url = format!(
                                            "http://127.0.0.1:{}/", live_config.local_server_port
                                        );
                                        if let Err(err) = browser::open_url(
                                            &live_config.browser_command, &relay_url,
                                        ) {
                                            error!("{err}");
                                        }
                                    }
                                }
                                TabControlMode::Cdp => {
                                    if let Err(err) = cdp.navigate(&event.url).await {
                                        error!("CDP navigation failed: {err}");
                                    }
                                }
                                TabControlMode::NewTab => {
                                    if let Err(err) =
                                        browser::open_url(&live_config.browser_command, &event.url)
                                    {
                                        error!("{err}");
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
                if live_config.auto_mute_browser
                    && last_outcome == Some(PlaybackOutcome::Succeeded)
                    && state.monitoring_active.load(Ordering::SeqCst)
                {
                    let (muted, audio_state) = match audio.recheck() {
                        Ok(report) => {
                            info!("Browser mute recheck: {report:?}");
                            report.mute_status()
                        }
                        Err(err) => {
                            debug!("Browser mute recheck failed: {err}");
                            (false, "unknown")
                        }
                    };
                    // Only the current successful attempt owns these deadlines;
                    // URL detection, invalidation, failure and relevant config
                    // changes clear them in this same dispatcher.
                    if mode == TabControlMode::LocalRelay {
                        let changed = state.latest_status.read().await.as_ref()
                            .is_none_or(|status| status.browser_muted != muted);
                        publish_status(&state, "playing", muted, audio_state).await;
                        if changed {
                            if let Some(id) = active_history_id {
                                update_history_playback_status(&state, id, "playing", muted).await;
                            }
                        }
                    }
                }
            }
        }
    }

    if audio.has_owned_sessions() {
        match audio.set_muted(false) {
            Ok(report) => info!("Browser restore on shutdown: {report:?}"),
            Err(err) => warn!("Failed to restore browser unmute on shutdown: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn stale_results_cannot_drive_another_source_or_generation() {
        let mut tracker = PlaybackTracker::default();
        tracker.active = Some(Attempt {
            event: UrlDetectedEvent {
                url: "https://youtu.be/example".into(),
                source_file: "a".into(),
                line_number: 5,
                log_timestamp: None,
                event_id: Some("first".into()),
                catch_up: false,
            },
            generation: 1,
            started: Instant::now(),
            timestamp: 100,
            terminal: false,
        });
        let error = "[AVProVideo] Error: Loading failed.";
        assert!(tracker.observe("b", 1, 6, 101, error).is_none());
        assert!(tracker.observe("a", 2, 6, 101, error).is_none());
        assert!(tracker.observe("a", 1, 4, 101, error).is_none());
        assert!(tracker.observe("a", 1, 6, 99, error).is_none());
        assert!(tracker.observe("a", 1, 6, 161, error).is_none());
        assert!(tracker.observe("a", 1, 6, 160, error).is_some());
        assert!(tracker.observe("a", 1, 7, 160, error).is_none());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_main_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_config(log_dir: &PathBuf) -> Config {
        Config {
            log_dir: log_dir.display().to_string(),
            poll_interval_ms: 50,
            file_check_interval_sec: 1,
            cooldown_sec: 0,
            allowed_domains: vec!["example.com".to_string()],
            ..Config::default()
        }
    }

    fn append_line(path: &PathBuf, line: &str) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(line.as_bytes()).unwrap();
        f.write_all(b"\n").unwrap();
        f.flush().unwrap();
    }

    fn start_watcher(
        log_dir: PathBuf,
        service: ConfigService,
        monitoring: Arc<AtomicBool>,
    ) -> (
        mpsc::Receiver<RelayEvent>,
        watch::Sender<bool>,
        std::thread::JoinHandle<()>,
    ) {
        let (event_tx, event_rx) = mpsc::channel::<RelayEvent>(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            run_log_watcher_loop(
                log_dir,
                None,
                service,
                monitoring,
                event_tx,
                shutdown_rx,
                Some(ready_tx),
            );
        });
        // Wait until the initial seek to EOF has finished before appending a live URL.
        ready_rx.recv_timeout(Duration::from_secs(5)).expect("watcher startup");
        (event_rx, shutdown_tx, handle)
    }

    #[tokio::test]
    async fn watcher_follows_config_pause_and_log_dir() {
        let dir = temp_dir("watcher");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let service = ConfigService::from_config(test_config(&log_dir));
        let monitoring = Arc::new(AtomicBool::new(true));
        let (mut event_rx, shutdown_tx, handle) =
            start_watcher(log_dir.clone(), service.clone(), monitoring.clone());
        // A fresh URL is detected.
        append_line(
            &log_path,
            "[AVProVideo] Opening https://example.com/watch?v=first",
        );
        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::UrlDetected { event, .. } => {
                assert!(event.url.contains("example.com"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Pause: URLs are no longer detected (offsets keep advancing).
        monitoring.store(false, Ordering::SeqCst);
        append_line(
            &log_path,
            "[AVProVideo] Opening https://example.com/watch?v=paused",
        );
        let none = tokio::time::timeout(Duration::from_millis(600), event_rx.recv()).await;
        assert!(none.is_err(), "paused watcher must not emit events");

        // Resume: new URLs are detected again; the paused one is gone.
        monitoring.store(true, Ordering::SeqCst);
        append_line(
            &log_path,
            "[AVProVideo] Opening https://example.com/watch?v=resumed",
        );
        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::UrlDetected { event, .. } => {
                assert!(event.url.contains("watch?v=resumed"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Config change: a domain removed from the allow-list stops
        // matching, and a newly allowed domain starts matching.
        let mut cfg = service.snapshot().config.clone();
        cfg.allowed_domains = vec!["other.com".to_string()];
        service.save(cfg).await.unwrap();
        // Let the watcher loop pick up the new snapshot before appending,
        // so the blocked URL is judged against the new allow-list.
        tokio::time::sleep(Duration::from_millis(200)).await;
        append_line(
            &log_path,
            "[AVProVideo] Opening https://example.com/watch?v=blocked",
        );
        append_line(
            &log_path,
            "[AVProVideo] Opening https://other.com/watch?v=allowed",
        );
        // Stage 2: the blocked URL is reported as a rejected-domain event
        // (for the rejected-domains tab) instead of being silently dropped.
        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::RejectedUrl { url, host, .. } => {
                assert!(url.contains("example.com/watch?v=blocked"));
                assert_eq!(host, "example.com");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::UrlDetected { event, .. } => {
                assert!(event.url.contains("other.com"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // log_dir change: the watcher recreates itself on the new dir.
        let new_log_dir = dir.join("logs2");
        fs::create_dir_all(&new_log_dir).unwrap();
        let new_log_path = new_log_dir.join("output_log_2026-12-15_21-00-00.txt");
        fs::write(&new_log_path, "boot line 2\n").unwrap();
        let mut cfg = service.snapshot().config.clone();
        cfg.log_dir = new_log_dir.display().to_string();
        service.save(cfg).await.unwrap();
        // Give the loop a file-check cycle to pick up the new directory.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        append_line(
            &new_log_path,
            "[AVProVideo] Opening https://other.com/watch?v=newdir",
        );
        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::UrlDetected { event, .. } => {
                assert!(event.url.contains("watch?v=newdir"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = shutdown_tx.send(true);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn continuation_line_failure_is_attributed_to_its_event() {
        let dir = temp_dir("multiline_outcome");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let service = ConfigService::from_config(test_config(&log_dir));
        let monitoring = Arc::new(AtomicBool::new(true));
        let (mut event_rx, shutdown_tx, handle) =
            start_watcher(log_dir.clone(), service, monitoring);

        // A multi-line event: the failure marker is on a continuation line,
        // so it must be judged only once the event is confirmed.
        append_line(&log_path, "2026.12.15 20:00:00 Log - [AVProVideo] Opening https://example.com/video");
        append_line(
            &log_path,
            "2026.12.15 20:00:01 Debug - [Behaviour] Exception caught:",
        );
        append_line(&log_path, "  at VRC.SDKBase.Utility.Instantiate() [0x00000]");
        append_line(
            &log_path,
            "  [AVProVideo] Error: Loading failed. File not found",
        );
        append_line(
            &log_path,
            "2026.12.15 20:00:02 Debug - [Behaviour] Entering Room: Next World",
        );

        let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            RelayEvent::UrlDetected { .. } => {}
            other => panic!("unexpected event: {other:?}"),
        }
        match tokio::time::timeout(Duration::from_secs(5), event_rx.recv()).await.unwrap().unwrap() {
            RelayEvent::PlaybackOutcome(PlaybackOutcome::Failed, _) => {}
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = shutdown_tx.send(true);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_dispatcher_config_updates_live_settings() {
        let mut live = Config::default();
        let mut mode = TabControlMode::LocalRelay;
        let mut cdp = CdpController::new("http://127.0.0.1:9222".to_string());
        let mut audio = BrowserAudioController::new("");

        let mut new_config = Config::default();
        new_config.browser_command = r"C:\Tools\Other.EXE".to_string();
        new_config.cdp_endpoint = "http://127.0.0.1:9223".to_string();
        new_config.tab_control_mode = "cdp".to_string();
        new_config.cooldown_sec = 42;

        apply_dispatcher_config(&mut live, &new_config, &mut mode, &mut cdp, &mut audio);
        assert_eq!(mode, TabControlMode::Cdp);
        assert_eq!(cdp.endpoint(), "http://127.0.0.1:9223");
        assert_eq!(audio.target_process_names(), ["other.exe"]);
        assert_eq!(live.cooldown_sec, 42);
    }

    #[test]
    fn apply_watcher_config_recreates_watcher_on_log_dir_change() {
        let dir = temp_dir("applywatcher");
        let dir_a = dir.join("a");
        let dir_b = dir.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let mut current = Config {
            log_dir: dir_a.display().to_string(),
            ..Config::default()
        };
        let mut watcher = LogWatcher::new(dir_a.clone());
        let mut debouncer = UrlDebouncer::new(Duration::from_secs(15));
        let mut poll = Duration::from_millis(300);
        let mut file_check = Duration::from_secs(3);
        let mut current_dir = dir_a.clone();

        let mut new_config = current.clone();
        new_config.log_dir = dir_b.display().to_string();
        new_config.cooldown_sec = 5;
        new_config.poll_interval_ms = 50;
        apply_watcher_config(
            &mut current,
            &new_config,
            &mut watcher,
            &mut debouncer,
            &mut poll,
            &mut file_check,
            &mut current_dir,
        );
        assert_eq!(current_dir, dir_b);
        assert_eq!(poll, Duration::from_millis(50));
        assert_eq!(current.cooldown_sec, 5);
        let _ = fs::remove_dir_all(&dir);
    }
}
