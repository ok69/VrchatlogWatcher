use std::collections::HashSet;

/// Controls muting/unmuting the browser's audio output on Windows via WASAPI.
///
/// On non-Windows platforms, operations are safe no-ops returning `0`.
pub struct BrowserAudioController {
    target_process_names: Vec<String>,
    last_applied_mute: Option<bool>,
    sessions: SessionPolicy,
}

impl BrowserAudioController {
    pub fn new(browser_command: &str) -> Self {
        let target_process_names = resolve_target_browser_names(browser_command);
        Self {
            target_process_names,
            last_applied_mute: None,
            sessions: SessionPolicy::default(),
        }
    }

    pub fn update_browser_command(&mut self, browser_command: &str) {
        self.target_process_names = resolve_target_browser_names(browser_command);
    }

    /// Start an attempt: follow-up passes touch only newly seen instances.
    pub fn set_muted(&mut self, muted: bool) -> Result<usize, String> {
        if muted {
            self.sessions.seen.clear();
        }
        self.scan(muted)
    }

    pub fn recheck(&mut self) -> Result<usize, String> {
        self.scan(true)
    }

    fn scan(&mut self, muted: bool) -> Result<usize, String> {
        let matched = apply_browser_mute(&self.target_process_names, muted, &mut self.sessions)?;
        self.last_applied_mute = if matched > 0 { Some(muted) } else { None };
        Ok(matched)
    }

    pub fn has_owned_sessions(&self) -> bool { !self.sessions.owned.is_empty() }

    pub fn last_applied_mute(&self) -> Option<bool> {
        self.last_applied_mute
    }

    pub fn target_process_names(&self) -> &[String] {
        &self.target_process_names
    }
}

#[derive(Default)]
struct SessionPolicy {
    seen: HashSet<String>,
    owned: HashSet<String>,
}

impl SessionPolicy {
    #[cfg(any(windows, test))]
    fn visit(&mut self, id: String, current: bool, muted: bool, apply: impl FnOnce(bool) -> bool) {
        if muted {
            if self.seen.insert(id.clone()) && !current && apply(true) {
                self.owned.insert(id);
            }
        } else if self.owned.contains(&id) && (!current || apply(false)) {
            self.owned.remove(&id);
        }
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
    let command = browser_command.trim();
    if !command.is_empty() {
        // Match the same executable the launcher uses, not its arguments.
        // An invalid explicit command must not broaden the mute target list.
        return crate::browser::split_command(command)
            .and_then(|(program, _)| extract_exe_name(&program))
            .into_iter()
            .collect();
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
fn apply_browser_mute(target_names: &[String], muted: bool, sessions: &mut SessionPolicy) -> Result<usize, String> {
    use windows::core::Interface;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::Audio::{
        eRender, IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice,
        IMMDeviceCollection, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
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

        let mut matched_sessions = 0usize;
        let mut enumerated = HashSet::new();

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
                if muted && !target_names.iter().any(|t| t == &proc_name) {
                    continue;
                }

                let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                let Ok(identifier) = control2.GetSessionInstanceIdentifier() else { continue };
                let id = identifier.to_string();
                CoTaskMemFree(Some(identifier.0.cast()));
                let Ok(id) = id else { continue };
                enumerated.insert(id.clone());
                if !muted && !sessions.owned.contains(&id) { continue; }
                let Ok(current) = volume.GetMute() else { continue };
                matched_sessions += 1;
                sessions.visit(id, current.as_bool(), muted, |new_state|
                    volume.SetMute(new_state, std::ptr::null()).is_ok());
            }
        }
        if !muted {
            sessions.owned.retain(|id| enumerated.contains(id));
            sessions.seen.clear();
        }

        Ok(matched_sessions)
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
fn apply_browser_mute(_target_names: &[String], _muted: bool, sessions: &mut SessionPolicy) -> Result<usize, String> {
    sessions.owned.clear();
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
    fn quoted_browser_command_with_profile_resolves_only_program() {
        assert_eq!(
            resolve_target_browser_names(r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory=Default"#),
            ["chrome.exe"]
        );
    }

    #[test]
    fn bare_browser_command_with_flag_resolves_only_program() {
        assert_eq!(resolve_target_browser_names("chrome.exe --new-window"), ["chrome.exe"]);
    }

    #[test]
    fn profile_path_argument_is_not_an_audio_target() {
        assert_eq!(
            resolve_target_browser_names(r#""C:\Tools\Chrome.EXE" --user-data-dir="D:\Disposable\Watcher Profile""#),
            ["chrome.exe"]
        );
        assert_eq!(
            resolve_target_browser_names("'C:/Tools/My Browser.exe' --new-window"),
            ["my browser.exe"]
        );
    }

    #[test]
    fn malformed_explicit_command_does_not_target_default_browsers() {
        for command in [r#""C:\unclosed.exe"#, r#"chrome.exe "--unclosed"#, r#""""#, "'' --flag", r"C:\Tools\"] {
            assert!(resolve_target_browser_names(command).is_empty(), "{command:?}");
        }
    }

    #[test]
    fn blank_command_keeps_default_browser_targets() {
        for command in ["", " \t\n"] {
            let names = resolve_target_browser_names(command);
            assert!(KNOWN_BROWSER_EXES.iter().all(|known| names.iter().any(|name| name == known)));
        }
    }

    #[test]
    fn update_browser_command_recomputes_targets_without_claiming_empty_sessions() {
        let mut ctrl = BrowserAudioController::new(r"C:\Tools\MyBrowser.EXE");
        assert_eq!(ctrl.target_process_names(), ["mybrowser.exe"]);
        // With no matching session, do not claim that the browser was muted.
        assert_eq!(ctrl.set_muted(true).unwrap(), 0);
        assert_eq!(ctrl.last_applied_mute(), None);

        ctrl.update_browser_command(r#""C:\Tools\Other.EXE" --profile-directory=Default"#);
        assert_eq!(ctrl.target_process_names(), ["other.exe"]);
        assert_eq!(ctrl.last_applied_mute(), None);
    }
    #[test]
    fn rechecks_respect_manual_unmute_and_restore_only_owned_sessions() {
        let mut p = SessionPolicy::default();
        let mut operations = Vec::new();
        for (id, current, mute) in [
            ("initially-muted", true, true),
            ("manual", false, true),
            ("manual", false, true),  // User changed it after the first pass.
            ("new", false, true),
            ("initially-muted", true, false),
            ("manual", false, false),
            ("new", true, false),
        ] {
            p.visit(id.into(), current, mute, |m| { operations.push((id, m)); true });
        }
        assert_eq!(operations, [("manual", true), ("new", true), ("new", false)]);
        assert!(p.owned.is_empty());
    }

}
