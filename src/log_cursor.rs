//! Persistent read cursors for log sources.
//!
//! The watcher used to seek to the end of the newest log at every startup,
//! which silently dropped URLs that VRChat wrote while the tool was not
//! running. A cursor file (`log_cursors.json`, next to `config.json`) keeps,
//! per source, the offset that was actually *committed* (handled by the
//! watcher) so the next run resumes there instead of at EOF.
//!
//! Fields per source:
//! - `read_offset`: end of the bytes read so far (may include an
//!   uncommitted trailing region while an event is still pending);
//! - `committed_offset`: resume point — the end of the last confirmed
//!   event. Only this offset is trusted on restart;
//! - `boundary_hash`: hash over the [`BOUNDARY_WINDOW`] bytes ending at
//!   `committed_offset`, used to detect a rewritten (replaced) file that
//!   has the same length or more;
//! - `snapshot_end_byte`: file length observed when the source was opened,
//!   i.e. where the catch-up region ended;
//! - `generation`: bumped when a truncation/replacement is detected;
//! - `line_number`: line count at `read_offset` (history traceability).
//!
//! A missing or corrupt cursor file is treated as "no cursors": the
//! watcher then falls back to its conservative startup behaviour.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::json_store;

/// Schema version of `log_cursors.json`.
pub const CURSOR_SCHEMA_VERSION: u32 = 1;

/// Bytes covered by the boundary hash (a rewrite before the committed
/// offset almost always touches this window).
pub const BOUNDARY_WINDOW: u64 = 256;

/// Maximum number of sources remembered. Cursors for old log files are
/// kept as diagnostics but trimmed oldest-first.
pub const MAX_CURSOR_SOURCES: usize = 64;

/// `log_cursors.json` lives next to `config.json`.
pub fn default_cursor_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("log_cursors.json"),
        _ => PathBuf::from("log_cursors.json"),
    }
}

/// Persistent state for one log source (one file × one generation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceCursor {
    /// Identity of the source: an OS file identity when available, else a
    /// canonical path (see `LogWatcher::source_key`).
    pub source_key: String,
    /// How the source is identified: `windows`, `unix`, or `path` when the
    /// OS identity was unavailable (path-based fallback).
    pub identity_kind: String,
    /// Human-readable path, for diagnostics only.
    pub source_path: String,
    /// Incremented when the file is truncated or replaced.
    pub generation: u64,
    /// Bytes read (including a pending, uncommitted tail).
    pub read_offset: u64,
    /// Resume point: end of the last committed event.
    pub committed_offset: u64,
    /// Hash of the bytes ending at `committed_offset`.
    pub boundary_hash: String,
    /// File length seen when the source was opened.
    pub snapshot_end_byte: u64,
    /// Line number at `read_offset`.
    pub line_number: u64,
    /// Last time this cursor was written (`YYYY/MM/DD HH:MM:SS`).
    pub updated_at: Option<String>,
}

/// On-disk shape of `log_cursors.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CursorFile {
    pub schema_version: u32,
    pub sources: Vec<SourceCursor>,
}

/// In-memory cursor table with atomic persistence.
#[derive(Debug, Clone, Default)]
pub struct CursorStore {
    file: CursorFile,
}

impl CursorStore {
    /// Loads `path`; a missing or corrupt file yields an empty store.
    pub fn load(path: &Path) -> Self {
        let mut store = match json_store::load_json::<CursorFile>(path) {
            Some(file) => Self { file },
            None => Self::default(),
        };
        if store.file.schema_version == 0 {
            store.file.schema_version = CURSOR_SCHEMA_VERSION;
        }
        store
    }

    pub fn is_empty(&self) -> bool {
        self.file.sources.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.file.sources.len()
    }

    /// Returns the cursor recorded for `source_key`.
    pub fn get(&self, source_key: &str) -> Option<&SourceCursor> {
        self.file
            .sources
            .iter()
            .find(|c| c.source_key == source_key)
    }

    /// Inserts or replaces the cursor for its `source_key`, moving it to
    /// the most-recent end of the table and trimming old entries.
    pub fn upsert(&mut self, cursor: SourceCursor) {
        self.file
            .sources
            .retain(|c| c.source_key != cursor.source_key);
        self.file.sources.push(cursor);
        while self.file.sources.len() > MAX_CURSOR_SOURCES {
            self.file.sources.remove(0);
        }
    }

    /// Atomically writes the table to `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        json_store::save_json_atomic(path, &self.file)
    }

    /// Borrow the raw file representation (tests/diagnostics).
    #[cfg(test)]
    pub fn as_file(&self) -> &CursorFile {
        &self.file
    }
}

/// Hashes the [`BOUNDARY_WINDOW`] bytes ending at `end` in `file` (fewer
/// bytes at the start of the file). Leaves the file position unspecified.
pub fn boundary_hash_at(file: &mut File, end: u64) -> io::Result<String> {
    let start = end.saturating_sub(BOUNDARY_WINDOW);
    let len = (end - start) as usize;
    let mut buf = vec![0u8; len];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf)?;
    Ok(boundary_hash(&buf))
}

/// Deterministic hash over a boundary window: FNV-1a plus the window
/// length. This detects accidental truncation/replacement; it is not a
/// security primitive.
pub fn boundary_hash(bytes: &[u8]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}:{:04x}", bytes.len())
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
        let dir = std::env::temp_dir().join(format!("vrchat_cursor_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cursor(key: &str, offset: u64) -> SourceCursor {
        SourceCursor {
            source_key: key.to_string(),
            identity_kind: "unix".to_string(),
            source_path: format!("/logs/{key}.txt"),
            generation: 1,
            read_offset: offset,
            committed_offset: offset,
            boundary_hash: boundary_hash(b"abc"),
            snapshot_end_byte: offset + 10,
            line_number: 3,
            updated_at: Some("2026/12/16 10:00:00".to_string()),
        }
    }

    #[test]
    fn save_and_load_round_trip_keeps_offsets_and_generation() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("log_cursors.json");
        let mut store = CursorStore::default();
        store.upsert(cursor("src-a", 123));
        store.save(&path).unwrap();

        let loaded = CursorStore::load(&path);
        let entry = loaded.get("src-a").unwrap();
        assert_eq!(entry.read_offset, 123);
        assert_eq!(entry.committed_offset, 123);
        assert_eq!(entry.generation, 1);
        assert_eq!(entry.snapshot_end_byte, 133);
        assert_eq!(entry.line_number, 3);
        assert_eq!(loaded.as_file().schema_version, CURSOR_SCHEMA_VERSION);

        // A missing file is an empty store, not an error.
        assert!(CursorStore::load(&dir.join("absent.json")).is_empty());
        // A corrupt file is ignored (and kept on disk).
        fs::write(&path, "not json").unwrap();
        assert!(CursorStore::load(&path).is_empty());
        assert!(path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_replaces_and_trims_oldest_sources() {
        let mut store = CursorStore::default();
        store.upsert(cursor("a", 1));
        store.upsert(cursor("b", 2));
        assert_eq!(store.len(), 2);

        store.upsert(cursor("a", 99));
        assert_eq!(store.len(), 2);
        assert_eq!(store.get("a").unwrap().committed_offset, 99);
        // The updated entry moved to the end.
        assert_eq!(store.as_file().sources.last().unwrap().source_key, "a");

        for i in 0..MAX_CURSOR_SOURCES + 5 {
            store.upsert(cursor(&format!("s{i}"), i as u64));
        }
        assert_eq!(store.len(), MAX_CURSOR_SOURCES);
        assert!(store.get("s0").is_none());
        assert!(store.get(&format!("s{}", MAX_CURSOR_SOURCES + 4)).is_some());
    }

    #[test]
    fn boundary_hash_depends_on_bytes_and_length() {
        assert_eq!(boundary_hash(b"abc"), boundary_hash(b"abc"));
        assert_ne!(boundary_hash(b"abc"), boundary_hash(b"abd"));
        // Same FNV value but a different window length must not collide.
        assert_ne!(boundary_hash(b"a"), boundary_hash(b"a\0"));
        assert!(boundary_hash(b"abc").ends_with(":0003"));
        assert!(boundary_hash(b"").ends_with(":0000"));
        assert_eq!(default_cursor_path(Path::new("/app/config.json")), PathBuf::from("/app/log_cursors.json"));
    }
}
