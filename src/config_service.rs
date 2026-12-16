//! `ConfigService` (DESIGN.md §7.1): configuration shared as a
//! generation-numbered immutable snapshot.
//!
//! Readers take the snapshot that was current when they started and use it
//! to the end, so a reload can never change settings mid-flight. Changes
//! are announced over a `broadcast` channel; sending never blocks the
//! sender, so the log watcher is never stalled by a slow subscriber.
//! Saves are atomic (temp file, flush + fsync, rename). Migrating an old
//! file keeps a single `.bak` generation and never deletes the original.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};

use crate::config::{
    backup_config_file, load_last_good_config, save_config_atomic, save_last_good_config,
    Config, ConfigError, CONFIG_SCHEMA_VERSION,
};

/// Immutable view of the configuration at one generation.
#[derive(Debug, Clone)]
pub struct ConfigSnapshot {
    /// Monotonically increasing generation; bumped on every accepted change.
    pub generation: u64,
    pub config: Config,
    /// Last load/validation failure, if the running config is a fallback.
    /// `None` means the running config came from the file (or defaults).
    pub config_error: Option<String>,
    pub using_defaults: bool,
}

/// Generation-numbered configuration store shared across tasks.
#[derive(Clone)]
pub struct ConfigService {
    /// Config file path; `None` means in-memory only (used by unit tests).
    path: Option<PathBuf>,
    inner: Arc<RwLock<Arc<ConfigSnapshot>>>,
    notify_tx: broadcast::Sender<u64>,
    save_lock: Arc<Mutex<()>>,
}

impl ConfigService {
    fn new(path: Option<PathBuf>, snapshot: ConfigSnapshot) -> Self {
        let (notify_tx, _) = broadcast::channel(16);
        Self {
            path,
            inner: Arc::new(RwLock::new(Arc::new(snapshot))),
            notify_tx,
            save_lock: Arc::new(Mutex::new(())),
        }
    }

    /// In-memory service holding `config` (no file backing).
    pub fn from_config(config: Config) -> Self {
        Self::new(
            None,
            ConfigSnapshot {
                generation: 1,
                config,
                config_error: None,
                using_defaults: false,
            },
        )
    }

    /// Loads `path`, creating it with defaults if missing. An old
    /// (pre-`schema_version: 2`) file is migrated: the original is kept as
    /// `config.json.bak` (one generation) and the normalized file is saved
    /// atomically. A file that cannot be parsed or fails validation is NOT
    /// adopted: the service keeps running on the last-good config
    /// (DESIGN.md §7.1) — the `config.json.last-good` copy written whenever
    /// a config was last successfully adopted — and records the error in
    /// the snapshot (`config_error`) so the API and UI can surface it.
    /// Only when no last-good copy exists does it fall back to defaults.
    pub fn load_or_create(path: &Path) -> Self {
        let path_buf = path.to_path_buf();
        if !path.exists() {
            return match Config::load_or_create(path) {
                Ok((cfg, _)) => {
                    save_last_good_config(path, &cfg);
                    Self::new(
                        Some(path_buf),
                        ConfigSnapshot {
                            generation: 1,
                            config: cfg,
                            config_error: None,
                            using_defaults: false,
                        },
                    )
                }
                Err(err) => {
                    let msg = err.to_string();
                    warn!("{msg}");
                    Self::new(
                        Some(path_buf),
                        ConfigSnapshot {
                            generation: 1,
                            config: Config::default(),
                            config_error: Some(msg),
                            using_defaults: true,
                        },
                    )
                }
            };
        }

        match Self::read_and_migrate(path) {
            Ok((cfg, migrated)) => {
                if migrated {
                    info!(
                        "Migrated {} to schema version {} (original kept as .bak)",
                        path.display(),
                        CONFIG_SCHEMA_VERSION
                    );
                }
                save_last_good_config(path, &cfg);
                Self::new(
                    Some(path_buf),
                    ConfigSnapshot {
                        generation: 1,
                        config: cfg,
                        config_error: None,
                        using_defaults: false,
                    },
                )
            }
            Err(err) => {
                let msg = err.to_string();
                match load_last_good_config(path) {
                    Some(last_good) => {
                        warn!(
                            "Invalid config file {}; running on last-good config: {msg}",
                            path.display()
                        );
                        Self::new(
                            Some(path_buf),
                            ConfigSnapshot {
                                generation: 1,
                                config: last_good,
                                config_error: Some(msg),
                                using_defaults: false,
                            },
                        )
                    }
                    None => {
                        warn!(
                            "Invalid config file {}; no last-good copy, running with defaults: {msg}",
                            path.display()
                        );
                        Self::new(
                            Some(path_buf),
                            ConfigSnapshot {
                                generation: 1,
                                config: Config::default(),
                                config_error: Some(msg),
                                using_defaults: true,
                            },
                        )
                    }
                }
            }
        }
    }

    /// Reads and validates `path`, migrating old schema versions in place.
    /// Returns the config and whether a migration write happened.
    fn read_and_migrate(path: &Path) -> Result<(Config, bool), ConfigError> {
        let content = fs::read_to_string(path).map_err(ConfigError::Io)?;
        // Missing or older schema_version means migration is needed. If the
        // JSON itself is broken, the parse below reports the real error.
        let needs_migration = serde_json::from_str::<serde_json::Value>(&content)
            .map(|v| {
                v.get("schema_version")
                    .and_then(|s| s.as_u64())
                    .map(|n| n < u64::from(CONFIG_SCHEMA_VERSION))
                    .unwrap_or(true)
            })
            .unwrap_or(false);
        let mut cfg = Config::load_from_str(&content)?;
        if !needs_migration {
            return Ok((cfg, false));
        }
        if let Err(err) = backup_config_file(path) {
            warn!("Failed to back up config before migration: {err}");
        }
        cfg.schema_version = CONFIG_SCHEMA_VERSION;
        save_config_atomic(path, &cfg).map_err(ConfigError::Io)?;
        Ok((cfg, true))
    }

    /// Returns the current snapshot (cheap: `Arc` clone). A plain
    /// `std::sync::RwLock` is enough here: reads/writes are pointer swaps,
    /// never held across await points, and any thread may read.
    pub fn snapshot(&self) -> Arc<ConfigSnapshot> {
        self.inner.read().expect("config snapshot lock").clone()
    }

    /// Returns the current generation number.
    pub fn generation(&self) -> u64 {
        self.snapshot().generation
    }

    /// Subscribes to generation numbers broadcast after each accepted change.
    /// The sender never waits for receivers, so notifications cannot block
    /// the log watcher or the API.
    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.notify_tx.subscribe()
    }

    /// Validates and atomically saves `new_config`, then publishes it as the
    /// new snapshot. The previous snapshot stays live for readers that
    /// already hold it.
    pub async fn save(&self, new_config: Config) -> Result<Arc<ConfigSnapshot>, ConfigError> {
        new_config.validate().map_err(ConfigError::Validation)?;
        let _guard = self.save_lock.lock().await;
        if let Some(path) = &self.path {
            save_config_atomic(path, &new_config).map_err(ConfigError::Io)?;
            save_last_good_config(path, &new_config);
        }
        let snap = Arc::new(ConfigSnapshot {
            generation: self.snapshot().generation + 1,
            config: new_config,
            config_error: None,
            using_defaults: false,
        });
        *self.inner.write().expect("config snapshot lock") = snap.clone();
        let _ = self.notify_tx.send(snap.generation);
        Ok(snap)
    }

    /// Re-reads the config file from disk (external edit or API reload).
    /// On success the snapshot is replaced and subscribers are notified.
    /// On failure the previous good snapshot keeps running and the error is
    /// recorded in the snapshot so `GET /api/status` can surface it.
    pub async fn reload(&self) -> Result<Arc<ConfigSnapshot>, ConfigError> {
        let Some(path) = self.path.clone() else {
            return Err(ConfigError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "no config file is configured for this service",
            )));
        };
        let _guard = self.save_lock.lock().await;
        match Self::read_and_migrate(&path) {
            Ok((cfg, _)) => {
                save_last_good_config(&path, &cfg);
                let snap = Arc::new(ConfigSnapshot {
                    generation: self.snapshot().generation + 1,
                    config: cfg,
                    config_error: None,
                    using_defaults: false,
                });
                *self.inner.write().expect("config snapshot lock") = snap.clone();
                let _ = self.notify_tx.send(snap.generation);
                Ok(snap)
            }
            Err(err) => {
                let msg = err.to_string();
                let current = self.snapshot();
                *self.inner.write().expect("config snapshot lock") = Arc::new(ConfigSnapshot {
                    generation: current.generation,
                    config: current.config.clone(),
                    config_error: Some(msg),
                    using_defaults: current.using_defaults,
                });
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::config::TabControlMode;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_cfg_svc_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_or_create_writes_schema_v2_default() {
        let dir = temp_dir("create");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let snap = svc.snapshot();
        assert_eq!(snap.generation, 1);
        assert_eq!(snap.config.schema_version, CONFIG_SCHEMA_VERSION);
        assert!(snap.config_error.is_none());
        assert!(cfg_path.exists());

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["schema_version"], CONFIG_SCHEMA_VERSION);
        assert_eq!(on_disk["detailed_log_mode"], false);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_config_is_migrated_with_bak_kept() {
        let dir = temp_dir("migrate");
        let cfg_path = dir.join("config.json");
        let original = r#"{ "cooldown_sec": 30, "tab_control_mode": "cdp", "detailed_log_mode": true }"#;
        fs::write(&cfg_path, original).unwrap();

        let svc = ConfigService::load_or_create(&cfg_path);
        let snap = svc.snapshot();
        assert_eq!(snap.config.cooldown_sec, 30);
        assert_eq!(snap.config.control_mode().unwrap(), TabControlMode::Cdp);
        assert!(snap.config.detailed_log_mode);
        assert_eq!(snap.config.schema_version, CONFIG_SCHEMA_VERSION);
        assert!(snap.config_error.is_none());

        // Original bytes preserved in the single .bak generation.
        let bak_path = dir.join("config.json.bak");
        assert!(bak_path.exists());
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), original);

        // Normalized file now carries the new sections.
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["schema_version"], 2);
        assert_eq!(on_disk["notifications"]["min_interval_sec"], 60);
        assert_eq!(on_disk["updates"]["interval_hours"], 24);
        assert_eq!(on_disk["ui"]["open_on_first_launch"], true);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_config_falls_back_to_defaults_and_keeps_file() {
        let dir = temp_dir("invalid");
        let cfg_path = dir.join("config.json");
        let broken = r#"{ "cooldown_sec": 99999 }"#;
        fs::write(&cfg_path, broken).unwrap();

        let svc = ConfigService::load_or_create(&cfg_path);
        let snap = svc.snapshot();
        assert_eq!(snap.config.cooldown_sec, 15);
        assert!(snap.using_defaults);
        assert!(snap.config_error.is_some());
        assert!(snap.config_error.as_deref().unwrap().contains("cooldown_sec"));
        // The user's file is untouched.
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), broken);
        assert!(!dir.join("config.json.bak").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_config_falls_back_to_last_good() {
        let dir = temp_dir("lastgood");
        let cfg_path = dir.join("config.json");
        // Last adopted config: cooldown 9 s. A later broken edit must not
        // revert the app to defaults (15 s) on restart (DESIGN.md §7.1).
        fs::write(&cfg_path, r#"{ "cooldown_sec": 9 }"#).unwrap();
        let svc = ConfigService::load_or_create(&cfg_path);
        assert_eq!(svc.snapshot().config.cooldown_sec, 9);
        assert!(svc.snapshot().config_error.is_none());
        assert!(dir.join("config.json.last-good").exists());

        fs::write(&cfg_path, "{broken").unwrap();
        let svc = ConfigService::load_or_create(&cfg_path);
        let snap = svc.snapshot();
        assert_eq!(snap.config.cooldown_sec, 9);
        assert!(!snap.using_defaults);
        assert!(snap.config_error.is_some());
        assert!(snap.config_error.as_deref().unwrap().contains("key must be a string"));
        // The broken file is untouched (the user fixes it, the app does not).
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), "{broken");

        // Fixing the file adopts it again and clears the error.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 7 }"#).unwrap();
        let svc = ConfigService::load_or_create(&cfg_path);
        assert_eq!(svc.snapshot().config.cooldown_sec, 7);
        assert!(svc.snapshot().config_error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_bumps_generation_notifies_and_persists() {
        let dir = temp_dir("save");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut rx = svc.subscribe();

        let mut cfg = svc.snapshot().config.clone();
        cfg.cooldown_sec = 42;
        let snap = svc.save(cfg).await.unwrap();
        assert_eq!(snap.generation, 2);
        assert_eq!(snap.config.cooldown_sec, 42);
        assert_eq!(rx.recv().await.unwrap(), 2);

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["cooldown_sec"], 42);

        // Invalid save is rejected: generation and file unchanged.
        let mut bad = svc.snapshot().config.clone();
        bad.cooldown_sec = 99999;
        assert!(svc.save(bad).await.is_err());
        assert_eq!(svc.generation(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reload_picks_up_external_edit_and_survives_bad_edit() {
        let dir = temp_dir("reload");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let mut rx = svc.subscribe();

        fs::write(
            &cfg_path,
            r#"{ "cooldown_sec": 25, "allowed_domains": ["example.com"] }"#,
        )
        .unwrap();
        let snap = svc.reload().await.unwrap();
        assert_eq!(snap.generation, 2);
        assert_eq!(snap.config.cooldown_sec, 25);
        assert_eq!(snap.config.allowed_domains, vec!["example.com"]);
        assert_eq!(rx.recv().await.unwrap(), 2);

        // Bad external edit: old snapshot keeps running, error is recorded.
        fs::write(&cfg_path, r#"{ "cooldown_sec": "not a number" }"#).unwrap();
        assert!(svc.reload().await.is_err());
        let snap = svc.snapshot();
        assert_eq!(snap.generation, 2);
        assert_eq!(snap.config.cooldown_sec, 25);
        assert!(snap.config_error.is_some());

        // Fixing the file clears the error on the next reload.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 9 }"#).unwrap();
        let snap = svc.reload().await.unwrap();
        assert_eq!(snap.generation, 3);
        assert_eq!(snap.config.cooldown_sec, 9);
        assert!(snap.config_error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
