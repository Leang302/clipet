#![cfg_attr(not(windows), allow(dead_code))]
//! The exact window a paste goes back to (Windows).
//!
//! Paste on Windows used to hide the popup, wait 60 ms and send Ctrl+V to
//! whatever window Windows activated next. That is usually the window the
//! user came from, but nothing checked it: with a Chrome pop-up chat over the
//! main browser window, or any app with several windows, the keystroke could
//! land in another window, and if the window had closed it went to an
//! unrelated app.
//!
//! Now the foreground window and its focused control are captured when the
//! popup opens. Before Ctrl+V the window must still exist and belong to the
//! same process, and it must be confirmed as the foreground window. Pasting
//! is refused, with a reason, rather than sent somewhere unintended. Windows
//! (UIPI) silently drops input sent to apps running as administrator from a
//! normal app, so that case is reported instead of failing silently.

/// What was focused when the popup opened. Handles are plain identifiers,
/// valid from any thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinTarget {
    pub hwnd: isize,
    /// The control with keyboard focus in that window's thread (0: unknown).
    pub focus: isize,
    pub pid: u32,
}

/// The state of a captured target right before pasting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observed {
    pub exists: bool,
    /// The handle now belongs to the same process (handles are reused).
    pub same_process: bool,
    pub minimized: bool,
    /// The target runs elevated while Clipet does not.
    pub elevated_over_us: bool,
}

/// Why a paste was not sent. The item stays on the clipboard either way.
pub fn refusal(observed: Observed) -> Option<&'static str> {
    if !observed.exists || !observed.same_process {
        return Some("The window you were pasting into was closed. The item is on the clipboard; press Ctrl+V where you want it.");
    }
    if observed.elevated_over_us {
        return Some("That app is running as administrator, and Windows blocks other apps from typing into it. The item is on the clipboard; press Ctrl+V to paste it.");
    }
    if observed.minimized {
        return Some("The window you were pasting into was minimized. The item is on the clipboard; press Ctrl+V where you want it.");
    }
    None
}

/// Window classes of the taskbar and its tray. Opening Clipet from the tray
/// makes these the foreground window; they are never a paste destination.
pub fn is_shell_tray_class(class: &str) -> bool {
    matches!(
        class,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

#[cfg(windows)]
pub use native::{capture, describe, restore};

#[cfg(windows)]
mod native {
    use super::{Observed, WinTarget, is_shell_tray_class, refusal};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
        IsIconic, IsWindow, SetForegroundWindow,
    };

    fn hwnd(value: isize) -> HWND {
        HWND(value as *mut core::ffi::c_void)
    }

    fn window_pid(window: HWND) -> u32 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        pid
    }

    fn class_name(window: HWND) -> String {
        let mut buffer = [0u16; 128];
        let len = unsafe { GetClassNameW(window, &mut buffer) };
        String::from_utf16_lossy(&buffer[..len.max(0) as usize])
    }

    /// The control with keyboard focus in the thread that owns `window`.
    fn focused_control(window: HWND) -> isize {
        unsafe {
            let thread = GetWindowThreadProcessId(window, None);
            let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            if GetGUIThreadInfo(thread, &mut info).is_err() {
                return 0;
            }
            info.hwndFocus.0 as isize
        }
    }

    /// The foreground window, unless it is Clipet itself or the taskbar
    /// (then the previous target stays valid, as on macOS).
    pub fn capture() -> Option<WinTarget> {
        let window = unsafe { GetForegroundWindow() };
        if window.0.is_null() {
            return None;
        }
        let pid = window_pid(window);
        if pid == 0 || pid == std::process::id() || is_shell_tray_class(&class_name(window)) {
            return None;
        }
        Some(WinTarget { hwnd: window.0 as isize, focus: focused_control(window), pid })
    }

    fn token_elevated(process: HANDLE) -> Option<bool> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
            let mut elevation = TOKEN_ELEVATION::default();
            let mut returned = 0u32;
            let result = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            );
            let _ = CloseHandle(token);
            result.ok()?;
            Some(elevation.TokenIsElevated != 0)
        }
    }

    /// Whether `pid` runs elevated while Clipet does not. When Windows won't
    /// say, paste is attempted as before rather than refused.
    fn elevated_over_us(pid: u32) -> bool {
        let ours = token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false);
        if ours {
            return false;
        }
        unsafe {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(process) => {
                    let theirs = token_elevated(process);
                    let _ = CloseHandle(process);
                    theirs.unwrap_or(false)
                }
                Err(_) => false,
            }
        }
    }

    fn observe(target: &WinTarget) -> Observed {
        let window = hwnd(target.hwnd);
        let exists = unsafe { IsWindow(Some(window)) }.as_bool();
        Observed {
            exists,
            same_process: exists && window_pid(window) == target.pid,
            minimized: exists && unsafe { IsIconic(window) }.as_bool(),
            elevated_over_us: exists && elevated_over_us(target.pid),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum Handoff {
        /// Windows had already made it the foreground window.
        AlreadyForeground,
        /// It was brought back to the foreground and confirmed.
        Activated,
        /// Nothing was captured; another app's window took the foreground.
        Uncaptured,
    }

    /// Makes `target` the foreground window again and waits up to `timeout`
    /// for Windows to confirm. Clipet just received the user's Enter, so
    /// Windows lets it hand the foreground away. With no captured target, it
    /// only confirms that some other app's window is in front.
    pub fn restore(target: Option<&WinTarget>, timeout: Duration) -> Result<Handoff, String> {
        let deadline = Instant::now() + timeout;
        let Some(target) = target else {
            while Instant::now() < deadline {
                let front = unsafe { GetForegroundWindow() };
                if !front.0.is_null() && window_pid(front) != std::process::id() {
                    return Ok(Handoff::Uncaptured);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err("No app regained focus, so nothing was pasted.".to_string());
        };
        if let Some(reason) = refusal(observe(target)) {
            return Err(reason.to_string());
        }
        let window = hwnd(target.hwnd);
        if unsafe { GetForegroundWindow() } == window {
            return Ok(Handoff::AlreadyForeground);
        }
        let _ = unsafe { SetForegroundWindow(window) };
        while Instant::now() < deadline {
            if unsafe { GetForegroundWindow() } == window {
                return Ok(Handoff::Activated);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("Windows didn't return focus to the window you were pasting into, so nothing was pasted. The item is on the clipboard.".to_string())
    }

    /// One diagnostic line: the foreground window's class and whether focus
    /// is on the control captured when the popup opened. No titles or text.
    pub fn describe(target: Option<&WinTarget>) -> String {
        let front = unsafe { GetForegroundWindow() };
        let focus = focused_control(front);
        let focus_state = match target {
            Some(t) if t.focus != 0 && t.focus == focus => "same control as before",
            Some(t) if t.focus != 0 => "a different control than before",
            _ => "control unknown",
        };
        format!("foreground class {}, {focus_state}", class_name(front))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: Observed = Observed { exists: true, same_process: true, minimized: false, elevated_over_us: false };

    #[test]
    fn a_live_window_of_the_same_process_is_pasted_into() {
        assert_eq!(refusal(OK), None);
    }

    #[test]
    fn closed_or_reused_windows_are_refused() {
        assert!(refusal(Observed { exists: false, ..OK }).unwrap().contains("closed"));
        // The handle now belongs to another process: the window was closed
        // and Windows reused its handle.
        assert!(refusal(Observed { same_process: false, ..OK }).unwrap().contains("closed"));
    }

    #[test]
    fn elevated_and_minimized_targets_are_refused_with_a_reason() {
        assert!(refusal(Observed { elevated_over_us: true, ..OK }).unwrap().contains("administrator"));
        assert!(refusal(Observed { minimized: true, ..OK }).unwrap().contains("minimized"));
    }

    #[test]
    fn the_taskbar_is_never_a_paste_target() {
        assert!(is_shell_tray_class("Shell_TrayWnd"));
        assert!(is_shell_tray_class("NotifyIconOverflowWindow"));
        assert!(!is_shell_tray_class("Chrome_WidgetWin_1"));
    }
}
