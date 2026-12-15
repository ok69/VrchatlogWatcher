/// Controls muting/unmuting the browser's audio output on Windows via WASAPI.
///
/// On non-Windows platforms, operations are safe no-ops returning `0`.
pub struct BrowserAudioController {
    target_process_names: Vec<String>,
    last_applied_mute: Option<bool>,
}

impl BrowserAudioController {
    pub fn new(browser_command: &str) -> Self {
        let target_process_names = resolve_target_browser_names(browser_command);
        Self {
            target_process_names,
            last_applied_mute: None,
        }
    }

    /// Re-derives target process names from a new `browser_command`
    /// (hot reload, DESIGN.md §7.2). The last applied mute state is kept,
    /// so a browser muted before the change is still restored on shutdown.
    pub fn update_browser_command(&mut self, browser_command: &str) {
        self.target_process_names = resolve_target_browser_names(browser_command);
    }

    /// Sets the mute state on all matching browser audio sessions.
    /// Returns the number of updated audio sessions.
    pub fn set_muted(&mut self, muted: bool) -> Result<usize, String> {
        let updated = apply_browser_mute(&self.target_process_names, muted)?;
        self.last_applied_mute = Some(muted);
        Ok(updated)
    }

    pub fn last_applied_mute(&self) -> Option<bool> {
        self.last_applied_mute
    }

    pub fn target_process_names(&self) -> &[String] {
        &self.target_process_names
    }
}

const KNOWN_BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "floorp.exe",
    "waterfox.exe",
    "zen.exe",
    "arc.exe",
];

fn extract_exe_name(path_str: &str) -> Option<String> {
    let trimmed = path_str.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed
        .rsplit(['\\', '/'])
        .next()
        .map(|s| s.to_ascii_lowercase())?;
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn resolve_target_browser_names(browser_command: &str) -> Vec<String> {
    if let Some(explicit) = extract_exe_name(browser_command) {
        return vec![explicit];
    }

    let mut names = Vec::new();

    #[cfg(windows)]
    if let Some(default_exe) = query_default_https_browser_exe() {
        if !default_exe.contains("launchwinapp") {
            names.push(default_exe);
        }
    }

    for &known in KNOWN_BROWSER_EXES {
        if !names.iter().any(|n| n == known) {
            names.push(known.to_string());
        }
    }

    names
}

#[cfg(windows)]
fn query_default_https_browser_exe() -> Option<String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_NONE, ASSOCSTR_EXECUTABLE};

    let assoc: Vec<u16> = "https\0".encode_utf16().collect();
    let mut len: u32 = 0;

    unsafe {
        let _ = AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            PCWSTR(assoc.as_ptr()),
            PCWSTR::null(),
            PWSTR::null(),
            &mut len,
        );
        if len == 0 || len > 4096 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let hr = AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            PCWSTR(assoc.as_ptr()),
            PCWSTR::null(),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        if hr.is_err() {
            return None;
        }
        let actual_len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path = String::from_utf16_lossy(&buf[..actual_len]);
        extract_exe_name(&path)
    }
}

#[cfg(windows)]
fn apply_browser_mute(target_names: &[String], muted: bool) -> Result<usize, String> {
    use windows::core::Interface;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::Audio::{
        eRender, IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice,
        IMMDeviceCollection, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = if init_hr.is_ok() {
            true
        } else if init_hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("CoInitializeEx failed: {init_hr:?}"));
        };
        let _com_guard = ComGuard(should_uninit);

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;

        let collection: IMMDeviceCollection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;

        let device_count = collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?;

        let mut updated_sessions = 0usize;

        for dev_idx in 0..device_count {
            let Ok(device): Result<IMMDevice, _> = collection.Item(dev_idx) else {
                continue;
            };
            let Ok(manager): Result<IAudioSessionManager2, _> = device.Activate(CLSCTX_ALL, None)
            else {
                continue;
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> =
                manager.GetSessionEnumerator()
            else {
                continue;
            };
            let Ok(session_count) = session_enum.GetCount() else {
                continue;
            };

            for sess_idx in 0..session_count {
                let Ok(control) = session_enum.GetSession(sess_idx) else {
                    continue;
                };
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = control2.GetProcessId() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                let Some(proc_name) = get_process_exe_name(pid) else {
                    continue;
                };
                if !target_names.iter().any(|t| t == &proc_name) {
                    continue;
                }

                let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                if volume.SetMute(muted, std::ptr::null()).is_ok() {
                    updated_sessions += 1;
                }
            }
        }

        Ok(updated_sessions)
    }
}

#[cfg(windows)]
fn get_process_exe_name(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let _guard = HandleGuard(handle);

        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .ok()?;

        let path = String::from_utf16_lossy(&buf[..len as usize]);
        extract_exe_name(&path)
    }
}

#[cfg(not(windows))]
fn apply_browser_mute(_target_names: &[String], _muted: bool) -> Result<usize, String> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_lowercase_exe_name_from_windows_and_unix_paths() {
        assert_eq!(
            extract_exe_name(r#""C:\Program Files\Google\Chrome\Application\chrome.exe""#),
            Some("chrome.exe".to_string())
        );
        assert_eq!(
            extract_exe_name("/usr/bin/firefox"),
            Some("firefox".to_string())
        );
        assert_eq!(extract_exe_name(""), None);
    }

    #[test]
    fn explicit_browser_command_overrides_default_list() {
        let names = resolve_target_browser_names(r"C:\Tools\MyBrowser.EXE");
        assert_eq!(names, vec!["mybrowser.exe".to_string()]);
    }

    #[test]
    fn update_browser_command_recomputes_targets_keeping_mute_state() {
        let mut ctrl = BrowserAudioController::new(r"C:\Tools\MyBrowser.EXE");
        assert_eq!(ctrl.target_process_names(), ["mybrowser.exe"]);
        // set_muted is a no-op returning 0 off Windows but records state.
        assert_eq!(ctrl.set_muted(true).unwrap(), 0);
        assert_eq!(ctrl.last_applied_mute(), Some(true));

        ctrl.update_browser_command(r"C:\Tools\Other.EXE");
        assert_eq!(ctrl.target_process_names(), ["other.exe"]);
        assert_eq!(ctrl.last_applied_mute(), Some(true));
    }
}
