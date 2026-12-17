use super::*;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::STGM_READ;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::SLGP_RAWPATH;

pub(super) const ROOT: &str = r"Software\Classes\vrchatlogwatcher-notify";
pub(super) const LABEL: &str = "URL:VrchatlogWatcher notification";
const KEYS: [&str; 4] = ["", r"\shell", r"\shell\open", r"\shell\open\command"];
const FOREIGN: &str = "Unrecognized notification registration. Left unchanged.";

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { let _ = RegCloseKey(self.0); }
    }
}

impl Key {
    fn open(suffix: &str) -> Result<Option<Self>, String> {
        let path = to_wide(&format!("{ROOT}{suffix}"));
        let mut key = HKEY::default();
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), 0, KEY_READ, &mut key) };
        if status == ERROR_FILE_NOT_FOUND { return Ok(None); }
        status.ok().map_err(|e| e.to_string())?;
        Ok(Some(Self(key)))
    }

    // Refuse the entire operation if any extra subkey or value is present.
    fn check_counts(&self, children: u32, values: u32) -> Result<(), String> {
        let (mut c, mut v) = (0,0);
        unsafe {
            RegQueryInfoKeyW(self.0, windows::core::PWSTR::null(), None, None, Some(&mut c), None, None, Some(&mut v), None, None, None, None)
                .ok().map_err(|e| e.to_string())?;
        }
        if (c,v) != (children,values) { return Err(FOREIGN.into()); }
        Ok(())
    }

    fn string(&self, name: &str) -> Result<String, String> {
        let name = to_wide(name);
        let mut buf = vec![0u16; 32768];
        let mut bytes = (buf.len()*2) as u32;
        let mut ty = REG_VALUE_TYPE::default();
        unsafe {
            RegQueryValueExW(self.0, PCWSTR(name.as_ptr()), None, Some(&mut ty), Some(buf.as_mut_ptr().cast()), Some(&mut bytes))
                .ok().map_err(|e| e.to_string())?;
        }
        if ty != REG_SZ || bytes < 2 || bytes % 2 != 0 { return Err(FOREIGN.into()); }
        let data = &buf[..bytes as usize/2];
        if data.last()!=Some(&0) || data[..data.len()-1].contains(&0) { return Err(FOREIGN.into()); }
        String::from_utf16(&data[..data.len()-1]).map_err(|_| FOREIGN.into())
    }
}

// Old releases did not store an owner marker. Require the matching shortcut
// as independent evidence, even when the old executable no longer exists.
fn matches_link(path: &Path, target: &str) -> windows::core::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    let file: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 32768];
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?.Load(PCWSTR(file.as_ptr()), STGM_READ)?;
        let id = link.cast::<IPropertyStore>()?.GetValue(&PKEY_AppUserModel_ID)?;
        link.GetArguments(&mut buf)?;
        if id.to_string() != APP_USER_MODEL_ID || buf[0] != 0 { return Ok(false); }
        link.GetDescription(&mut buf)?;
        if !buf.starts_with(&to_wide("VrchatlogWatcher")) { return Ok(false); }
        link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
        Ok(buf.starts_with(&to_wide(target)))
    }
}

pub(super) fn owned(exe: &Path, link: &Path) -> Result<bool, String> {
    let Some(root) = Key::open("")? else {
        return match std::fs::symlink_metadata(link) {
            Err(e) if e.kind()==std::io::ErrorKind::NotFound => Ok(false),
            _ => Err(FOREIGN.into()),
        };
    };
    root.check_counts(1,2)?;
    if root.string("")? != LABEL || !root.string("URL Protocol")?.is_empty() { return Err(FOREIGN.into()); }
    for suffix in &KEYS[1..3] {
        Key::open(suffix)?.ok_or(FOREIGN)?.check_counts(1,0)?;
    }
    let key = Key::open(KEYS[3])?.ok_or(FOREIGN)?;
    key.check_counts(0,1)?;
    let cmd = key.string("")?;
    let target = cmd.strip_prefix('"').and_then(|s| s.strip_suffix(r#"" --notification "%1""#)).ok_or(FOREIGN)?;
    let old = Path::new(target);
    if !old.is_absolute() || target.contains('"') || old.file_name()!=exe.file_name()
        || (old != exe && old.try_exists().map_err(|e|e.to_string())?)
        || !std::fs::symlink_metadata(link).map_err(|e|e.to_string())?.is_file()
        || !matches_link(link,target).map_err(|e|e.to_string())? {
        return Err(FOREIGN.into());
    }
    Ok(true)
}

pub fn unregister() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e|e.to_string())?;
    let link = shortcut_path()?;
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().map_err(|e|e.to_string())?; }
    let result = owned(&exe,&link);
    unsafe { CoUninitialize(); }
    if !result? { return Ok(()); }
    // Never delete a subtree. Only remove the four verified keys, leaf first.
    for suffix in KEYS.iter().rev() {
        let path = to_wide(&format!("{ROOT}{suffix}"));
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())).ok().map_err(|e|e.to_string())?; }
    }
    std::fs::remove_file(link).map_err(|e|e.to_string())
}
