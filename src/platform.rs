//! Windows-only process plumbing (DESIGN.md §3.1): hiding the console on
//! a normal launch, and the per-user named mutex that prevents a second
//! instance. On Linux both are no-ops / always succeed so the normal
//! console workflow is unchanged.

/// Hides the console window on Windows when the user did not ask for
/// `--console`. Uses `FreeConsole` (detaches this process; a terminal the
/// user launched us from keeps running) rather than hiding the shared
/// console window. No-op on Linux.
pub fn hide_console_if_needed() {
    #[cfg(windows)]
    {
        unsafe {
            use windows::Win32::System::Console::FreeConsole;
            let _ = FreeConsole();
        }
    }
}

/// Guard holding the single-instance mutex. Dropped at process exit,
/// releasing the mutex.
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    _handle: windows::Win32::Foundation::HANDLE,
}

impl SingleInstanceGuard {
    /// Tries to become the single running instance. Returns `None` when
    /// another instance already holds the mutex.
    pub fn try_acquire() -> Option<Self> {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{CloseHandle, GetLastError};
            use windows::Win32::System::Threading::CreateMutexW;
            use windows::Win32::Foundation::ERROR_ALREADY_EXISTS;

            // `Local\` is per logon session, i.e. per user on the machine.
            let name: Vec<u16> = "Local\\VrchatlogWatcherSingleInstance\0"
                .encode_utf16()
                .collect();
            unsafe {
                match CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr())) {
                    Ok(handle) => {
                        if GetLastError() == ERROR_ALREADY_EXISTS {
                            let _ = CloseHandle(handle);
                            None
                        } else {
                            Some(Self { _handle: handle })
                        }
                    }
                    Err(_) => None,
                }
            }
        }
        #[cfg(not(windows))]
        {
            Some(Self {})
        }
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self._handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_acquire_succeeds() {
        // On Linux the stub always succeeds; on Windows this checks the
        // mutex can be created (a second acquire in the same process would
        // legitimately report "already exists" there, so only one acquire
        // is asserted here).
        assert!(SingleInstanceGuard::try_acquire().is_some());
    }
}
