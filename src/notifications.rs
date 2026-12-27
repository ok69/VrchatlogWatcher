//! Windows toast notifications (DESIGN.md §6).
//!
//! Only state changes with action value are notified; each kind can be
//! switched off in `config.notifications`, and the same kind+target is
//! not repeated within `min_interval_sec`.
//!
//! Implementation (§19): the `windows` crate is used directly — WinRT
//! `ToastNotificationManager` with an explicit AppUserModelID, plus a
//! Start Menu shortcut carrying the same AUMID so the toast is delivered
//! under the app's identity and a click can launch the app. No extra
//! notification crate was needed; see the Stage 2 report for the
//! comparison conclusion.
//!
//! Windows dispatches clicks via a per-user protocol. Only the five
//! fixed tab names are accepted. The existing single-instance path
//! handles both running and cold launches.
//!
//! Toasts never block the log watcher: the send runs on a blocking
//! thread (COM needs its own apartment), and any failure is only logged
//! and reflected in the tray state. On Linux the platform send is a
//! no-op that logs the notification text.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(not(windows))]
use tracing::info;

#[cfg(windows)]
use tracing::warn;

use crate::config::NotificationSettings;

/// AppUserModelID for toasts and the Start Menu shortcut (Windows).
pub const APP_USER_MODEL_ID: &str = "VrchatlogWatcher";

/// Kinds of notification (DESIGN.md §6.1). The dedup key is kind+target,
/// e.g. (`RejectedDomain`, host) or (`PlaybackFailed`, url).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationKind {
    VideoChanged,
    PlaybackFailed,
    RejectedDomain,
    /// Stage 4 wires the update checker to this kind.
    UpdateAvailable,
    MonitoringError,
}

impl NotificationKind {
    /// Whether this kind is enabled in the notification settings.
    pub fn enabled_in(&self, settings: &NotificationSettings) -> bool {
        match self {
            Self::VideoChanged => settings.video_changed,
            Self::PlaybackFailed => settings.playback_failed,
            Self::RejectedDomain => settings.rejected_domain,
            Self::UpdateAvailable => settings.update_available,
            Self::MonitoringError => settings.monitoring_error,
        }
    }

    /// Management-UI tab a click on this notification should open.
    pub fn tab(&self) -> &'static str {
        match self {
            Self::VideoChanged => "playback",
            Self::PlaybackFailed => "history",
            Self::RejectedDomain => "rejected",
            Self::UpdateAvailable => "info",
            Self::MonitoringError => "settings",
        }
    }

    /// Command-line argument carried by the toast `launch` attribute.
    pub fn launch_arg(&self) -> String {
        format!("toast:{}", self.tab())
    }

    /// Privacy-safe generic body used when `show_title` is OFF (§6):
    /// no title, URL, or domain is shown.
    pub fn generic_body(&self) -> &'static str {
        match self {
            Self::VideoChanged => "動画が切り替わりました",
            Self::PlaybackFailed => "動画の再生に失敗しました",
            Self::RejectedDomain => "許可されていないドメインの動画を検出しました",
            Self::UpdateAvailable => "新しいバージョンがあります",
            Self::MonitoringError => "監視でエラーが発生しました",
        }
    }
}

/// Rendered toast text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastContent {
    pub title: String,
    pub body: String,
}

/// Builds the toast title/body for a kind. With `show_title` ON the
/// caller-supplied detail is shown; with it OFF only the generic wording
/// is used, so no title, URL, or domain leaks into the notification.
pub fn build_toast_text(
    kind: NotificationKind,
    show_title: bool,
    title: &str,
    body: &str,
) -> ToastContent {
    if show_title {
        ToastContent {
            title: title.to_string(),
            body: body.to_string(),
        }
    } else {
        ToastContent {
            title: APP_USER_MODEL_ID.to_string(),
            body: kind.generic_body().to_string(),
        }
    }
}

/// Whether a notification may be sent now: the master switch and the
/// per-kind switch must be on, and the same kind+target must not have
/// been sent within `min_interval_sec` (0 disables the interval check).
pub fn should_notify(
    kind: NotificationKind,
    target_key: &str,
    settings: &NotificationSettings,
    last_sent: &HashMap<(NotificationKind, String), Instant>,
    now: Instant,
) -> bool {
    if !settings.enabled || !kind.enabled_in(settings) {
        return false;
    }
    if let Some(&last) = last_sent.get(&(kind, target_key.to_string())) {
        let interval = Duration::from_secs(settings.min_interval_sec);
        if now.saturating_duration_since(last) < interval {
            return false;
        }
    }
    true
}

/// Escapes text for inclusion in toast XML (element content and the
/// `launch` attribute alike). Used by the Windows toast sender (and by
/// tests on Linux).
#[allow(dead_code)]
pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Builds the toast XML payload (`ToastGeneric`, protocol activation
/// with the given `launch` argument). Used by the Windows toast sender
/// (and by tests on Linux).
#[allow(dead_code)]
pub fn toast_xml(title: &str, body: &str, launch_arg: &str) -> String {
    format!(
        "<toast launch=\"{}\" activationType=\"protocol\"><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        format!("vrchatlogwatcher-notify:{}", parse_toast_arg(launch_arg).expect("internal toast tab")),
        escape_xml(title),
        escape_xml(body)
    )
}

/// Parses a `toast:<tab>` command-line argument (from a notification
/// click) into the management-UI tab to open. Returns `None` for
/// anything else.
pub fn parse_toast_arg(arg: &str) -> Option<&str> {
    let tab = arg
        .strip_prefix("toast:")
        .or_else(|| arg.strip_prefix("vrchatlogwatcher-notify:"))?;
    match tab {
        "playback" | "history" | "rejected" | "settings" | "info" => Some(tab),
        _ => None,
    }
}

/// Deduplicating notification sender. Cheap to clone; the dedup map is
/// shared, so all call sites suppress each other's repeats.
///
/// Disabled notifiers still record dedup timestamps without invoking WinRT.
/// This keeps tests off the desktop and lets monitoring continue if MTA
/// initialization fails.
#[derive(Debug)]
pub struct Notifier {
    last_sent: Mutex<HashMap<(NotificationKind, String), Instant>>,
    send_enabled: bool,
}

impl Default for Notifier {
    fn default() -> Self {
        Self {
            last_sent: Mutex::new(HashMap::new()),
            send_enabled: !cfg!(test),
        }
    }
}

impl Notifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// A notifier that records dedup timestamps but never touches the OS
    /// notification path.
    pub fn disabled() -> Self {
        Self {
            send_enabled: false,
            ..Self::default()
        }
    }

    /// Sends the notification unless settings or the dedup interval say
    /// otherwise. Never blocks the caller: the platform send runs on a
    /// background thread (Windows) or is a log line (Linux).
    pub async fn notify(
        &self,
        settings: &NotificationSettings,
        kind: NotificationKind,
        target_key: &str,
        title: &str,
        body: &str,
    ) {
        let now = Instant::now();
        {
            let mut last = self.last_sent.lock().expect("notifier lock");
            if !should_notify(kind, target_key, settings, &last, now) {
                return;
            }
            last.insert((kind, target_key.to_string()), now);
        }
        if !self.send_enabled {
            // Test notifier: dedup is recorded above, but no OS toast.
            return;
        }
        let content = build_toast_text(kind, settings.show_title, title, body);
        let launch = kind.launch_arg();
        if cfg!(windows) && use_ovrt(settings, kind) {
            let target_key = target_key.to_string();
            tokio::spawn(async move {
                match send_ovrt_to(OVRT_ENDPOINT, OVRT_TIMEOUT).await {
                    OvrtDelivery::Confirmed => tracing::info!("OVR Toolkit HUD notification confirmed"),
                    // The handshake failed before a message could be sent.
                    OvrtDelivery::Unavailable => {
                        tracing::debug!("OVR Toolkit unavailable; using desktop notification");
                        send_toast_async(kind, &target_key, content, launch);
                    }
                    // The HUD may already have been rendered. Never resend or
                    // duplicate it through the desktop notification path.
                    OvrtDelivery::Unconfirmed => tracing::warn!("OVR Toolkit HUD delivery unconfirmed; not retried"),
                }
            });
        } else {
            send_toast_async(kind, target_key, content, launch);
        }
    }
}

const OVRT_ENDPOINT: &str = "ws://127.0.0.1:11450/api";
const OVRT_TIMEOUT: Duration = Duration::from_secs(2);

fn use_ovrt(settings: &NotificationSettings, kind: NotificationKind) -> bool {
    settings.enabled && settings.playback_failed && settings.ovr_toolkit_playback_failed
        && kind == NotificationKind::PlaybackFailed
}

/// Only the generic failure message is sent to the optional local HUD.
/// The API accepts a JSON string inside its outer JSON object. A tiny
/// transparent PNG is supplied for its icon field (text-only notice).
fn ovrt_payload() -> String {
    let inner = serde_json::json!({
        "title": APP_USER_MODEL_ID,
        "body": NotificationKind::PlaybackFailed.generic_body(),
        "icon": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aZ1sAAAAASUVORK5CYII="
    });
    serde_json::json!({"messageType": "SendNotification", "json": inner.to_string()}).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OvrtDelivery {
    Unavailable,
    Confirmed,
    Unconfirmed,
}

async fn send_ovrt_to(endpoint: &str, limit: Duration) -> OvrtDelivery {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let Ok(mut request) = endpoint.into_client_request() else {
        return OvrtDelivery::Unavailable;
    };
    request.headers_mut().insert("user-agent",
        "VrchatlogWatcher/OVRToolkit".parse().expect("constant header"));
    let Ok(Ok((mut ws, _))) =
        tokio::time::timeout(limit, tokio_tungstenite::connect_async(request)).await
    else {
        return OvrtDelivery::Unavailable;
    };
    let ack = tokio::time::timeout(limit, async {
        ws.send(Message::Text(ovrt_payload().into())).await.ok()?;
        while let Some(Ok(message)) = ws.next().await {
            match message {
                Message::Text(text) => return Some(text == "Success"),
                Message::Close(_) => return None,
                _ => {}
            }
        }
        None
    }).await;
    match ack {
        Ok(Some(true)) => OvrtDelivery::Confirmed,
        _ => OvrtDelivery::Unconfirmed,
    }
}

/// Hands the toast to the platform without blocking the caller.
fn send_toast_async(
    kind: NotificationKind,
    target_key: &str,
    content: ToastContent,
    launch_arg: String,
) {
    #[cfg(windows)]
    {
        let target_key = target_key.to_string();
        tokio::task::spawn_blocking(move || {
            if let Err(err) =
                toast_windows::send_toast_sync(&content.title, &content.body, &launch_arg)
            {
                warn!("Failed to send {kind:?} toast for {target_key}: {err}");
            }
        });
    }
    #[cfg(not(windows))]
    {
        // Linux has no toast target: log only, never block the watcher.
        let _ = launch_arg;
        info!(
            "Toast ({kind:?} / {target_key}): {} — {}",
            content.title, content.body
        );
    }
}

/// Registers the app for toasts on Windows: sets the explicit
/// AppUserModelID for this process and (re)creates the Start Menu
/// shortcut carrying the same AUMID, so toasts are delivered under the
/// app's identity and clicks can launch it. Best effort — failures are
/// logged and toasts simply degrade to log lines. No-op on Linux.
pub fn ensure_toast_registration() {
    #[cfg(windows)]
    toast_windows::ensure_toast_registration();
}

#[cfg(windows)]
pub(crate) mod toast_windows {
    use std::path::{Path, PathBuf};

    use windows::core::{HSTRING, Interface, PCWSTR, PROPVARIANT};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoDecrementMTAUsage, CoIncrementMTAUsage, CoInitializeEx,
        CoTaskMemAlloc, CoUninitialize, CO_MTA_USAGE_COOKIE,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, IPersistFile,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::{
        IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

    use super::*;
    use tracing::warn;

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Builds a `VT_LPWSTR` PROPVARIANT holding `value`, allocated with
    /// `CoTaskMemAlloc` so `PropVariantClear` (run by the `PROPVARIANT`
    /// drop) frees it. `windows` 0.58 only binds the `*Vector` variant of
    /// `InitPropVariantFromString`, so this is built by hand.
    fn propvariant_lpstr(value: &str) -> Result<PROPVARIANT, String> {
        let wide = to_wide(value);
        let bytes = wide.len() * std::mem::size_of::<u16>();
        let ptr = unsafe { CoTaskMemAlloc(bytes) } as *mut u16;
        if ptr.is_null() {
            return Err("CoTaskMemAlloc failed".to_string());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let mut raw: windows::core::imp::PROPVARIANT = std::mem::zeroed();
            raw.Anonymous.Anonymous.vt = VT_LPWSTR.0;
            raw.Anonymous.Anonymous.Anonymous.pwszVal = ptr;
            Ok(PROPVARIANT::from_raw(raw))
        }
    }

    /// Path of the Start Menu shortcut that carries the AUMID.
    fn shortcut_path() -> Result<PathBuf, String> {
        let appdata = std::env::var_os("APPDATA").ok_or("APPDATA is not set")?;
        Ok(PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("VrchatlogWatcher.lnk"))
    }

    /// (Re)creates the Start Menu shortcut pointing at the current exe,
    /// with the AppUserModelID property set. Rewriting every launch keeps
    /// the target fresh if the exe moved.
    fn create_shortcut(exe: &Path, lnk: &Path) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;

        let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let lnk_wide: Vec<u16> = lnk.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let desc_wide = to_wide("VrchatlogWatcher");
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(ShellLink): {e}"))?;
            link.SetPath(PCWSTR(exe_wide.as_ptr()))
                .map_err(|e| format!("IShellLink::SetPath: {e}"))?;
            link.SetDescription(PCWSTR(desc_wide.as_ptr()))
                .map_err(|e| format!("IShellLink::SetDescription: {e}"))?;
            let store: IPropertyStore = link
                .cast()
                .map_err(|e| format!("IShellLink -> IPropertyStore: {e}"))?;
            let pv = propvariant_lpstr(APP_USER_MODEL_ID)?;
            store
                .SetValue(&PKEY_AppUserModel_ID, &pv)
                .map_err(|e| format!("IPropertyStore::SetValue: {e}"))?;
            store
                .Commit()
                .map_err(|e| format!("IPropertyStore::Commit: {e}"))?;
            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("IShellLink -> IPersistFile: {e}"))?;
            persist
                .Save(PCWSTR(lnk_wide.as_ptr()), false)
                .map_err(|e| format!("IPersistFile::Save: {e}"))?;
            Ok(())
        }
    }

    mod registration;
    pub use registration::unregister;

    // A shortcut with an AUMID alone does not forward foreground
    // activation arguments to an unpackaged Win32 executable.
    fn register_protocol(exe: &Path) -> Result<(), String> {
        use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};

        fn write(key: &str, name: &str, value: &str) -> Result<(), String> {
            let key = to_wide(key);
            let name = to_wide(name);
            let data = to_wide(value);
            // All strings are NUL terminated and live through this synchronous call.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(key.as_ptr()),
                    PCWSTR(name.as_ptr()),
                    REG_SZ.0,
                    Some(data.as_ptr().cast()),
                    (data.len() * 2) as u32,
                )
                .ok()
                .map_err(|e| e.to_string())
            }
        }

        let key = registration::ROOT;
        let path = exe.to_str().ok_or("Invalid notification executable path")?;
        write(
            &format!(r"{key}\shell\open\command"),
            "",
            &format!(r#""{path}" --notification "%1""#),
        )?;
        write(key, "", registration::LABEL)?;
        write(key, "URL Protocol", "")
    }

    pub fn ensure_toast_registration() {
        let aumid_wide = to_wide(APP_USER_MODEL_ID);
        if let Err(err) = unsafe {
            SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid_wide.as_ptr()))
        } {
            warn!("Could not set explicit AppUserModelID: {err}");
        }
        match shortcut_path() {
            Ok(lnk) => {
                if let Some(parent) = lnk.parent() {
                    if let Err(err) = std::fs::create_dir_all(parent) {
                        warn!("Could not create Start Menu Programs folder: {err}");
                        return;
                    }
                }
                match std::env::current_exe() {
                    Ok(exe) => {
                        // COM for the shortcut APIs (STA here; the toast
                        // send uses MTA on its own thread).
                        let hr =
                            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                        let initialized = hr.is_ok();
                        let result = registration::owned(&exe, &lnk).and_then(|_| {
                            register_protocol(&exe)?;
                            create_shortcut(&exe, &lnk)
                        });
                        if initialized {
                            unsafe { CoUninitialize() };
                        }
                        if let Err(err) = result {
                            warn!("Could not register notifications: {err}");
                        }
                    }
                    Err(err) => warn!("Could not resolve exe path for toast shortcut: {err}"),
                }
            }
            Err(err) => warn!("Could not resolve Start Menu shortcut path: {err}"),
        }
    }

    /// windows-core caches agile WinRT factories across calls. A worker's
    /// CoUninitialize must not tear down the last MTA between two toasts.
    pub struct ToastMta(CO_MTA_USAGE_COOKIE);

    impl ToastMta {
        pub fn acquire() -> Option<Self> {
            // SAFETY: every successful increment is paired with one decrement in Drop.
            match unsafe { CoIncrementMTAUsage() } {
                Ok(cookie) => Some(Self(cookie)),
                Err(err) => {
                    warn!("Windows notifications disabled: could not initialize the MTA: {err}");
                    None
                }
            }
        }
    }

    impl Drop for ToastMta {
        fn drop(&mut self) {
            // SAFETY: this guard owns the cookie returned by CoIncrementMTAUsage.
            if let Err(err) = unsafe { CoDecrementMTAUsage(self.0) } {
                warn!("Could not release the toast MTA: {err}");
            }
        }
    }

    /// Sends one toast on the calling thread. The caller runs this on a
    /// blocking thread: WinRT needs a COM apartment, and the tokio
    /// runtime threads are not initialized for COM.
    pub fn send_toast_sync(title: &str, body: &str, launch_arg: &str) -> Result<(), String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            hr.ok().map_err(|err| format!("CoInitializeEx: {err}"))?;
            let result = send_toast_inner(title, body, launch_arg);
            CoUninitialize();
            result
        }
    }

    fn send_toast_inner(title: &str, body: &str, launch_arg: &str) -> Result<(), String> {
        let xml = toast_xml(title, body, launch_arg);
        let doc = XmlDocument::new().map_err(|e| format!("XmlDocument::new: {e}"))?;
        doc.LoadXml(&HSTRING::from(xml.as_str()))
            .map_err(|e| format!("XmlDocument::LoadXml: {e}"))?;
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(
            &HSTRING::from(APP_USER_MODEL_ID),
        )
        .map_err(|e| format!("CreateToastNotifierWithId: {e}"))?;
        let toast = ToastNotification::CreateToastNotification(&doc)
            .map_err(|e| format!("CreateToastNotification: {e}"))?;
        notifier
            .Show(&toast)
            .map_err(|e| format!("ToastNotifier::Show: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> NotificationSettings {
        NotificationSettings::default()
    }

    #[test]
    fn ovrt_preference_is_opt_in_and_only_for_playback_failures() {
        let mut s = settings();
        assert!(!s.ovr_toolkit_playback_failed);
        assert!(!use_ovrt(&s, NotificationKind::PlaybackFailed));
        s.ovr_toolkit_playback_failed = true;
        assert!(use_ovrt(&s, NotificationKind::PlaybackFailed));
        for kind in [NotificationKind::VideoChanged, NotificationKind::RejectedDomain,
                     NotificationKind::UpdateAvailable, NotificationKind::MonitoringError] {
            assert!(!use_ovrt(&s, kind));
        }
        s.playback_failed = false;
        assert!(!use_ovrt(&s, NotificationKind::PlaybackFailed));
        s.playback_failed = true;
        s.enabled = false;
        assert!(!use_ovrt(&s, NotificationKind::PlaybackFailed));
        let old: NotificationSettings = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(!old.ovr_toolkit_playback_failed);
    }

    #[test]
    fn ovrt_payload_matches_verified_protocol_without_url_or_title() {
        let outer: serde_json::Value = serde_json::from_str(&ovrt_payload()).unwrap();
        assert_eq!(outer["messageType"], "SendNotification");
        let inner: serde_json::Value = serde_json::from_str(outer["json"].as_str().unwrap()).unwrap();
        assert_eq!(inner["title"], APP_USER_MODEL_ID);
        assert_eq!(inner["body"], NotificationKind::PlaybackFailed.generic_body());
        assert!(inner["icon"].is_string());
        assert_eq!(inner.as_object().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn ovrt_transport_accepts_success_reply_once() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = ws.next().await.unwrap().unwrap();
            assert_eq!(request, Message::Text(ovrt_payload().into()));
            ws.send(Message::Text("Success".into())).await.unwrap();
        });
        assert_eq!(send_ovrt_to(&url, Duration::from_secs(1)).await, OvrtDelivery::Confirmed);
        server.await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires the installed, running OVR Toolkit; sends a real HUD notification"]
    async fn ovrt_live_hud_smoke() {
        assert_eq!(send_ovrt_to(OVRT_ENDPOINT, OVRT_TIMEOUT).await, OvrtDelivery::Confirmed);
    }

    #[tokio::test]
    async fn ovrt_connection_failure_allows_desktop_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api", listener.local_addr().unwrap());
        drop(listener);
        assert_eq!(send_ovrt_to(&url, Duration::from_millis(200)).await, OvrtDelivery::Unavailable);
    }

    #[tokio::test]
    async fn ovrt_after_send_without_ack_is_not_retried_or_fallback() {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_text());
            // Connection ended after accepting the message, but before acknowledgement.
        });
        assert_eq!(send_ovrt_to(&url, Duration::from_secs(1)).await, OvrtDelivery::Unconfirmed);
        server.await.unwrap();
    }

    #[test]
    fn kind_switches_follow_settings() {
        let mut s = settings();
        assert!(NotificationKind::PlaybackFailed.enabled_in(&s));
        assert!(NotificationKind::RejectedDomain.enabled_in(&s));
        assert!(NotificationKind::MonitoringError.enabled_in(&s));
        assert!(NotificationKind::UpdateAvailable.enabled_in(&s));
        assert!(!NotificationKind::VideoChanged.enabled_in(&s));
        s.playback_failed = false;
        assert!(!NotificationKind::PlaybackFailed.enabled_in(&s));
        // The master switch is enforced by `should_notify`, not by the
        // per-kind check: with it off, nothing is sent even for an
        // otherwise-enabled kind.
        let mut off = s.clone();
        off.enabled = false;
        off.playback_failed = true;
        assert!(!should_notify(
            NotificationKind::PlaybackFailed,
            "example.com",
            &off,
            &HashMap::new(),
            Instant::now()
        ));
    }

    #[test]
    fn tabs_and_launch_args_cover_every_kind() {
        assert_eq!(NotificationKind::VideoChanged.tab(), "playback");
        assert_eq!(NotificationKind::PlaybackFailed.tab(), "history");
        assert_eq!(NotificationKind::RejectedDomain.tab(), "rejected");
        assert_eq!(NotificationKind::UpdateAvailable.tab(), "info");
        assert_eq!(NotificationKind::MonitoringError.tab(), "settings");
        for kind in [
            NotificationKind::VideoChanged,
            NotificationKind::PlaybackFailed,
            NotificationKind::RejectedDomain,
            NotificationKind::UpdateAvailable,
            NotificationKind::MonitoringError,
        ] {
            let uri = format!("vrchatlogwatcher-notify:{}", kind.tab());
            assert_eq!(parse_toast_arg(&uri), Some(kind.tab()));
            assert!(toast_xml("", "", &kind.launch_arg()).contains(&uri));
            assert_eq!(kind.launch_arg(), format!("toast:{}", kind.tab()));
            assert_eq!(parse_toast_arg(&kind.launch_arg()), Some(kind.tab()));
        }
        assert_eq!(parse_toast_arg("toast:rejected"), Some("rejected"));
        assert_eq!(parse_toast_arg("toast:bogus"), None);
        assert_eq!(parse_toast_arg("--open-settings"), None);
        assert_eq!(parse_toast_arg(""), None);
    }

    #[test]
    fn should_notify_gates_on_settings_and_dedups_per_kind_and_target() {
        let s = settings();
        let t0 = Instant::now();
        let mut last: HashMap<(NotificationKind, String), Instant> = HashMap::new();

        // First sighting of a kind+target is allowed.
        assert!(should_notify(
            NotificationKind::RejectedDomain,
            "example.com",
            &s,
            &last,
            t0
        ));
        last.insert(
            (NotificationKind::RejectedDomain, "example.com".to_string()),
            t0,
        );
        // Same kind+target within the interval is suppressed.
        assert!(!should_notify(
            NotificationKind::RejectedDomain,
            "example.com",
            &s,
            &last,
            t0 + Duration::from_secs(59)
        ));
        // After the interval it is allowed again.
        assert!(should_notify(
            NotificationKind::RejectedDomain,
            "example.com",
            &s,
            &last,
            t0 + Duration::from_secs(60)
        ));
        // A different target of the same kind is independent.
        assert!(should_notify(
            NotificationKind::RejectedDomain,
            "other.org",
            &s,
            &last,
            t0 + Duration::from_secs(1)
        ));
        // A different kind for the same target is independent.
        assert!(should_notify(
            NotificationKind::PlaybackFailed,
            "example.com",
            &s,
            &last,
            t0 + Duration::from_secs(1)
        ));
        // Disabled kind / master switch blocks.
        let mut off = s.clone();
        off.rejected_domain = false;
        assert!(!should_notify(
            NotificationKind::RejectedDomain,
            "new.org",
            &off,
            &last,
            t0
        ));
        off = s.clone();
        off.enabled = false;
        assert!(!should_notify(
            NotificationKind::RejectedDomain,
            "new.org",
            &off,
            &last,
            t0
        ));
        // video_changed is OFF by default.
        assert!(!should_notify(
            NotificationKind::VideoChanged,
            "https://youtu.be/x",
            &s,
            &last,
            t0
        ));
        // min_interval_sec 0 disables the interval check.
        let mut zero = s.clone();
        zero.min_interval_sec = 0;
        assert!(should_notify(
            NotificationKind::RejectedDomain,
            "example.com",
            &zero,
            &last,
            t0
        ));
    }

    #[test]
    fn toast_text_hides_details_when_show_title_is_off() {
        let shown = build_toast_text(
            NotificationKind::RejectedDomain,
            true,
            "拒否ドメインを検出: example.com",
            "example.com の動画 URL を検出しました（3件）",
        );
        assert_eq!(shown.title, "拒否ドメインを検出: example.com");
        assert!(shown.body.contains("example.com"));

        let hidden = build_toast_text(
            NotificationKind::RejectedDomain,
            false,
            "拒否ドメインを検出: example.com",
            "example.com の動画 URL を検出しました（3件）",
        );
        assert_eq!(hidden.title, "VrchatlogWatcher");
        assert_eq!(hidden.body, "許可されていないドメインの動画を検出しました");
        assert!(!hidden.body.contains("example.com"));

        assert_eq!(
            build_toast_text(NotificationKind::VideoChanged, false, "t", "b").body,
            "動画が切り替わりました"
        );
        assert_eq!(
            build_toast_text(NotificationKind::PlaybackFailed, false, "t", "b").body,
            "動画の再生に失敗しました"
        );
        assert_eq!(
            build_toast_text(NotificationKind::MonitoringError, false, "t", "b").body,
            "監視でエラーが発生しました"
        );
        assert_eq!(
            build_toast_text(NotificationKind::UpdateAvailable, false, "t", "b").body,
            "新しいバージョンがあります"
        );
    }

    #[test]
    fn toast_xml_escapes_and_carries_launch_arg() {
        let xml = toast_xml("A & <B>", "say \"hi\" 'yo'", "toast:rejected");
        assert!(xml.contains("<text>A &amp; &lt;B&gt;</text>"));
        assert!(xml.contains("<text>say &quot;hi&quot; &apos;yo&apos;</text>"));
        assert!(xml.contains("launch=\"vrchatlogwatcher-notify:rejected\""));
        assert!(xml.contains("activationType=\"protocol\""));
        assert!(xml.contains("template=\"ToastGeneric\""));
        assert!(!xml.contains("& <"));
    }

    #[tokio::test]
    async fn notifier_dedups_repeated_calls() {
        // Disabled notifier: dedup is recorded, but no real OS toast is
        // fired (on Windows that would be a live WinRT call from a test).
        let notifier = Notifier::disabled();
        let s = settings();
        // First call records the timestamp.
        notifier
            .notify(
                &s,
                NotificationKind::RejectedDomain,
                "example.com",
                "拒否ドメインを検出: example.com",
                "example.com の動画 URL を検出しました",
            )
            .await;
        let last = notifier.last_sent.lock().unwrap();
        assert_eq!(last.len(), 1);
        assert!(last.contains_key(&(
            NotificationKind::RejectedDomain,
            "example.com".to_string()
        )));
    }
}
