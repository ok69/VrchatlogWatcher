//! OS-level file identity (DESIGN: source identity).
//!
//! A log file must not be identified by its path alone: VRChat rotates logs,
//! tools copy files around, and a file can be deleted and recreated at the
//! same path. The OS knows the difference:
//!
//! - Windows: volume serial number + file index (`GetFileInformationByHandle`)
//! - Unix: device + inode (`MetadataExt`)
//!
//! The identity is rendered as a stable string used as the cursor key
//! (`win:<volume>:<file-id>` / `unix:<dev>:<ino>`). When the OS cannot
//! provide an identity (exotic filesystems, permission problems), callers
//! must not guess: [`source_key_for_file`] logs a warning and falls back to
//! a canonical-path key.

use std::fs::File;
use std::path::Path;

use tracing::warn;

use crate::log_watcher::open_shared_read;

/// Identity of one file as reported by the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileIdentity {
    /// Volume serial number + 64-bit file index.
    #[cfg_attr(not(windows), allow(dead_code))]
    Windows { volume: u64, file_id: u64 },
    /// Device number + inode number.
    #[cfg_attr(windows, allow(dead_code))]
    Unix { dev: u64, ino: u64 },
}

impl FileIdentity {
    /// Reads the identity of an already-open file. Returns `None` when the
    /// OS does not expose one.
    pub fn of_file(file: &File) -> Option<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            };

            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let handle = HANDLE(file.as_raw_handle() as _);
            if unsafe { GetFileInformationByHandle(handle, &mut info) }.is_err() {
                return None;
            }
            let file_id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            Some(Self::Windows {
                volume: u64::from(info.dwVolumeSerialNumber),
                file_id,
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let meta = file.metadata().ok()?;
            Some(Self::Unix {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = file;
            None
        }
    }

    /// Stable string form used as the cursor key.
    pub fn key(&self) -> String {
        match self {
            Self::Windows { volume, file_id } => format!("win:{volume:x}:{file_id:x}"),
            Self::Unix { dev, ino } => format!("unix:{dev:x}:{ino:x}"),
        }
    }

    /// Short platform label persisted for diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Windows { .. } => "windows",
            Self::Unix { .. } => "unix",
        }
    }
}

/// Reads the identity of `path` by opening it with the shared-read flags
/// used for log files. `None` when the file cannot be opened or the OS does
/// not expose an identity.
pub fn identity_of_path(path: &Path) -> Option<FileIdentity> {
    let file = open_shared_read(path).ok()?;
    FileIdentity::of_file(&file)
}

/// Path-based fallback key (canonicalized when possible).
pub fn path_key(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!("path:{}", canonical.display())
}

/// Builds the source key for an open log file: the OS identity when
/// available, else the canonical path. The fallback is never silent.
#[allow(dead_code)] // also used by tests before a source is opened
pub fn source_key_for_file(file: &File, path: &Path) -> String {
    match FileIdentity::of_file(file) {
        Some(identity) => identity.key(),
        None => {
            warn!(
                "Could not determine the OS identity of {}; falling back to a path-based source key",
                path.display()
            );
            path_key(path)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_file_identity_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn identity_distinguishes_files_and_survives_hard_links() {
        let dir = temp_dir("identity");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"alpha\n").unwrap();
        let mut f = fs::OpenOptions::new().append(true).open(&a).unwrap();
        f.write_all(b"more\n").unwrap();
        f.flush().unwrap();

        let id_a = identity_of_path(&a).expect("identity for a regular file");
        let id_b = identity_of_path(&b);
        assert!(id_b.is_none(), "a missing file has no identity");
        assert_eq!(id_a, identity_of_path(&a).unwrap());
        assert!(matches!(id_a, FileIdentity::Unix { .. }) || matches!(id_a, FileIdentity::Windows { .. }));

        // A second file at a different path has a different identity.
        fs::write(&b, b"beta\n").unwrap();
        let id_b = identity_of_path(&b).unwrap();
        assert_ne!(id_a, id_b);
        assert_ne!(id_a.key(), id_b.key());

        // A hard link (same inode) keeps the identity: the same file under
        // two paths is one source.
        let link = dir.join("link.txt");
        if fs::hard_link(&a, &link).is_ok() {
            assert_eq!(identity_of_path(&link).unwrap(), id_a);
        }

        // Recreating the path produces a new identity (a new source).
        fs::remove_file(&a).unwrap();
        fs::write(&a, b"recreated\n").unwrap();
        let recreated = identity_of_path(&a).unwrap();
        assert_ne!(recreated, id_a);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys_are_platform_tagged_and_stable() {
        let dir = temp_dir("keys");
        let path = dir.join("output_log_1.txt");
        fs::write(&path, b"x\n").unwrap();

        let file = fs::File::open(&path).unwrap();
        let key = source_key_for_file(&file, &path);
        assert!(!key.starts_with("path:"), "identity should be available: {key}");
        assert_eq!(key, source_key_for_file(&file, &path));

        let fallback = path_key(&path);
        assert!(fallback.starts_with("path:"));
        assert!(fallback.ends_with("output_log_1.txt"));

        let id = identity_of_path(&path).unwrap();
        assert!(id.key().starts_with("win:") || id.key().starts_with("unix:"));
        assert!(id.kind() == "windows" || id.kind() == "unix");

        let _ = fs::remove_dir_all(&dir);
    }
}
