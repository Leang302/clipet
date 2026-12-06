//! Picking what to protect ("RegionSelectionService" and window picking).
//!
//! One translucent, topmost window covers the whole virtual screen (every
//! monitor, negative coordinates included). Coordinates stay physical pixels
//! because the thread is Per-Monitor-V2 aware.
//!
//! * Window mode: hovering highlights the window under the pointer with its
//!   icon, title and app; click selects it, a second click (or Enter)
//!   confirms.
//! * Region mode: drag a rectangle (its size shows live); release, then click
//!   inside it (or press Enter) to confirm, or drag again to redo.
//!
//! Esc, a right-click, or switching away cancels. After confirming, the
//! surface turns fully transparent but stays the foreground window until the
//! overlay exists, so Clipet still may move keyboard focus to the overlay.

use super::super::geometry::{self, Rect};
use super::super::session::{SelectMode, Target};
use super::super::targets;
use super::discovery::{self, hwnd, to_isize};
use super::emit;
use super::overlay::draw_text;
use crate::privacy::HostEvent;
use std::cell::RefCell;
use std::sync::Once;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, InvalidateRect, PAINTSTRUCT,
    SetBkMode, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyWindow, DrawIconEx, HICON, IDC_ARROW, IDC_CROSS, IDC_HAND,
    LWA_ALPHA, LWA_COLORKEY, LoadCursorW, RegisterClassExW, SW_SHOW, SetCursor, GetForegroundWindow, SetForegroundWindow,
    SetLayeredWindowAttributes, ShowWindow, WM_ACTIVATE, WM_CLOSE, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

const CLASS: PCWSTR = w!("ClipetPrivacySelect");
const KEY: (u8, u8, u8) = (255, 0, 255);
const ALPHA: u8 = 150;
const VK_ESCAPE: usize = 0x1B;
const VK_RETURN: usize = 0x0D;

struct Candidate {
    hwnd: isize,
    frame: Rect,
    title: String,
    app: String,
    icon: Option<isize>,
}

struct Selection {
    hwnd: isize,
    mode: SelectMode,
    origin: (i32, i32),
    monitors: Vec<Rect>,
    candidates: Vec<Candidate>,
    hover: Option<usize>,
    chosen: Option<usize>,
    drag_start: Option<(i32, i32)>,
    drag_now: (i32, i32),
    region: Option<Rect>,
    cursor: (i32, i32),
    was_active: bool,
    finished: bool,
    /// The foreground window before selecting began, to give focus back.
    foreground_before: isize,
}

thread_local! {
    static SEL: RefCell<Option<Selection>> = const { RefCell::new(None) };
}

fn rgb((r, g, b): (u8, u8, u8)) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

pub fn active() -> bool {
    SEL.with(|s| s.try_borrow().map(|s| s.is_some()).unwrap_or(true))
}

pub fn start(mode: SelectMode) -> Result<(), String> {
    if active() {
        return Err("A selection is already in progress.".into());
    }
    register_class();
    let monitors = discovery::monitors();
    let vs = geometry::virtual_screen(&monitors);
    if vs.is_empty() {
        return Err("No display was found.".into());
    }
    let candidates = if mode == SelectMode::Window {
        discovery::top_level_windows()
            .into_iter()
            .filter(|h| discovery::facts_ok(*h, targets::Purpose::Pick))
            .filter_map(|h| {
                let frame = discovery::frame_bounds(h)?;
                let app = discovery::Process::open(discovery::pid_of(h))
                    .map(|p| p.exe.rsplit('\\').next().unwrap_or("").to_string())
                    .unwrap_or_default();
                Some(Candidate {
                    hwnd: to_isize(h),
                    frame,
                    title: discovery::title(h),
                    app,
                    icon: discovery::small_icon(h).map(|i| i.0 as isize),
                })
            })
            .collect()
    } else {
        vec![]
    };
    let fg_before = discovery::to_isize(unsafe { GetForegroundWindow() });
    let h = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            CLASS,
            w!("Choose what to protect — Clipet"),
            WS_POPUP,
            vs.x,
            vs.y,
            vs.w,
            vs.h,
            None,
            None,
            Some(GetModuleHandleW(None).unwrap_or_default().into()),
            None,
        )
    }
    .map_err(|e| format!("Couldn't start selecting: {e}"))?;
    SEL.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            *s = Some(Selection {
                hwnd: to_isize(h),
                mode,
                origin: (vs.x, vs.y),
                monitors,
                candidates,
                hover: None,
                chosen: None,
                drag_start: None,
                drag_now: (0, 0),
                region: None,
                cursor: (vs.x + vs.w / 2, vs.y + vs.h / 2),
                was_active: false,
                finished: false,
                foreground_before: fg_before,
            });
        }
    });
    unsafe {
        let off = BOOL(1);
        let _ = DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED, &off as *const _ as *const std::ffi::c_void, 4);
        let _ = SetLayeredWindowAttributes(h, rgb(KEY), ALPHA, LWA_ALPHA | LWA_COLORKEY);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = SetForegroundWindow(h);
        let _ = SetFocus(Some(h));
    }
    Ok(())
}

/// Removes the surface (after the overlay exists, or on any failure path).
pub fn end() {
    let h = SEL.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.take()).map(|s| s.hwnd));
    if let Some(h) = h {
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd(h));
        }
    }
}

/// The confirmed selection is going to be protected: become invisible but
/// stay in the foreground until `end`.
fn finish(result: Option<Result<Target, String>>) {
    let h = SEL.with(|s| {
        let mut s = s.try_borrow_mut().ok()?;
        let sel = s.as_mut()?;
        sel.finished = true;
        Some(sel.hwnd)
    });
    if let Some(h) = h {
        unsafe {
            let _ = ReleaseCapture();
            let _ = SetLayeredWindowAttributes(hwnd(h), rgb(KEY), 0, LWA_ALPHA);
        }
    }
    let cancelled = result.is_none();
    emit(HostEvent::SelectionDone(result));
    if cancelled {
        end();
    }
}

fn point(lp: LPARAM, origin: (i32, i32)) -> (i32, i32) {
    let x = (lp.0 & 0xFFFF) as i16 as i32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
    (x + origin.0, y + origin.1)
}

enum Act {
    None,
    Redraw,
    Capture,
    Confirm(Option<Result<Target, String>>),
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let act = SEL.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else { return Act::None };
        let Some(sel) = s.as_mut() else { return Act::None };
        if sel.finished || sel.hwnd != to_isize(h) {
            return Act::None;
        }
        match msg {
            WM_MOUSEMOVE => {
                let p = point(lp, sel.origin);
                sel.cursor = p;
                match sel.mode {
                    SelectMode::Window => {
                        let hover = sel.candidates.iter().position(|c| c.frame.contains(p));
                        if hover != sel.hover {
                            sel.hover = hover;
                            return Act::Redraw;
                        }
                        Act::None
                    }
                    SelectMode::Region => {
                        sel.drag_now = p;
                        Act::Redraw
                    }
                }
            }
            WM_LBUTTONDOWN => {
                let p = point(lp, sel.origin);
                match sel.mode {
                    SelectMode::Window => {
                        let hit = sel.candidates.iter().position(|c| c.frame.contains(p));
                        if let Some(i) = hit.filter(|i| Some(*i) == sel.chosen) {
                            let c = &sel.candidates[i];
                            return Act::Confirm(Some(discovery::resolve(c.hwnd)));
                        }
                        sel.chosen = hit;
                        Act::Redraw
                    }
                    SelectMode::Region => {
                        if let Some(r) = sel.region.filter(|r| r.contains(p)) {
                            return Act::Confirm(Some(Ok(Target::Region { rect: r })));
                        }
                        sel.region = None;
                        sel.drag_start = Some(p);
                        sel.drag_now = p;
                        Act::Capture
                    }
                }
            }
            WM_LBUTTONUP => {
                if let (SelectMode::Region, Some(start)) = (&sel.mode, sel.drag_start.take()) {
                    let p = point(lp, sel.origin);
                    let dpi = discovery::dpi_at(p.0, p.1);
                    sel.region = geometry::finish_region(Rect::from_drag(start, p), &sel.monitors, dpi);
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    return Act::Redraw;
                }
                Act::None
            }
            WM_RBUTTONUP => Act::Confirm(None),
            WM_KEYDOWN if wp.0 == VK_ESCAPE => Act::Confirm(None),
            WM_KEYDOWN if wp.0 == VK_RETURN => match sel.mode {
                SelectMode::Window => match sel.chosen.or(sel.hover) {
                    Some(i) => Act::Confirm(Some(discovery::resolve(sel.candidates[i].hwnd))),
                    None => Act::None,
                },
                SelectMode::Region => match sel.region {
                    Some(r) => Act::Confirm(Some(Ok(Target::Region { rect: r }))),
                    None => Act::None,
                },
            },
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) == 0 {
                    // Switched away (Alt+Tab, Win key): cancel rather than
                    // leave a dimmed screen behind.
                    if sel.was_active {
                        return Act::Confirm(None);
                    }
                } else {
                    sel.was_active = true;
                }
                Act::None
            }
            _ => Act::None,
        }
    });
    match act {
        Act::Redraw => unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        },
        Act::Capture => unsafe {
            SetCapture(h);
            let _ = InvalidateRect(Some(h), None, false);
        },
        Act::Confirm(result) => {
            finish(result);
            return LRESULT(0);
        }
        Act::None => {}
    }
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe { paint(h) };
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let cursor = SEL.with(|s| {
                let s = s.try_borrow().ok()?;
                let sel = s.as_ref()?;
                Some(match sel.mode {
                    SelectMode::Region => IDC_CROSS,
                    SelectMode::Window if sel.hover.is_some() => IDC_HAND,
                    SelectMode::Window => IDC_ARROW,
                })
            });
            unsafe {
                if let Ok(c) = LoadCursorW(None, cursor.unwrap_or(IDC_ARROW)) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_CLOSE => {
            finish(None);
            LRESULT(0)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_KEYDOWN => LRESULT(0),
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

fn local(r: Rect, origin: (i32, i32)) -> RECT {
    RECT { left: r.x - origin.0, top: r.y - origin.1, right: r.right() - origin.0, bottom: r.bottom() - origin.1 }
}

unsafe fn fill(dc: windows::Win32::Graphics::Gdi::HDC, r: &RECT, color: (u8, u8, u8)) {
    unsafe {
        let b = CreateSolidBrush(rgb(color));
        FillRect(dc, r, b);
        let _ = DeleteObject(b.into());
    }
}

unsafe fn border(dc: windows::Win32::Graphics::Gdi::HDC, r: &RECT, t: i32, color: (u8, u8, u8)) {
    unsafe {
        fill(dc, &RECT { left: r.left, top: r.top, right: r.right, bottom: r.top + t }, color);
        fill(dc, &RECT { left: r.left, top: r.bottom - t, right: r.right, bottom: r.bottom }, color);
        fill(dc, &RECT { left: r.left, top: r.top, right: r.left + t, bottom: r.bottom }, color);
        fill(dc, &RECT { left: r.right - t, top: r.top, right: r.right, bottom: r.bottom }, color);
    }
}

const DIM: (u8, u8, u8) = (12, 12, 18);
const HIGHLIGHT: (u8, u8, u8) = (64, 58, 150);
const ACCENT: (u8, u8, u8) = (185, 188, 255);
const WHITE: (u8, u8, u8) = (245, 245, 247);
const LABEL_BG: (u8, u8, u8) = (0, 0, 0);

unsafe fn paint(h: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(h, &mut ps);
        fill(dc, &ps.rcPaint, DIM);
        SetBkMode(dc, TRANSPARENT);
        SEL.with(|s| {
            let Ok(s) = s.try_borrow() else { return };
            let Some(sel) = s.as_ref() else { return };
            let o = sel.origin;
            let dpi = discovery::dpi_at(sel.cursor.0, sel.cursor.1);
            let px = |v: i32| geometry::scale(v, dpi);
            let banner_text;
            match sel.mode {
                SelectMode::Window => {
                    let idx = sel.chosen.or(sel.hover);
                    banner_text = if sel.chosen.is_some() {
                        "Click the window again or press Enter to protect it  ·  Esc to cancel"
                    } else {
                        "Click a window to protect it  ·  Esc to cancel"
                    };
                    if let Some(c) = idx.map(|i| &sel.candidates[i]) {
                        let r = local(c.frame, o);
                        fill(dc, &r, HIGHLIGHT);
                        border(dc, &r, px(3), ACCENT);
                        let label_h = px(30);
                        let label = RECT {
                            left: r.left + px(8),
                            top: r.top + px(8),
                            right: (r.left + px(8) + px(460)).min(r.right - px(8)),
                            bottom: r.top + px(8) + label_h,
                        };
                        fill(dc, &label, LABEL_BG);
                        let mut text_left = label.left + px(8);
                        if let Some(icon) = c.icon {
                            let s = px(16);
                            let _ = DrawIconEx(
                                dc,
                                text_left,
                                label.top + (label_h - s) / 2,
                                HICON(icon as *mut std::ffi::c_void),
                                s,
                                s,
                                0,
                                None,
                                DI_NORMAL,
                            );
                            text_left += s + px(8);
                        }
                        let name = if c.app.is_empty() { c.title.clone() } else { format!("{}  —  {}", c.title, c.app) };
                        draw_text(
                            dc,
                            &name,
                            Rect::from_ltrb(text_left, label.top, label.right - px(8), label.bottom),
                            px(13),
                            FW_SEMIBOLD.0 as i32,
                            WHITE,
                            false,
                        );
                    }
                }
                SelectMode::Region => {
                    let r = match (sel.drag_start, sel.region) {
                        (Some(start), _) => Some(Rect::from_drag(start, sel.drag_now)),
                        (None, Some(r)) => Some(r),
                        _ => None,
                    };
                    banner_text = if sel.region.is_some() {
                        "Click inside the region or press Enter to protect it  ·  Drag again to redo  ·  Esc to cancel"
                    } else {
                        "Drag to select a screen region  ·  Esc to cancel"
                    };
                    if let Some(r) = r {
                        let lr = local(r, o);
                        fill(dc, &lr, KEY); // see-through hole
                        border(dc, &lr, px(2), ACCENT);
                        let tag = geometry::dimensions_label(&r);
                        let tw = px(120);
                        let below = lr.bottom + px(6);
                        let label = RECT { left: lr.left, top: below, right: lr.left + tw, bottom: below + px(24) };
                        fill(dc, &label, LABEL_BG);
                        draw_text(dc, &tag, Rect::from_ltrb(label.left, label.top, label.right, label.bottom), px(12), FW_NORMAL.0 as i32, WHITE, true);
                    }
                }
            }
            // Instruction banner at the top of the monitor under the pointer.
            let mon = sel.monitors.iter().find(|m| m.contains(sel.cursor)).or(sel.monitors.first()).copied();
            if let Some(m) = mon {
                let bw = px(640).min(m.w - px(20));
                let bx = m.x + (m.w - bw) / 2;
                let banner = local(Rect::new(bx, m.y + px(24), bw, px(40)), o);
                fill(dc, &banner, LABEL_BG);
                border(dc, &banner, px(1), ACCENT);
                draw_text(
                    dc,
                    banner_text,
                    Rect::from_ltrb(banner.left, banner.top, banner.right, banner.bottom),
                    px(13),
                    FW_NORMAL.0 as i32,
                    WHITE,
                    true,
                );
            }
        });
        let _ = EndPaint(h, &ps);
    }
}

/// The window that had the keyboard before the selection surface appeared.
pub fn foreground_before() -> Option<isize> {
    SEL.with(|s| s.try_borrow().ok()?.as_ref().map(|s| s.foreground_before)).filter(|h| *h != 0)
}
