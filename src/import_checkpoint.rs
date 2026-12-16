//! Sparse checkpoints for "過去ログから履歴を作成" (past-log import).
//!
//! A real VRChat log reached 76.8 MB / ~609k lines and the import used to
//! index every line, stalling the app. The import now (a) pre-filters lines
//! by purpose and (b) leaves a sparse checkpoint (`import_checkpoints.json`,
//! next to `config.json`) every few megabytes, so a re-import resumes from
//! the last scanned byte instead of crawling the file again.
//!
//! One checkpoint per source. A checkpoint whose `completed_size` equals the
//! current file length means "this file was already fully imported" and the
//! whole file is skipped. A checkpoint whose offset no longer matches the
//! file (truncated/replaced) is discarded and the scan restarts at 0.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::json_store;

/// Schema version of `import_checkpoints.json`.
pub const IMPORT_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Maximum retained per-file checkpoints (oldest dropped first).
pub const MAX_IMPORT_CHECKPOINTS: usize = 64;

/// How many bytes are scanned between checkpoint writes ("sparse").
pub const IMPORT_CHECKPOINT_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

/// `import_checkpoints.json` lives next to `config.json`.
pub fn default_import_checkpoint_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.join("import_checkpoints.json")
        }
        _ => PathBuf::from("import_checkpoints.json"),
    }
}

/// Scan progress for one log file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportCheckpoint {
    /// Source key (OS identity, else canonical path).
    pub source_key: String,
    /// `windows` / `unix` / `path` (identity fallback).
    pub identity_kind: String,
    pub source_path: String,
    /// Byte offset just past the last fully scanned line.
    pub offset: u64,
    /// Line number at `offset`.
    pub line_number: usize,
    /// World name in effect at `offset` (so a resumed scan keeps context).
    pub world_name: Option<String>,
    /// Boundary hash at `offset`, to notice a rewritten file.
    pub boundary_hash: String,
    /// File length when this checkpoint was written.
    pub scanned_size: u64,
    /// File length when the file was fully scanned; `None` while partial.
    pub completed_size: Option<u64>,
    /// Last write time (`YYYY/MM/DD HH:MM:SS`).
    pub updated_at: Option<String>,
}

/// On-disk shape of `import_checkpoints.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportCheckpointFile {
    pub schema_version: u32,
    pub sources: Vec<ImportCheckpoint>,
}

/// In-memory checkpoint table with atomic persistence.
#[derive(Debug, Clone, Default)]
pub struct ImportCheckpointStore {
    file: ImportCheckpointFile,
}

impl ImportCheckpointStore {
    /// Loads `path`; a missing or corrupt file yields an empty store.
    pub fn load(path: &Path) -> Self {
        let mut store = match json_store::load_json::<ImportCheckpointFile>(path) {
            Some(file) => Self { file },
            None => Self::default(),
        };
        if store.file.schema_version == 0 {
            store.file.schema_version = IMPORT_CHECKPOINT_SCHEMA_VERSION;
        }
        store
    }

    pub fn get(&self, source_key: &str) -> Option<&ImportCheckpoint> {
        self.file
            .sources
            .iter()
            .find(|c| c.source_key == source_key)
    }

    /// Inserts or replaces the checkpoint and trims old sources.
    pub fn upsert(&mut self, checkpoint: ImportCheckpoint) {
        self.file
            .sources
            .retain(|c| c.source_key != checkpoint.source_key);
        self.file.sources.push(checkpoint);
        while self.file.sources.len() > MAX_IMPORT_CHECKPOINTS {
            self.file.sources.remove(0);
        }
    }

    /// Atomically writes the table to `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        json_store::save_json_atomic(path, &self.file)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.file.sources.len()
    }

    #[cfg(test)]
    pub fn as_file(&self) -> &ImportCheckpointFile {
        &self.file
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_import_cp_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_and_trims_old_sources() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("import_checkpoints.json");

        let mut store = ImportCheckpointStore::load(&path);
        assert!(store.get("src").is_none());

        let checkpoint = ImportCheckpoint {
            source_key: "src".to_string(),
            identity_kind: "unix".to_string(),
            source_path: "/logs/a.txt".to_string(),
            offset: 4096,
            line_number: 120,
            world_name: Some("世界".to_string()),
            boundary_hash: "deadbeef:0100".to_string(),
            scanned_size: 8192,
            completed_size: None,
            updated_at: Some("2026/12/16 10:00:00".to_string()),
        };
        store.upsert(checkpoint.clone());
        store.save(&path).unwrap();

        let loaded = ImportCheckpointStore::load(&path);
        assert_eq!(loaded.get("src"), Some(&checkpoint));
        assert_eq!(
            loaded.as_file().schema_version,
            IMPORT_CHECKPOINT_SCHEMA_VERSION
        );

        for i in 0..MAX_IMPORT_CHECKPOINTS + 3 {
            let mut cp = checkpoint.clone();
            cp.source_key = format!("s{i}");
            store.upsert(cp);
        }
        assert_eq!(store.len(), MAX_IMPORT_CHECKPOINTS);
        assert!(store.get("s0").is_none());

        // Corrupt file: empty store, file kept.
        fs::write(&path, "{oops").unwrap();
        assert!(ImportCheckpointStore::load(&path).get("s3").is_none());
        assert!(path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_sits_next_to_config() {
        assert_eq!(
            default_import_checkpoint_path(Path::new("/app/config.json")),
            PathBuf::from("/app/import_checkpoints.json")
        );
        assert_eq!(
            default_import_checkpoint_path(Path::new("config.json")),
            PathBuf::from("import_checkpoints.json")
        );
    }
}
