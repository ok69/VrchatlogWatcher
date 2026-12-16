//! External-edit hot reload for `config.json` (DESIGN.md §7.2): poll the
//! file's modification time + content hash, debounce editor saves, and
//! re-read through [`ConfigService::reload`] when the content actually
//! changed.
//!
//! The watcher never reloads for a change it already knows about: when the
//! file parses to the config the service already runs (e.g. the service's
//! own API save), the new fingerprint is adopted silently instead of
//! bumping the generation. A broken file is attempted once per fingerprint
//! — the error is recorded in the snapshot by `reload()` and the watcher
//! waits for the next edit instead of retrying every poll.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tracing::{debug, info};

use crate::config::Config;
use crate::config_service::ConfigService;

/// Modification time + content hash of the config file at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    pub modified: SystemTime,
    pub content_hash: u64,
}

/// Hashes raw file bytes (stable within one process run; only used to
/// compare fingerprints, never persisted).
pub fn compute_content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Reads `path` and returns its fingerprint, or `None` when the file
/// cannot be read (missing, permission error, ...).
pub fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let bytes = fs::read(path).ok()?;
    Some(FileFingerprint {
        modified,
        content_hash: compute_content_hash(&bytes),
    })
}

/// Polls `config_path` for external edits and reloads the service when the
/// parsed config differs from the running snapshot. Runs until
/// `shutdown_rx` is set; `poll_interval`/`debounce` are parameters so
/// tests can use short values.
pub async fn run_config_watcher(
    service: ConfigService,
    config_path: PathBuf,
    poll_interval: Duration,
    debounce: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    // No baseline fingerprint: the first poll reconciles the file against
    // the running snapshot. This also covers the race where the file was
    // edited between service load and watcher start — the edit is picked
    // up instead of silently becoming the baseline.
    let mut last: Option<FileFingerprint> = None;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }

        let Some(fp) = file_fingerprint(&config_path) else {
            continue;
        };
        if Some(fp) == last {
            continue;
        }

        // Debounce: only act once the file has settled.
        tokio::time::sleep(debounce).await;
        let Some(stable) = file_fingerprint(&config_path) else {
            continue;
        };
        if stable != fp {
            continue;
        }

        // The service's own save (or a reformat with identical values)
        // must not bump the generation: adopt the fingerprint silently.
        let already_running = fs::read_to_string(&config_path)
            .ok()
            .and_then(|content| Config::load_from_str(&content).ok())
            .map(|cfg| cfg == service.snapshot().config)
            .unwrap_or(false);
        if already_running {
            debug!("config.json changed on disk but matches running config; skipping reload");
            last = Some(stable);
            continue;
        }

        match service.reload().await {
            Ok(snap) => {
                info!(
                    "config.json changed externally; reloaded (generation {})",
                    snap.generation
                );
            }
            Err(err) => {
                debug!("config.json changed externally but failed to reload: {err}");
            }
        }
        // Re-read: reload() may have rewritten the file (schema migration).
        last = file_fingerprint(&config_path);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::config_service::ConfigService;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_cfgwatch_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fingerprint_detects_content_change_only() {
        let dir = temp_dir("fp");
        let path = dir.join("config.json");
        fs::write(&path, r#"{ "cooldown_sec": 15 }"#).unwrap();
        let first = file_fingerprint(&path).unwrap();
        assert_eq!(file_fingerprint(&path).unwrap(), first);

        std::thread::sleep(Duration::from_millis(5));
        fs::write(&path, r#"{ "cooldown_sec": 16 }"#).unwrap();
        let second = file_fingerprint(&path).unwrap();
        assert_ne!(second, first);
        assert_ne!(second.content_hash, first.content_hash);

        // Same content rewritten: identical hash.
        fs::write(&path, r#"{ "cooldown_sec": 16 }"#).unwrap();
        assert_eq!(file_fingerprint(&path).unwrap().content_hash, second.content_hash);

        assert!(file_fingerprint(&dir.join("missing.json")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watcher_reloads_external_edit_and_ignores_own_save_shape() {
        let dir = temp_dir("watch");
        let cfg_path = dir.join("config.json");
        let svc = ConfigService::load_or_create(&cfg_path);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let watcher = tokio::spawn(run_config_watcher(
            svc.clone(),
            cfg_path.clone(),
            Duration::from_millis(30),
            Duration::from_millis(30),
            shutdown_rx,
        ));

        // External edit with a new value bumps the generation.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 25 }"#).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while svc.generation() < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(svc.generation(), 2);
        assert_eq!(svc.snapshot().config.cooldown_sec, 25);

        // Same values, different formatting: no generation bump.
        fs::write(
            &cfg_path,
            "{\n  \"cooldown_sec\": 25,\n  \"allowed_domains\": [\"youtube.com\", \"youtu.be\", \"nicovideo.jp\", \"tver.jp\", \"amazon.co.jp\", \"netflix.com\"]\n}",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(svc.generation(), 2);

        // Broken edit: generation unchanged, error recorded, no retry spam.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 99999 }"#).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(svc.generation(), 2);
        assert!(svc.snapshot().config_error.is_some());

        // Fixing the file reloads and clears the error.
        fs::write(&cfg_path, r#"{ "cooldown_sec": 9 }"#).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while svc.generation() < 3 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(svc.generation(), 3);
        assert_eq!(svc.snapshot().config.cooldown_sec, 9);
        assert!(svc.snapshot().config_error.is_none());

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), watcher).await;
        let _ = fs::remove_dir_all(&dir);
    }
}
