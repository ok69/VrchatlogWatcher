//! Windows task-tray residence (DESIGN.md §3.2).
//!
//! Uses the `windows` crate (0.58) directly — `Shell_NotifyIconW` plus a
//! hidden top-level window whose message loop runs on a dedicated std
//! thread, so the tokio runtime is never blocked. No extra tray crate.
//!
//! Icon states: Normal (app icon), Playing (sky blue),
//! Paused (amber), Warning (red). Left click opens the relay page;
//! right click shows the menu. `TaskbarCreated` (Explorer restart)
//! re-registers the icon.
//!
//! On non-Windows platforms this module is a stub: the pure status
//! mapping is still available (and unit-tested), but no thread is spawned.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    mpsc, Arc,
};

/// Commands the tray menu sends back to the main task. Variants are
/// constructed by the Windows tray thread only.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenRelay,
    OpenSettings,
    ToggleMonitoring,
    OpenRejected,
    OpenInfo,
    CheckUpdate,
    Quit,
}

/// Playback state as far as the tray icon cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlayback {
    Idle,
    Loading,
    Playing,
    Failed,
}

/// Everything the tray needs to pick an icon and tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayStatus {
    pub monitoring: bool,
    pub playback: TrayPlayback,
    pub warning: bool,
}

impl Default for TrayStatus {
    fn default() -> Self {
        Self {
            monitoring: true,
            playback: TrayPlayback::Idle,
            warning: false,
        }
    }
}

/// The four tray icon states (DESIGN.md §3.2). Used by the Windows tray
/// thread; unused on Linux.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Normal,
    Playing,
    Paused,
    Warning,
}

/// Pure mapping from status to icon state. Paused wins over everything
/// (the user paused deliberately); a warning (config error / playback
/// failure) wins over playing; playing/loading shows the playing icon.
// Used by the Windows tray thread; unused on Linux.
#[allow(dead_code)]
pub fn icon_state_for(status: TrayStatus) -> TrayIconState {
    if !status.monitoring {
        TrayIconState::Paused
    } else if status.warning || status.playback == TrayPlayback::Failed {
        TrayIconState::Warning
    } else if matches!(
        status.playback,
        TrayPlayback::Playing | TrayPlayback::Loading
    ) {
        TrayIconState::Playing
    } else {
        TrayIconState::Normal
    }
}

/// Tooltip text for the current status.
// Used by the Windows tray thread; unused on Linux.
#[allow(dead_code)]
pub fn tooltip_for(status: TrayStatus) -> String {
    match icon_state_for(status) {
        TrayIconState::Paused => "VrchatlogWatcher — 監視を一時停止中".to_string(),
        TrayIconState::Warning => {
            "VrchatlogWatcher — 警告あり（設定エラーまたは再生失敗）".to_string()
        }
        TrayIconState::Playing => match status.playback {
            TrayPlayback::Playing => "VrchatlogWatcher — 再生中".to_string(),
            _ => "VrchatlogWatcher — 読み込み中".to_string(),
        },
        TrayIconState::Normal => "VrchatlogWatcher — 監視中".to_string(),
    }
}

/// Spawns the tray thread on Windows and returns its join handle.
/// Returns `None` on non-Windows platforms (no tray there).
///
/// Commands travel back to main over a tokio channel (the tray thread
/// uses `blocking_send`); status updates arrive over a std channel the
/// tray thread drains with `try_recv`. `monitoring` and `rejected_count`
/// are read live when the menu is built.
pub fn spawn_tray(
    status_rx: mpsc::Receiver<TrayStatus>,
    cmd_tx: tokio::sync::mpsc::Sender<TrayCommand>,
    monitoring: Arc<AtomicBool>,
    rejected_count: Arc<AtomicUsize>,
) -> Option<std::thread::JoinHandle<()>> {
    #[cfg(windows)]
    {
        Some(tray_windows::spawn_tray_thread(
            status_rx,
            cmd_tx,
            monitoring,
            rejected_count,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = (status_rx, cmd_tx, monitoring, rejected_count);
        None
    }
}

/// Asks the tray thread to leave its message loop (called during
/// shutdown). No-op on non-Windows.
pub fn request_tray_exit() {
    #[cfg(windows)]
    tray_windows::request_exit();
}

#[cfg(windows)]
pub(crate) mod tray_windows {
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    const WM_TRAY: u32 = WM_APP + 1;
    const MENU_OPEN_RELAY: usize = 1001;
    const MENU_OPEN_SETTINGS: usize = 1002;
    const MENU_TOGGLE_MONITORING: usize = 1003;
    const MENU_OPEN_REJECTED: usize = 1004;
    const MENU_CHECK_UPDATE: usize = 1005;
    const MENU_QUIT: usize = 1006;
    const ICON_SIZE: i32 = 16;
    const APP_ICON_ID: usize = 1; // build.rs

    struct TrayContext {
        cmd_tx: tokio::sync::mpsc::Sender<TrayCommand>,
        monitoring: Arc<AtomicBool>,
        rejected_count: Arc<AtomicUsize>,
    }

    static TRAY_CTX: Mutex<Option<TrayContext>> = Mutex::new(None);
    static TRAY_THREAD_ID: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(0);
    static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(0);

    /// Colours for the four icon states (AARRGGBB).
    fn icon_color(state: TrayIconState) -> u32 {
        match state {
            TrayIconState::Normal => 0xFF22_C55E,
            TrayIconState::Playing => 0xFF38_BDF8,
            TrayIconState::Paused => 0xFFF5_9E0B,
            TrayIconState::Warning => 0xFFEF_4444,
        }
    }

    /// Builds a 16x16 filled-circle icon of `argb` via CreateIconIndirect.
    fn create_circle_icon(argb: u32) -> Option<HICON> {
        let mut color_bits = vec![0u32; (ICON_SIZE * ICON_SIZE) as usize];
        let center = ICON_SIZE / 2;
        for y in 0..ICON_SIZE {
            for x in 0..ICON_SIZE {
                let dx = x - center;
                let dy = y - center;
                if dx * dx + dy * dy <= 49 {
                    color_bits[(y * ICON_SIZE + x) as usize] = argb;
                }
            }
        }
        unsafe {
            let hbm_color: HBITMAP = CreateBitmap(
                ICON_SIZE,
                ICON_SIZE,
                1,
                32,
                Some(color_bits.as_ptr() as *const c_void),
            );
            if hbm_color.is_invalid() {
                return None;
            }
            // 1bpp mask, all zero bits = fully opaque (colour alpha decides).
            let hbm_mask: HBITMAP = CreateBitmap(ICON_SIZE, ICON_SIZE, 1, 1, None);
            if hbm_mask.is_invalid() {
                let _ = DeleteObject(hbm_color);
                return None;
            }
            let info = ICONINFO {
                fIcon: BOOL(1),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };
            let icon = CreateIconIndirect(&info).ok();
            let _ = DeleteObject(hbm_color);
            let _ = DeleteObject(hbm_mask);
            icon
        }
    }

    fn create_tray_icon(state: TrayIconState) -> Option<HICON> {
        if state == TrayIconState::Normal {
            let branded = unsafe {
                GetModuleHandleW(None).ok().and_then(|module| {
                    let instance: HINSTANCE = module.into();
                    let resource = PCWSTR(APP_ICON_ID as *const u16);
                    LoadImageW(
                        instance,
                        resource,
                        IMAGE_ICON,
                        GetSystemMetrics(SM_CXSMICON),
                        GetSystemMetrics(SM_CYSMICON),
                        LR_DEFAULTCOLOR,
                    )
                    .ok()
                    .map(|handle| HICON(handle.0))
                })
            };
            if branded.is_some() {
                return branded;
            }
        }
        create_circle_icon(icon_color(state))
    }

    fn set_tooltip(data: &mut NOTIFYICONDATAW, text: &str) {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.truncate(127);
        wide.push(0);
        data.szTip[..wide.len()].copy_from_slice(&wide);
    }

    extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if msg == WM_TRAY {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP || mouse_msg == WM_LBUTTONDBLCLK {
                    send_command(TrayCommand::OpenRelay);
                } else if mouse_msg == WM_RBUTTONUP {
                    show_tray_menu(hwnd);
                }
                return LRESULT(0);
            }
            if msg == TASKBAR_CREATED_MSG.load(Ordering::SeqCst) && msg != 0 {
                // Explorer restarted: re-register the icon.
                add_tray_icon(hwnd);
                return LRESULT(0);
            }
            if msg == WM_DESTROY {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    fn send_command(cmd: TrayCommand) {
        if let Ok(ctx) = TRAY_CTX.lock() {
            if let Some(ctx) = ctx.as_ref() {
                let _ = ctx.cmd_tx.blocking_send(cmd);
            }
        }
    }

    fn add_tray_icon(hwnd: HWND) {
        unsafe {
            let mut data = NOTIFYICONDATAW::default();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = WM_TRAY;
            data.hIcon = create_tray_icon(TrayIconState::Normal).unwrap_or_default();
            set_tooltip(&mut data, "VrchatlogWatcher — 監視中");
            let _ = Shell_NotifyIconW(NIM_ADD, &data);
            if !data.hIcon.is_invalid() {
                let _ = DestroyIcon(data.hIcon);
            }
        }
    }

    fn show_tray_menu(hwnd: HWND) {
        unsafe {
            let (paused, rejected) = match TRAY_CTX.lock() {
                Ok(ctx) => match ctx.as_ref() {
                    Some(ctx) => (
                        !ctx.monitoring.load(Ordering::SeqCst),
                        ctx.rejected_count.load(Ordering::SeqCst),
                    ),
                    None => (false, 0),
                },
                Err(_) => (false, 0),
            };

            let menu = CreatePopupMenu().unwrap_or_default();
            if menu.is_invalid() {
                return;
            }
            let add_item = |id: usize, label: &str| {
                let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = AppendMenuW(
                    menu,
                    MF_STRING,
                    id,
                    PCWSTR(wide.as_ptr()),
                );
            };
            add_item(MENU_OPEN_RELAY, "中継ページを開く");
            add_item(MENU_OPEN_SETTINGS, "設定を開く");
            add_item(
                MENU_TOGGLE_MONITORING,
                if paused {
                    "監視を再開"
                } else {
                    "監視を一時停止"
                },
            );
            add_item(
                MENU_OPEN_REJECTED,
                &format!("拒否されたドメイン ({rejected}件)"),
            );
            add_item(MENU_CHECK_UPDATE, "更新を確認");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            add_item(MENU_QUIT, "終了");

            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);

            // With TPM_RETURNCMD the return value is the chosen item id
            // (0 when the menu was dismissed).
            let id = selected.0 as usize;
            let cmd = match id {
                MENU_OPEN_RELAY => Some(TrayCommand::OpenRelay),
                MENU_OPEN_SETTINGS => Some(TrayCommand::OpenSettings),
                MENU_TOGGLE_MONITORING => Some(TrayCommand::ToggleMonitoring),
                MENU_OPEN_REJECTED => Some(TrayCommand::OpenRejected),
                MENU_CHECK_UPDATE => Some(TrayCommand::CheckUpdate),
                MENU_QUIT => Some(TrayCommand::Quit),
                _ => None,
            };
            if let Some(cmd) = cmd {
                send_command(cmd);
            }
        }
    }

    fn modify_tray_icon(hwnd: HWND, status: TrayStatus, icons: &mut [Option<HICON>; 4]) {
        let state = icon_state_for(status);
        let idx = match state {
            TrayIconState::Normal => 0,
            TrayIconState::Playing => 1,
            TrayIconState::Paused => 2,
            TrayIconState::Warning => 3,
        };
        if icons[idx].is_none() {
            icons[idx] = create_tray_icon(state);
        }
        unsafe {
            let mut data = NOTIFYICONDATAW::default();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = WM_TRAY;
            data.hIcon = icons[idx].unwrap_or_default();
            set_tooltip(&mut data, &tooltip_for(status));
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn request_exit() {
        let tid = TRAY_THREAD_ID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn spawn_tray_thread(
        status_rx: mpsc::Receiver<TrayStatus>,
        cmd_tx: tokio::sync::mpsc::Sender<TrayCommand>,
        monitoring: Arc<AtomicBool>,
        rejected_count: Arc<AtomicUsize>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            if let Ok(mut ctx) = TRAY_CTX.lock() {
                *ctx = Some(TrayContext {
                    cmd_tx,
                    monitoring,
                    rejected_count,
                });
            }
            TRAY_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
            let taskbar_msg = unsafe {
                let name: Vec<u16> =
                    "TaskbarCreated\0".encode_utf16().collect();
                RegisterWindowMessageW(PCWSTR(name.as_ptr()))
            };
            TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::SeqCst);

            let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
            // GetModuleHandleW returns HMODULE; the window APIs want
            // HINSTANCE (convertible from HMODULE).
            let hinstance: HINSTANCE = hmodule.into();
            let class_name: Vec<u16> = "VrchatlogWatcherTray\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: WNDCLASS_STYLES(0),
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: HICON::default(),
                hCursor: HCURSOR::default(),
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                hIconSm: HICON::default(),
            };
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                tracing::error!("Failed to register tray window class");
                return;
            }

            let window_name: Vec<u16> = "VrchatlogWatcher\0".encode_utf16().collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(window_name.as_ptr()),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    hinstance,
                    None,
                )
            };
            let Ok(hwnd) = hwnd else {
                tracing::error!("Failed to create tray window");
                return;
            };

            add_tray_icon(hwnd);
            let mut icons: [Option<HICON>; 4] = [None; 4];
            let mut current_status = TrayStatus::default();
            let mut current_state = icon_state_for(current_status);

            // Message loop: pump window messages and drain status updates.
            // PeekMessage + short sleep keeps the loop responsive to the
            // channel without blocking on GetMessage.
            loop {
                while let Ok(status) = status_rx.try_recv() {
                    current_status = status;
                }
                let state = icon_state_for(current_status);
                if state != current_state {
                    modify_tray_icon(hwnd, current_status, &mut icons);
                    current_state = state;
                }

                unsafe {
                    let mut msg = MSG::default();
                    let has_message =
                        PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
                    if has_message.as_bool() {
                        if msg.message == WM_QUIT {
                            break;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }

            unsafe {
                let mut data = NOTIFYICONDATAW::default();
                data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                data.hWnd = hwnd;
                data.uID = 1;
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
                for icon in icons.iter().flatten() {
                    let _ = DestroyIcon(*icon);
                }
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_state_mapping() {
        let base = TrayStatus::default();
        assert_eq!(icon_state_for(base), TrayIconState::Normal);

        assert_eq!(
            icon_state_for(TrayStatus {
                playback: TrayPlayback::Playing,
                ..base
            }),
            TrayIconState::Playing
        );
        assert_eq!(
            icon_state_for(TrayStatus {
                playback: TrayPlayback::Loading,
                ..base
            }),
            TrayIconState::Playing
        );
        assert_eq!(
            icon_state_for(TrayStatus {
                playback: TrayPlayback::Failed,
                ..base
            }),
            TrayIconState::Warning
        );
        assert_eq!(
            icon_state_for(TrayStatus {
                warning: true,
                ..base
            }),
            TrayIconState::Warning
        );
        // Paused wins over warning and playing.
        assert_eq!(
            icon_state_for(TrayStatus {
                monitoring: false,
                warning: true,
                playback: TrayPlayback::Playing,
            }),
            TrayIconState::Paused
        );
    }

    #[test]
    fn tooltip_mentions_state() {
        assert!(tooltip_for(TrayStatus::default()).contains("監視中"));
        assert!(tooltip_for(TrayStatus {
            monitoring: false,
            ..TrayStatus::default()
        })
        .contains("一時停止"));
        assert!(tooltip_for(TrayStatus {
            playback: TrayPlayback::Playing,
            ..TrayStatus::default()
        })
        .contains("再生中"));
    }
}
