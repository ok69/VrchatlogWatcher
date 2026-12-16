//! Small helpers for the JSON state files kept next to `config.json`
//! (`log_cursors.json`, `import_checkpoints.json`, ...).
//!
//! Loading never fails the caller: a missing file is simply "no state", and
//! a corrupt file is reported once and then treated the same way, so a
//! broken auxiliary file can never stop log watching. Saving is atomic
//! (temp file, flush + fsync, rename) so a crash cannot leave a half-written
//! cursor behind.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Serialize;
use tracing::warn;

/// Loads and parses `path`, returning `None` when it is missing or corrupt.
/// A corrupt file is warned about but never deleted (the user may want it).
pub fn load_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!("Failed to read {}: {err}", path.display());
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(err) => {
            warn!(
                "Failed to parse {} ({err}); ignoring the file",
                path.display()
            );
            None
        }
    }
}

/// Atomically writes `value` as pretty JSON to `path`.
pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(value)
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Sample {
        a: u64,
        b: String,
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_json_store_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_and_treats_missing_or_corrupt_as_absent() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("state.json");

        assert_eq!(load_json::<Sample>(&path), None);

        let value = Sample {
            a: 7,
            b: "テスト".to_string(),
        };
        save_json_atomic(&path, &value).unwrap();
        assert_eq!(load_json::<Sample>(&path), Some(value));
        // No temporary file is left behind.
        assert!(!path.with_extension("json.tmp").exists());

        fs::write(&path, "{not json").unwrap();
        assert_eq!(load_json::<Sample>(&path), None);
        // The corrupt file is kept for inspection.
        assert!(path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
