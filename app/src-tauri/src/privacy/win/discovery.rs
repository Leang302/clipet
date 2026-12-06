//! Finding and identifying windows ("WindowDiscoveryService"). Every call
//! here is safe from any thread and never sends a message to another app's
//! window without a timeout (a hung app must not hang Clipet).

use super::super::geometry::Rect;
use super::super::session::{Target, WindowIdentity};
use super::super::targets::{self, WindowFacts};
use super::super::{RunningApp, WindowChoice};
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassLongPtrW, GetClassNameW,
    GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HICON, ICON_SMALL2, InternalGetWindowText,
    IsIconic, IsWindow, IsWindowVisible, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_GETICON, WS_CHILD,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{BOOL, PWSTR};

pub fn to_isize(h: HWND) -> isize {
    h.0 as isize
}

pub fn hwnd(v: isize) -> HWND {
    HWND(v as *mut c_void)
}

pub fn rect_of(r: &RECT) -> Rect {
    Rect::from_ltrb(r.left, r.top, r.right, r.bottom)
}

pub fn title(h: HWND) -> String {
    let mut buf = [0u16; 512];
    // InternalGetWindowText reads the cached title without messaging the
    // window, so a hung app can't block us.
    let n = unsafe { InternalGetWindowText(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn window_rect(h: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(h, &mut r) }.ok()?;
    Some(rect_of(&r))
}

/// The visible frame (without Windows 10/11's invisible resize borders).
pub fn frame_bounds(h: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut c_void, size_of::<RECT>() as u32)
    };
    match ok {
        Ok(()) => Some(rect_of(&r)).filter(|r| !r.is_empty()),
        Err(_) => window_rect(h),
    }
}

/// Cloaked windows are "shown" but not drawn: other virtual desktops,
/// suspended UWP apps.
pub fn is_cloaked(h: HWND) -> bool {
    let mut v: u32 = 0;
    unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut _ as *mut c_void, 4) }.is_ok() && v != 0
}

pub fn ex_style(h: HWND) -> u32 {
    unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 }
}

pub fn is_topmost(h: HWND) -> bool {
    ex_style(h) & WS_EX_TOPMOST.0 != 0
}

pub fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

/// Is the window currently on screen at all (not minimized, hidden, cloaked)?
pub fn is_showing(h: HWND) -> bool {
    (unsafe { IsWindow(Some(h)).as_bool() && IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }) && !is_cloaked(h)
}

/// An open handle to a process. Holding it keeps Windows from reusing its
/// process id, so "same pid + handle still alive" really is the same process.
pub struct Process {
    pub handle: HANDLE,
    pub started: u64,
    pub exe: String,
}

impl Process {
    pub fn open(pid: u32) -> Option<Process> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid).ok()?;
            let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            if GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u).is_err() {
                let _ = CloseHandle(handle);
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_err() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Process {
                handle,
                started: ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64,
                exe: String::from_utf16_lossy(&buf[..len as usize]),
            })
        }
    }

    pub fn exited(&self) -> bool {
        // WAIT_OBJECT_0 == 0: the process has ended.
        unsafe { WaitForSingleObject(self.handle, 0) }.0 == 0
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

pub fn facts_ok(h: HWND, purpose: targets::Purpose) -> bool {
    let style = unsafe { GetWindowLongPtrW(h, GWL_STYLE) as u32 };
    let ex = ex_style(h);
    let title = title(h);
    let class = class_name(h);
    let frame = frame_bounds(h).unwrap_or(Rect::new(0, 0, 0, 0));
    let owner = unsafe { GetWindow(h, GW_OWNER) }.map(|o| !o.is_invalid()).unwrap_or(false);
    let f = WindowFacts {
        visible: unsafe { IsWindowVisible(h).as_bool() },
        iconic: unsafe { IsIconic(h).as_bool() },
        cloaked: is_cloaked(h),
        tool_window: ex & WS_EX_TOOLWINDOW.0 != 0,
        app_window: ex & WS_EX_APPWINDOW.0 != 0,
        no_activate: ex & WS_EX_NOACTIVATE.0 != 0,
        has_owner: owner,
        is_child: style & WS_CHILD.0 != 0 || unsafe { GetAncestor(h, GA_ROOT) } != h,
        own_process: pid_of(h) == unsafe { GetCurrentProcessId() },
        title: &title,
        class: &class,
        width: frame.w,
        height: frame.h,
    };
    targets::eligible(&f, purpose)
}

/// Top-level windows, front to back (EnumWindows reports z-order).
pub fn top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut Vec<HWND>) };
        v.push(h);
        BOOL(1)
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Builds the identity of a window right now.
pub fn identify(h: HWND) -> Result<(WindowIdentity, Process), String> {
    if !unsafe { IsWindow(Some(h)).as_bool() } {
        return Err("That window has closed.".into());
    }
    let pid = pid_of(h);
    let p = Process::open(pid)
        .ok_or("Windows won't let Clipet identify that window's app (it may be a protected system process).")?;
    Ok((WindowIdentity { hwnd: to_isize(h), pid, process_started: p.started, exe: p.exe.clone() }, p))
}

/// Checks a stored identity against the live window and returns a fresh
/// process handle for it. A reused handle or pid fails.
pub fn revalidate(id: &WindowIdentity) -> Result<Process, String> {
    let h = hwnd(id.hwnd);
    let (now, p) = identify(h)?;
    if now.pid != id.pid || now.process_started != id.process_started {
        return Err("That window has closed.".into());
    }
    Ok(p)
}

pub fn resolve(h: isize) -> Result<Target, String> {
    let w = hwnd(h);
    if !facts_ok(w, targets::Purpose::List) {
        return Err("That window can't be protected (it's gone, hidden, or a system window).".into());
    }
    let (identity, _p) = identify(w)?;
    Ok(Target::Window { identity, title: title(w) })
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

pub fn list() -> Vec<WindowChoice> {
    top_level_windows()
        .into_iter()
        .filter(|h| facts_ok(*h, targets::Purpose::List))
        .filter_map(|h| {
            let p = Process::open(pid_of(h))?;
            Some(WindowChoice { hwnd: to_isize(h), title: title(h), app: file_name(&p.exe) })
        })
        .collect()
}

pub fn running_apps() -> Vec<RunningApp> {
    let mut out: Vec<RunningApp> = vec![];
    for h in top_level_windows() {
        if !facts_ok(h, targets::Purpose::List) {
            continue;
        }
        let Some(p) = Process::open(pid_of(h)) else { continue };
        if out.iter().any(|a| a.exe_path.eq_ignore_ascii_case(&p.exe)) {
            continue;
        }
        let name = file_name(&p.exe);
        let name = name.strip_suffix(".exe").or(name.strip_suffix(".EXE")).unwrap_or(&name).to_string();
        out.push(RunningApp { exe_path: p.exe.clone(), name });
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// The window's small icon, if it answers within 50 ms. Not owned: don't
/// destroy it.
pub fn small_icon(h: HWND) -> Option<HICON> {
    let mut result: usize = 0;
    unsafe {
        let ok = SendMessageTimeoutW(
            h,
            WM_GETICON,
            WPARAM(ICON_SMALL2 as usize),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            50,
            Some(&mut result),
        );
        if ok.0 != 0 && result != 0 {
            return Some(HICON(result as *mut c_void));
        }
        let c = GetClassLongPtrW(h, GCLP_HICONSM);
        (c != 0).then_some(HICON(c as *mut c_void))
    }
}

pub fn monitors() -> Vec<Rect> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut Vec<Rect>) };
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(m, &mut mi) }.as_bool() {
            v.push(rect_of(&mi.rcMonitor));
        }
        BOOL(1)
    }
    let mut v: Vec<Rect> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn dpi_at(x: i32, y: i32) -> u32 {
    unsafe {
        let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() { dx } else { 96 }
    }
}

pub fn system_idle_ms() -> u64 {
    let mut lii = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut lii).as_bool() {
            return 0;
        }
        GetTickCount().wrapping_sub(lii.dwTime) as u64
    }
}
