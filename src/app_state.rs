//! `app_state.json` (DESIGN.md §13): small persistent runtime state that
//! is not user configuration — first-launch guidance, and (Stage 4) update
//! check bookkeeping. Lives next to `config.json`.
//!
//! A missing or corrupt file starts from empty state; a corrupt file is
//! never deleted, only ignored, so a later good write can replace it.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Persistent runtime state (schema versioned for future growth).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppStateFile {
    pub schema_version: u32,
    /// Whether the first-launch management-UI guidance has been shown once.
    pub first_launch_shown: bool,
    /// Version the user chose to skip in update checks (Stage 4).
    pub skipped_update_version: Option<String>,
    /// Last update-check timestamp, ISO-like string (Stage 4).
    pub last_update_check_at: Option<String>,
    /// Latest version an update toast was already sent for (Stage 4).
    /// Suppresses repeat toasts for the same version across restarts.
    pub last_notified_update_version: Option<String>,
}

impl Default for AppStateFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            first_launch_shown: false,
            skipped_update_version: None,
            last_update_check_at: None,
            last_notified_update_version: None,
        }
    }
}

/// `app_state.json` lives next to `config.json`.
pub fn default_app_state_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("app_state.json"),
        _ => PathBuf::from("app_state.json"),
    }
}

/// Loads the state file. Missing or unreadable/corrupt content yields
/// default state (and a warning); the file itself is left untouched.
pub fn load_app_state(path: &Path) -> AppStateFile {
    match fs::read_to_string(path) {
        Ok(content) => match serde_json::from_str::<AppStateFile>(&content) {
            Ok(state) => state,
            Err(err) => {
                warn!(
                    "Ignoring corrupt app state file {} ({err}); starting fresh",
                    path.display()
                );
                AppStateFile::default()
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => AppStateFile::default(),
        Err(err) => {
            warn!(
                "Could not read app state file {} ({err}); starting fresh",
                path.display()
            );
            AppStateFile::default()
        }
    }
}

/// Atomically saves the state file (temp file, flush + fsync, rename).
pub fn save_app_state(path: &Path, state: &AppStateFile) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::data_file::preserve_corrupt::<AppStateFile>(path)?;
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

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_appstate_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = temp_dir("missing");
        let path = dir.join("app_state.json");
        assert!(!load_app_state(&path).first_launch_shown);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_loads_default_without_deleting_it() {
        let dir = temp_dir("corrupt");
        let path = dir.join("app_state.json");
        fs::write(&path, "{not json").unwrap();
        let state = load_app_state(&path);
        assert_eq!(state, AppStateFile::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("app_state.json");
        let mut state = AppStateFile::default();
        state.first_launch_shown = true;
        state.skipped_update_version = Some("0.2.0".to_string());
        state.last_notified_update_version = Some("0.2.0".to_string());
        save_app_state(&path, &state).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(load_app_state(&path), state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_sits_next_to_config() {
        assert_eq!(
            default_app_state_path(Path::new("/some/dir/config.json")),
            PathBuf::from("/some/dir/app_state.json")
        );
        assert_eq!(
            default_app_state_path(Path::new("config.json")),
            PathBuf::from("app_state.json")
        );
    }
}
