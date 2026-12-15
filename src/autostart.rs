//! Automatic startup via the Windows Run key (DESIGN.md §4):
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value name
//! `VrchatlogWatcher`, quoted absolute exe path. No admin rights needed.
//!
//! Status is always read from the registry itself, never from config, so
//! an externally disabled entry is reported correctly. The pure path
//! helpers are platform-independent and unit-tested on Linux; the registry
//! calls are `cfg(windows)` only.

use std::path::Path;

/// Value name under the Run key (Windows only; the registry calls are
/// `cfg(windows)`).
#[cfg(windows)]
pub const AUTOSTART_VALUE_NAME: &str = "VrchatlogWatcher";

/// Autostart state as read from the registry (or its absence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    /// Whether a Run entry exists at all.
    pub enabled: bool,
    /// The path stored in the registry, if any (quotes stripped).
    pub registered_path: Option<String>,
    /// True when an entry exists but points at a different exe than the
    /// one currently running (exe moved/renamed since registration).
    pub path_mismatch: bool,
}

impl AutostartStatus {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            registered_path: None,
            path_mismatch: false,
        }
    }
}

/// Formats the Run-key value: the exe path wrapped in double quotes
/// (DESIGN.md §4), so paths containing spaces survive.
// Used by the Windows registry writer; unused on Linux.
#[allow(dead_code)]
pub fn format_run_value(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.display())
}

/// Extracts the exe path from a Run-key value: strips one pair of
/// surrounding quotes and any trailing arguments. Returns `None` for an
/// empty value.
// Used by the Windows registry reader; unused on Linux.
#[allow(dead_code)]
pub fn parse_run_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        // Quoted path: everything up to the closing quote.
        let end = rest.find('"').unwrap_or(rest.len());
        let path = rest[..end].trim();
        if path.is_empty() {
            None
        } else {
            Some(path.to_string())
        }
    } else {
        // Unquoted: first whitespace-separated token is the exe path.
        Some(
            trimmed
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string(),
        )
    }
}

/// Compares a registered path with the running exe path the way Windows
/// does: case-insensitive, and `/` vs `\` are interchangeable.
// Used by the Windows registry reader; unused on Linux.
#[allow(dead_code)]
pub fn paths_match(registered: &str, exe_path: &Path) -> bool {
    let normalize = |s: &str| s.replace('/', "\\").to_ascii_lowercase();
    normalize(registered) == normalize(&exe_path.display().to_string())
}

/// Builds an [`AutostartStatus`] from a raw registry value (`None` when
/// the value is absent). Pure and platform-independent.
// Used by the Windows registry reader; unused on Linux.
#[allow(dead_code)]
pub fn status_from_registered(
    registered: Option<&str>,
    exe_path: &Path,
) -> AutostartStatus {
    match registered.and_then(parse_run_value) {
        Some(path) => AutostartStatus {
            enabled: true,
            path_mismatch: !paths_match(&path, exe_path),
            registered_path: Some(path),
        },
        None => AutostartStatus::disabled(),
    }
}

/// Reads the real autostart state from the registry. On non-Windows
/// platforms autostart is unsupported and always reported disabled.
pub fn get_status(exe_path: &Path) -> AutostartStatus {
    #[cfg(windows)]
    {
        status_from_registered(read_run_value().as_deref(), exe_path)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_path;
        AutostartStatus::disabled()
    }
}

/// Enables or disables autostart for `exe_path`. Returns an error on
/// non-Windows platforms (no registry exists there).
// On Linux this is never called (the API returns 501 first); it exists so
// the Windows-only call site compiles on all platforms.
#[allow(dead_code)]
pub fn set_enabled(enabled: bool, exe_path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if enabled {
            write_run_value(&format_run_value(exe_path))
        } else {
            delete_run_value()
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, exe_path);
        Err("Automatic startup is only supported on Windows".to_string())
    }
}

#[cfg(windows)]
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Raw HKCU Run value access. `pub(crate)` so the autostart endpoint
/// test can snapshot and restore the original value (the test binary
/// must never be left registered after the test).
#[cfg(windows)]
pub(crate) fn read_run_value() -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ, REG_SZ,
    };

    unsafe {
        let key_path = wide_null(RUN_KEY_PATH);
        let value_name = wide_null(AUTOSTART_VALUE_NAME);
        let mut key = Default::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key_path.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        struct KeyGuard(windows::Win32::System::Registry::HKEY);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
        let _guard = KeyGuard(key);

        let mut value_type = REG_SZ;
        let mut byte_len: u32 = 0;
        let status = RegQueryValueExW(
            key,
            windows::core::PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut byte_len),
        );
        if status != ERROR_SUCCESS || byte_len == 0 || byte_len > 32768 {
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize + 1) / 2];
        let status = RegQueryValueExW(
            key,
            windows::core::PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let value = String::from_utf16_lossy(&buf[..len]);
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    }
}

#[cfg(windows)]
pub(crate) fn write_run_value(value: &str) -> Result<(), String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
    };

    unsafe {
        let key_path = wide_null(RUN_KEY_PATH);
        let value_name = wide_null(AUTOSTART_VALUE_NAME);
        let mut key = Default::default();
        let mut disposition = Default::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key_path.as_ptr()),
            0,
            None,
            Default::default(),
            KEY_SET_VALUE,
            None,
            &mut key,
            Some(&mut disposition),
        );
        if status != ERROR_SUCCESS {
            return Err(format!("Failed to open Run key: {status:?}"));
        }
        struct KeyGuard(windows::Win32::System::Registry::HKEY);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
        let _guard = KeyGuard(key);

        let wide = wide_null(value);
        // REG_SZ data is the UTF-16 buffer (including its null terminator)
        // as a byte slice; the length comes from the slice itself.
        let bytes: &[u8] =
            std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
        let status = RegSetValueExW(
            key,
            windows::core::PCWSTR(value_name.as_ptr()),
            0,
            REG_SZ,
            Some(bytes),
        );
        if status != ERROR_SUCCESS {
            return Err(format!("Failed to write Run value: {status:?}"));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn delete_run_value() -> Result<(), String> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY_CURRENT_USER, KEY_SET_VALUE,
    };

    unsafe {
        let key_path = wide_null(RUN_KEY_PATH);
        let value_name = wide_null(AUTOSTART_VALUE_NAME);
        let mut key = Default::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key_path.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut key,
        );
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(format!("Failed to open Run key: {status:?}"));
        }
        struct KeyGuard(windows::Win32::System::Registry::HKEY);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
        let _guard = KeyGuard(key);

        let status = RegDeleteValueW(key, windows::core::PCWSTR(value_name.as_ptr()));
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(format!("Failed to delete Run value: {status:?}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_run_value_quotes_the_path() {
        assert_eq!(
            format_run_value(Path::new(r"C:\Tools\VrchatlogWatcher\vrchat-url-relay.exe")),
            r#""C:\Tools\VrchatlogWatcher\vrchat-url-relay.exe""#
        );
    }

    #[test]
    fn parse_run_value_strips_quotes_and_args() {
        assert_eq!(
            parse_run_value(r#""C:\Program Files\App\app.exe" --console"#),
            Some(r"C:\Program Files\App\app.exe".to_string())
        );
        assert_eq!(
            parse_run_value(r"C:\Tools\app.exe"),
            Some(r"C:\Tools\app.exe".to_string())
        );
        assert_eq!(parse_run_value(""), None);
        assert_eq!(parse_run_value("   "), None);
        assert_eq!(parse_run_value(r#""""#), None);
    }

    #[test]
    fn paths_match_is_case_and_separator_insensitive() {
        let exe = Path::new(r"C:\Tools\App\vrchat-url-relay.exe");
        assert!(paths_match(r"C:\Tools\App\vrchat-url-relay.exe", exe));
        assert!(paths_match(r"c:\tools\app\VRCHAT-URL-RELAY.EXE", exe));
        assert!(paths_match("C:/Tools/App/vrchat-url-relay.exe", exe));
        assert!(!paths_match(r"D:\Tools\App\vrchat-url-relay.exe", exe));
        assert!(!paths_match(r"C:\Tools\App\other.exe", exe));
    }

    #[test]
    fn status_from_registered_detects_mismatch() {
        let exe = Path::new(r"C:\Tools\App\vrchat-url-relay.exe");
        assert_eq!(status_from_registered(None, exe), AutostartStatus::disabled());

        let ok = status_from_registered(
            Some(r#""C:\Tools\App\vrchat-url-relay.exe""#),
            exe,
        );
        assert!(ok.enabled);
        assert!(!ok.path_mismatch);
        assert_eq!(
            ok.registered_path,
            Some(r"C:\Tools\App\vrchat-url-relay.exe".to_string())
        );

        let moved = status_from_registered(Some(r#""D:\New\App.exe""#), exe);
        assert!(moved.enabled);
        assert!(moved.path_mismatch);
        assert_eq!(moved.registered_path, Some(r"D:\New\App.exe".to_string()));
    }

    #[test]
    fn format_parse_round_trip() {
        let exe = Path::new(r"C:\Program Files\VrchatlogWatcher\vrchat-url-relay.exe");
        assert_eq!(parse_run_value(&format_run_value(exe)).as_deref(), Some(exe.to_str().unwrap()));
    }
}
