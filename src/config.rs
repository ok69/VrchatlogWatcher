use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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

/// Application configuration serialized as `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub log_dir: String,
    pub poll_interval_ms: u64,
    pub file_check_interval_sec: u64,
    pub cooldown_sec: u64,
    pub allowed_domains: Vec<String>,
    pub browser_command: String,
    pub tab_control_mode: String,
    pub local_server_port: u16,
    pub cdp_endpoint: String,
    pub auto_mute_browser: bool,
    pub detailed_log_mode: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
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
            auto_mute_browser: true,
            detailed_log_mode: true,
        }
    }
}

impl Config {
    /// Loads configuration from `path`, or writes default `config.json` if missing.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool), ConfigError> {
        if !path.exists() {
            let default_cfg = Self::default();
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).map_err(ConfigError::Io)?;
                }
            }
            let json = serde_json::to_string_pretty(&default_cfg).map_err(ConfigError::Json)?;
            fs::write(path, format!("{json}\n")).map_err(ConfigError::Io)?;
            return Ok((default_cfg, true));
        }

        let content = fs::read_to_string(path).map_err(ConfigError::Io)?;
        let cfg: Self = serde_json::from_str(&content).map_err(ConfigError::Json)?;
        Ok((cfg, false))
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
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON parse/serialize error: {err}"),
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
}
