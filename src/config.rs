use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Supported single-tab update strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabControlMode {
    LocalRelay,
    Cdp,
    NewTab,
}

impl TabControlMode {
    /// Parses `tab_control_mode` from configuration.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local_relay" => Ok(Self::LocalRelay),
            "cdp" => Ok(Self::Cdp),
            "new_tab" => Ok(Self::NewTab),
            other => Err(format!(
                "Invalid tab_control_mode '{other}'. Expected 'local_relay', 'cdp', or 'new_tab'."
            )),
        }
    }
}

/// Schema version of `config.json` (Stage 0, DESIGN.md §13 / App. A).
/// Files without this field (v0.1.0) are migrated to version 2 on load.
pub const CONFIG_SCHEMA_VERSION: u32 = 2;

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

/// Notification preferences (DESIGN.md §6.1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationSettings {
    pub enabled: bool,
    pub video_changed: bool,
    pub playback_failed: bool,
    pub ovr_toolkit_playback_failed: bool,
    pub rejected_domain: bool,
    pub update_available: bool,
    pub monitoring_error: bool,
    pub show_title: bool,
    pub min_interval_sec: u64,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            video_changed: false,
            playback_failed: true,
            ovr_toolkit_playback_failed: false,
            rejected_domain: true,
            update_available: true,
            // DESIGN.md §6.1 lists 監視エラー ON; old configs without this
            // field get `true` from the serde default.
            monitoring_error: true,
            show_title: true,
            min_interval_sec: 60,
        }
    }
}

/// Automatic update-check preferences (DESIGN.md §11).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UpdateSettings {
    pub check_on_startup: bool,
    pub interval_hours: u64,
    pub include_prerelease: bool,
    pub skipped_version: Option<String>,
    pub last_checked_at: Option<String>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            check_on_startup: true,
            interval_hours: 24,
            include_prerelease: false,
            skipped_version: None,
            last_checked_at: None,
        }
    }
}

/// Management-UI preferences (DESIGN.md App. A).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiSettings {
    pub open_on_first_launch: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            open_on_first_launch: true,
        }
    }
}

/// A single failed validation check, naming the offending field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

impl ValidationError {
    fn new(field: &str, message: impl Into<String>) -> Self {
        Self {
            field: field.to_string(),
            message: message.into(),
        }
    }
}

/// Application configuration serialized as `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub log_dir: String,
    pub poll_interval_ms: u64,
    pub file_check_interval_sec: u64,
    pub cooldown_sec: u64,
    pub allowed_domains: Vec<String>,
    pub browser_command: String,
    pub tab_control_mode: String,
    pub local_server_port: u16,
    pub cdp_endpoint: String,
    /// Also open the source page when live VRChat playback succeeds.
    pub open_on_success: bool,
    pub auto_mute_browser: bool,
    pub detailed_log_mode: bool,
    pub show_thumbnails: bool,
    /// Reprocess log lines written while the tool was stopped (resume
    /// catch-up). Catch-up events are recorded in history only and never
    /// open a browser tab or trigger auto-mute. Default ON.
    pub catch_up_on_startup: bool,
    pub notifications: NotificationSettings,
    pub updates: UpdateSettings,
    pub ui: UiSettings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            log_dir: String::new(),
            poll_interval_ms: 300,
            file_check_interval_sec: 3,
            cooldown_sec: 15,
            allowed_domains: vec![
                "youtube.com".to_string(),
                "youtu.be".to_string(),
                "nicovideo.jp".to_string(),
                "tver.jp".to_string(),
                "amazon.co.jp".to_string(),
                "netflix.com".to_string(),
            ],
            browser_command: String::new(),
            tab_control_mode: "local_relay".to_string(),
            local_server_port: 8765,
            cdp_endpoint: "http://127.0.0.1:9222".to_string(),
            open_on_success: false,
            auto_mute_browser: true,
            // Coordinator decision (DESIGN.md §19): new configs default to
            // `false` so full URLs are not logged by default. An explicit
            // value in an existing config.json is always respected.
            detailed_log_mode: false,
            // Do not request external images until explicitly enabled.
            show_thumbnails: false,
            // Missing catch-up: do not lose URLs written while stopped.
            catch_up_on_startup: true,
            notifications: NotificationSettings::default(),
            updates: UpdateSettings::default(),
            ui: UiSettings::default(),
        }
    }
}

impl Config {
    /// Parses JSON text into a `Config`, applying serde defaults for missing
    /// fields and then running [`Config::validate`].
    pub fn load_from_str(content: &str) -> Result<Self, ConfigError> {
        let cfg: Self = serde_json::from_str(content).map_err(ConfigError::Json)?;
        cfg.validate().map_err(ConfigError::Validation)?;
        Ok(cfg)
    }

    /// Loads configuration from `path`, or writes default `config.json` if missing.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool), ConfigError> {
        if !path.exists() {
            let default_cfg = Self::default();
            save_config_atomic(path, &default_cfg).map_err(ConfigError::Io)?;
            return Ok((default_cfg, true));
        }

        let content = fs::read_to_string(path).map_err(ConfigError::Io)?;
        let cfg = Self::load_from_str(&content)?;
        Ok((cfg, false))
    }

    /// Validates types/ranges that serde alone cannot check: value ranges,
    /// domain format, and the tab-control mode.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.cooldown_sec > 3600 {
            return Err(ValidationError::new(
                "cooldown_sec",
                "cooldown_sec must be between 0 and 3600",
            ));
        }
        if self.local_server_port == 0 {
            return Err(ValidationError::new(
                "local_server_port",
                "local_server_port must be between 1 and 65535",
            ));
        }
        if let Err(msg) = self.control_mode() {
            return Err(ValidationError::new("tab_control_mode", msg));
        }
        for domain in &self.allowed_domains {
            if !is_valid_domain(domain) {
                return Err(ValidationError::new(
                    "allowed_domains",
                    format!("'{domain}' is not a valid domain (scheme-less host expected)"),
                ));
            }
        }
        if !(10..=60_000).contains(&self.poll_interval_ms) {
            return Err(ValidationError::new(
                "poll_interval_ms",
                "poll_interval_ms must be between 10 and 60000",
            ));
        }
        if !(1..=3600).contains(&self.file_check_interval_sec) {
            return Err(ValidationError::new(
                "file_check_interval_sec",
                "file_check_interval_sec must be between 1 and 3600",
            ));
        }
        if self.notifications.min_interval_sec > 3600 {
            return Err(ValidationError::new(
                "notifications.min_interval_sec",
                "notifications.min_interval_sec must be between 0 and 3600",
            ));
        }
        if !(1..=720).contains(&self.updates.interval_hours) {
            return Err(ValidationError::new(
                "updates.interval_hours",
                "updates.interval_hours must be between 1 and 720",
            ));
        }
        Ok(())
    }

    /// Parses and validates `tab_control_mode`.
    pub fn control_mode(&self) -> Result<TabControlMode, String> {
        TabControlMode::parse(&self.tab_control_mode)
    }

    /// Resolves the VRChat log directory path.
    ///
    /// Uses `log_dir` if non-empty; otherwise resolves `%LOCALAPPDATA%Low\VRChat\VRChat`
    /// on Windows (or Proton fallback if present on Linux).
    pub fn resolve_log_dir(&self) -> Option<PathBuf> {
        let configured = self.log_dir.trim();
        if !configured.is_empty() {
            return Some(PathBuf::from(configured));
        }
        resolve_default_vrchat_log_dir()
    }
}

/// Checks a single `allowed_domains` entry: a scheme-less host name made of
/// valid labels (letters, digits, `-` inside labels), e.g. `youtube.com`.
/// Single-label hosts such as `localhost` are accepted.
pub fn is_valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    if domain.contains("://")
        || domain.contains('/')
        || domain.contains(':')
        || domain.contains(char::is_whitespace)
    {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Atomically saves `config` to `path`: write to a temporary file, flush +
/// fsync, then rename over the target (DESIGN.md §7.1 / §13).
pub fn save_config_atomic(path: &Path, config: &Config) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp_path = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(format!("{json}\n").as_bytes())?;
        file.sync_all()?;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Copies `path` to `config.json.bak`, keeping a single backup generation
/// (DESIGN.md §13). Overwrites any previous `.bak`.
pub fn backup_config_file(path: &Path) -> io::Result<()> {
    let bak_path = path.with_extension("json.bak");
    fs::copy(path, bak_path)?;
    Ok(())
}

/// Path of the last-good config copy kept next to `config.json`
/// (`config.json.last-good`). DESIGN.md §7.1 requires an invalid config to
/// be rejected while the app keeps running on the last good one — including
/// across a restart, so the last adopted config is persisted here.
pub fn last_good_config_path(path: &Path) -> PathBuf {
    path.with_extension("json.last-good")
}

/// Atomically saves `config` as the last-good copy. Best effort: a failure
/// only warns, it never blocks the config save it follows.
pub fn save_last_good_config(path: &Path, config: &Config) {
    let last_good = last_good_config_path(path);
    if let Err(err) = save_config_atomic(&last_good, config) {
        warn!(
            "Failed to save last-good config {}: {err}",
            last_good.display()
        );
    }
}

/// Loads the last-good copy, if it exists and still parses/validates.
/// Returns `None` when there is no copy or it is itself unusable.
pub fn load_last_good_config(path: &Path) -> Option<Config> {
    let last_good = last_good_config_path(path);
    let content = fs::read_to_string(&last_good).ok()?;
    Config::load_from_str(&content).ok()
}

/// Returns `config.json` alongside the executable, falling back to CWD.
pub fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("config.json")))
        .unwrap_or_else(|| PathBuf::from("config.json"))
}

fn resolve_default_vrchat_log_dir() -> Option<PathBuf> {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let base = local_app_data.to_string_lossy();
        let trimmed = base.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(format!("{trimmed}Low"))
                    .join("VRChat")
                    .join("VRChat"),
            );
        }
    }

    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        let base = PathBuf::from(user_profile);
        return Some(
            base.join("AppData")
                .join("LocalLow")
                .join("VRChat")
                .join("VRChat"),
        );
    }

    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let proton_path = PathBuf::from(home).join(
                ".local/share/Steam/steamapps/compatdata/438100/pfx/drive_c/users/steamuser/AppData/LocalLow/VRChat/VRChat",
            );
            if proton_path.exists() {
                return Some(proton_path);
            }
        }
    }

    None
}

#[derive(Debug)]
pub enum ConfigError {
    Io(io::Error),
    Json(serde_json::Error),
    Validation(ValidationError),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON parse/serialize error: {err}"),
            Self::Validation(err) => {
                write!(f, "Invalid config: {}: {}", err.field, err.message)
            }
        }
    }
}

impl std::error::Error for ConfigError {}
#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_url_relay_cfg_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_or_create_generates_default_and_reloads() {
        let dir = temp_dir("create");
        let cfg_path = dir.join("config.json");

        let (cfg, created) = Config::load_or_create(&cfg_path).unwrap();
        assert!(created);
        assert!(cfg_path.exists());
        assert_eq!(cfg, Config::default());

        let (reloaded, created_again) = Config::load_or_create(&cfg_path).unwrap();
        assert!(!created_again);
        assert_eq!(reloaded, cfg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_config_uses_defaults_for_missing_fields() {
        let dir = temp_dir("partial");
        let cfg_path = dir.join("config.json");
        fs::write(&cfg_path, r#"{ "cooldown_sec": 30, "tab_control_mode": "cdp" }"#).unwrap();

        let (cfg, created) = Config::load_or_create(&cfg_path).unwrap();
        assert!(!created);
        assert_eq!(cfg.cooldown_sec, 30);
        assert_eq!(cfg.control_mode().unwrap(), TabControlMode::Cdp);
        assert_eq!(cfg.poll_interval_ms, 300);
        assert_eq!(cfg.local_server_port, 8765);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_tab_control_mode_returns_error() {
        assert!(TabControlMode::parse("invalid_mode").is_err());
        assert_eq!(
            TabControlMode::parse("LOCAL_RELAY").unwrap(),
            TabControlMode::LocalRelay
        );
        assert_eq!(
            TabControlMode::parse("new_tab").unwrap(),
            TabControlMode::NewTab
        );
    }

    #[test]
    fn resolve_log_dir_prefers_explicit_path() {
        let cfg = Config {
            log_dir: "/tmp/custom_vrc_logs".to_string(),
            ..Config::default()
        };
        assert_eq!(
            cfg.resolve_log_dir(),
            Some(PathBuf::from("/tmp/custom_vrc_logs"))
        );
    }

    #[test]
    fn new_config_defaults_to_schema_v2_and_detailed_log_off() {
        let cfg = Config::default();
        assert_eq!(cfg.schema_version, CONFIG_SCHEMA_VERSION);
        // Coordinator decision (DESIGN.md §19): new configs default to false.
        assert!(!cfg.detailed_log_mode);
        assert!(!cfg.show_thumbnails);
        // Catch-up is on by default so a restart does not drop URLs.
        assert!(cfg.catch_up_on_startup);
        assert!(cfg.notifications.enabled);
        assert!(!cfg.notifications.video_changed);
        assert!(cfg.notifications.playback_failed);
        assert!(cfg.notifications.rejected_domain);
        assert!(cfg.notifications.update_available);
        assert!(cfg.notifications.monitoring_error);
        assert!(cfg.notifications.show_title);
        assert_eq!(cfg.notifications.min_interval_sec, 60);
        assert!(cfg.updates.check_on_startup);
        assert_eq!(cfg.updates.interval_hours, 24);
        assert!(!cfg.updates.include_prerelease);
        assert_eq!(cfg.updates.skipped_version, None);
        assert_eq!(cfg.updates.last_checked_at, None);
        assert!(cfg.ui.open_on_first_launch);
    }

    #[test]
    fn v1_config_without_new_fields_loads_with_defaults() {
        // Exact v0.1.0 shape: no schema_version, no notifications/updates/ui.
        let dir = temp_dir("v1compat");
        let cfg_path = dir.join("config.json");
        fs::write(
            &cfg_path,
            r#"{
                "log_dir": "", "poll_interval_ms": 300, "file_check_interval_sec": 3,
                "cooldown_sec": 15,
                "allowed_domains": ["youtube.com"],
                "browser_command": "", "tab_control_mode": "local_relay",
                "local_server_port": 8765, "cdp_endpoint": "http://127.0.0.1:9222",
                "auto_mute_browser": true, "detailed_log_mode": true
            }"#,
        )
        .unwrap();

        let (cfg, created) = Config::load_or_create(&cfg_path).unwrap();
        assert!(!created);
        // Explicit v1 value is respected, missing sections get v2 defaults.
        assert!(cfg.detailed_log_mode);
        assert!(cfg.catch_up_on_startup);
        assert_eq!(cfg.schema_version, CONFIG_SCHEMA_VERSION);
        assert_eq!(cfg.notifications, NotificationSettings::default());
        assert_eq!(cfg.updates, UpdateSettings::default());
        assert!(cfg.ui.open_on_first_launch);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_rejects_out_of_range_values() {
        let mut cfg = Config::default();
        cfg.cooldown_sec = 3601;
        let err = cfg.validate().unwrap_err();
        assert_eq!(err.field, "cooldown_sec");

        let mut cfg = Config::default();
        cfg.local_server_port = 0;
        assert_eq!(cfg.validate().unwrap_err().field, "local_server_port");

        let mut cfg = Config::default();
        cfg.tab_control_mode = "bogus".to_string();
        assert_eq!(cfg.validate().unwrap_err().field, "tab_control_mode");

        let mut cfg = Config::default();
        cfg.poll_interval_ms = 5;
        assert_eq!(cfg.validate().unwrap_err().field, "poll_interval_ms");

        let mut cfg = Config::default();
        cfg.notifications.min_interval_sec = 3601;
        assert_eq!(
            cfg.validate().unwrap_err().field,
            "notifications.min_interval_sec"
        );

        let mut cfg = Config::default();
        cfg.updates.interval_hours = 0;
        assert_eq!(
            cfg.validate().unwrap_err().field,
            "updates.interval_hours"
        );
    }

    #[test]
    fn validation_rejects_bad_domains_and_accepts_good_ones() {
        for bad in [
            "https://youtube.com",
            "youtube.com:8080",
            "youtube.com/path",
            "bad domain",
            "-leading.example",
            "trailing-.example",
            ".leading-dot.example",
            "double..dot.example",
            "",
        ] {
            assert!(!is_valid_domain(bad), "'{bad}' should be rejected");
            let mut cfg = Config::default();
            cfg.allowed_domains = vec![bad.to_string()];
            assert_eq!(cfg.validate().unwrap_err().field, "allowed_domains");
        }
        for good in ["youtube.com", "youtu.be", "localhost", "a-b.example.co.jp"] {
            assert!(is_valid_domain(good), "'{good}' should be accepted");
        }
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn atomic_save_round_trips_and_overwrites_cleanly() {
        let dir = temp_dir("atomic");
        let cfg_path = dir.join("config.json");

        let mut cfg = Config::default();
        cfg.cooldown_sec = 42;
        save_config_atomic(&cfg_path, &cfg).unwrap();
        assert!(!cfg_path.with_extension("json.tmp").exists());

        let (loaded, _) = Config::load_or_create(&cfg_path).unwrap();
        assert_eq!(loaded.cooldown_sec, 42);

        cfg.cooldown_sec = 7;
        save_config_atomic(&cfg_path, &cfg).unwrap();
        let (reloaded, _) = Config::load_or_create(&cfg_path).unwrap();
        assert_eq!(reloaded.cooldown_sec, 7);

        let _ = fs::remove_dir_all(&dir);
    }
}
