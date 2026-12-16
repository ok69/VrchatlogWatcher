//! Recovery copies for stores that start empty after a parse error.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde::de::DeserializeOwned;

/// Never replace unreadable data. Save corrupt bytes before the atomic
/// replacement, including when the file was damaged after startup.
pub fn preserve_corrupt<T: DeserializeOwned>(path: &Path) -> io::Result<()> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if serde_json::from_slice::<T>(&bytes).is_ok() {
        return Ok(());
    }
    for index in 0.. {
        let mut name = path.as_os_str().to_owned();
        name.push(".corrupt");
        if index > 0 {
            name.push(format!(".{index}"));
        }
        let mut backup = match OpenOptions::new().write(true).create_new(true).open(&name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        backup.write_all(&bytes)?;
        backup.sync_all()?;
        tracing::warn!("Preserved corrupt data at {}", Path::new(&name).display());
        return Ok(());
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_keeps_previous_copy_and_non_utf8_bytes() {
        let dir = std::env::temp_dir().join(format!("vrc_recovery_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("store.json");
        fs::write(&path, b"{}").unwrap();
        preserve_corrupt::<Vec<u8>>(&path).unwrap();
        fs::write(&path, [0xff]).unwrap();
        preserve_corrupt::<Vec<u8>>(&path).unwrap();
        assert_eq!(fs::read(dir.join("store.json.corrupt")).unwrap(), b"{}");
        assert_eq!(fs::read(dir.join("store.json.corrupt.1")).unwrap(), [0xff]);
        assert_eq!(fs::read(path).unwrap(), [0xff]);
        let _ = fs::remove_dir_all(dir);
    }
}
