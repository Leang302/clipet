//! Overlay windows ("OverlayManager", window side).
//!
//! An overlay is a plain opaque popup owned by Clipet's overlay thread: no
//! hooks or code in the target app. It never takes focus by clicking
//! (`WS_EX_NOACTIVATE`, `MA_NOACTIVATE`), stays out of the taskbar and Alt+Tab
//! (`WS_EX_TOOLWINDOW`), ignores close requests, and swallows every mouse
//! button and key. Its one control is the Unlock button, which only *asks*
//! for the password.
//!
//! Window overlays are not topmost: `place` keeps each one directly above its
//! own target in the z-order, so other apps brought to the front cover both
//! normally. Region overlays are topmost, because a region belongs to the
//! screen, not to an app.

use super::super::blur::Frosted;
use super::super::geometry::Rect;
use super::super::layout;
use super::discovery::{frame_bounds, is_showing, is_topmost, to_isize, window_rect};
use super::emit;
use crate::privacy::HostEvent;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Once;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetStockObject,
    HALFTONE, HDC, HGDIOBJ, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_NULL, RoundRect, SRCCOPY, ScreenToClient,
    SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, TRANSPARENT, BLACK_BRUSH, HBRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GWLP_USERDATA, GetClientRect, GetCursorPos, GetWindow,
    GetWindowLongPtrW, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IsWindowVisible, LoadCursorW, MA_NOACTIVATE,
    RegisterClassExW, SC_CLOSE, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetCursor, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_CHAR, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSCOMMAND,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

const CLASS: PCWSTR = w!("ClipetPrivacyOverlay");
const VK_RETURN: usize = 0x0D;
const VK_SPACE: usize = 0x20;

pub struct Paint {
    pub color: (u8, u8, u8),
    /// Present only in blur mode once a frosted frame exists. Until then the
    /// overlay is painted solid.
    pub frosted: Option<Frosted>,
}

thread_local! {
    /// What each overlay paints, by overlay HWND. Borrowed only briefly and
    /// never across calls that could re-enter the window procedure.
    pub static PAINT: RefCell<HashMap<isize, Paint>> = RefCell::new(HashMap::new());
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn is_light((r, g, b): (u8, u8, u8)) -> bool {
    (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000 > 150
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // Solid black until our own first paint (which happens before
            // `create`'s caller returns), so nothing behind can show through.
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

pub fn create(id: u64, topmost: bool, color: (u8, u8, u8)) -> Result<HWND, String> {
    register_class();
    let mut ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    if topmost {
        ex |= WS_EX_TOPMOST;
    }
    let h = unsafe {
        CreateWindowExW(
            ex,
            CLASS,
            w!("Protected content — Clipet"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(GetModuleHandleW(None).unwrap_or_default().into()),
            None,
        )
    }
    .map_err(|e| format!("Couldn't create the privacy overlay: {e}"))?;
    unsafe {
        SetWindowLongPtrW(h, GWLP_USERDATA, id as isize);
        // No fade-in: a fading overlay would show the content beneath it.
        let off = BOOL(1);
        let _ = DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED, &off as *const _ as *const c_void, 4);
    }
    PAINT.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.insert(to_isize(h), Paint { color, frosted: None });
        }
    });
    Ok(h)
}

pub fn destroy(h: HWND) {
    PAINT.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.remove(&to_isize(h));
        }
    });
    unsafe {
        let _ = DestroyWindow(h);
    }
}

pub fn set_paint(h: HWND, color: (u8, u8, u8), frosted: Option<Option<Frosted>>) {
    PAINT.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            if let Some(entry) = p.get_mut(&to_isize(h)) {
                entry.color = color;
                if let Some(f) = frosted {
                    entry.frosted = f;
                }
            }
        }
    });
    unsafe {
        let _ = InvalidateRect(Some(h), None, false);
    }
}

/// Positions a window overlay over its target's visible frame, directly
/// above the target in the z-order. Hides it while the target isn't showing
/// (minimized, hidden, on another virtual desktop). Returns the frame when
/// shown.
pub fn place(overlay: HWND, target: HWND) -> Option<Rect> {
    unsafe {
        if !is_showing(target) {
            let _ = ShowWindow(overlay, SW_HIDE);
            return None;
        }
        // No frame (rare: the window is being torn down). Leave the overlay
        // where it is rather than uncovering anything.
        let frame = frame_bounds(target)?;
        let target_top = is_topmost(target);
        let prev = GetWindow(target, GW_HWNDPREV).ok().filter(|p| !p.is_invalid());
        let visible = IsWindowVisible(overlay).as_bool();
        if prev == Some(overlay) && visible && window_rect(overlay) == Some(frame) {
            return Some(frame);
        }
        if !target_top && is_topmost(overlay) {
            let _ = SetWindowPos(overlay, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER;
        let after = match prev {
            Some(p) if p == overlay => {
                flags |= SWP_NOZORDER;
                None
            }
            None => Some(if target_top { HWND_TOPMOST } else { HWND_TOP }),
            Some(p) if !target_top && is_topmost(p) => Some(HWND_TOP),
            Some(p) => Some(p),
        };
        let _ = SetWindowPos(overlay, after, frame.x, frame.y, frame.w, frame.h, flags);
        Some(frame)
    }
}

pub fn place_region(overlay: HWND, r: Rect) {
    unsafe {
        let _ = SetWindowPos(overlay, Some(HWND_TOPMOST), r.x, r.y, r.w, r.h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

fn session_of(h: HWND) -> u64 {
    unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) as u64 }
}

fn client_size(h: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(h, &mut rc);
    }
    (rc.right, rc.bottom)
}

fn button_rect(h: HWND) -> Rect {
    let (w, ht) = client_size(h);
    layout::overlay(w, ht, unsafe { GetDpiForWindow(h) }).button
}

fn cursor_over_button(h: HWND) -> bool {
    let mut p = POINT::default();
    unsafe {
        if GetCursorPos(&mut p).is_err() || !ScreenToClient(h, &mut p).as_bool() {
            return false;
        }
    }
    button_rect(h).contains((p.x, p.y))
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe { paint(h) };
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            let cursor = if cursor_over_button(h) { IDC_HAND } else { IDC_ARROW };
            unsafe {
                if let Ok(c) = LoadCursorW(None, cursor) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONUP => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            if button_rect(h).contains((x, y)) {
                emit(HostEvent::UnlockClicked(session_of(h)));
            }
            LRESULT(0)
        }
        // Keyboard focus only lands here when Clipet moved it here (the
        // target was activated); Enter/Space act as the Unlock button.
        WM_KEYDOWN => {
            if wp.0 == VK_RETURN || wp.0 == VK_SPACE {
                emit(HostEvent::UnlockClicked(session_of(h)));
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
        | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_KEYUP | WM_CHAR => LRESULT(0),
        // No unauthenticated way to close an overlay (Alt+F4 included).
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND if (wp.0 & 0xFFF0) == SC_CLOSE as usize => LRESULT(0),
        // We position overlays ourselves in physical pixels; just repaint
        // at the new scale.
        WM_DPICHANGED => {
            unsafe {
                let _ = InvalidateRect(Some(h), None, false);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            PAINT.with(|p| {
                if let Ok(mut p) = p.try_borrow_mut() {
                    p.remove(&to_isize(h));
                }
            });
            unsafe { DefWindowProcW(h, msg, wp, lp) }
        }
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Single-line text for the selection surface (Segoe UI, left or centered).
pub(super) unsafe fn draw_text(dc: HDC, s: &str, r: Rect, px: i32, weight: i32, color: (u8, u8, u8), center: bool) {
    let align = if center { DT_CENTER } else { DT_LEFT };
    unsafe { text_with(dc, s, r, px, weight, w!("Segoe UI"), rgb(color.0, color.1, color.2), align) }
}

unsafe fn text(dc: HDC, s: &str, r: Rect, px: i32, weight: i32, face: PCWSTR, color: COLORREF) {
    unsafe { text_with(dc, s, r, px, weight, face, color, DT_CENTER) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn text_with(dc: HDC, s: &str, r: Rect, px: i32, weight: i32, face: PCWSTR, color: COLORREF, align: DRAW_TEXT_FORMAT) {
    unsafe {
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        );
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, color);
        let mut rc = RECT { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() };
        let mut buf = wide(s);
        DrawTextW(dc, &mut buf, &mut rc, align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
    }
}

unsafe fn paint(h: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(h, &mut ps);
        let (w, ht) = client_size(h);
        if w <= 0 || ht <= 0 {
            let _ = EndPaint(h, &ps);
            return;
        }
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, w, ht);
        let old_bmp = SelectObject(mem, bmp.into());
        let full = RECT { left: 0, top: 0, right: w, bottom: ht };

        // Background: the frosted frame if there is one, else solid color.
        // If the paint data can't be read for any reason, paint solid black:
        // failing closed, never transparent.
        let mut color = (0u8, 0u8, 0u8);
        let mut frosted_drawn = false;
        PAINT.with(|p| {
            let Ok(p) = p.try_borrow() else { return };
            let Some(d) = p.get(&to_isize(h)) else { return };
            color = d.color;
            if let Some(f) = &d.frosted {
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: f.width as i32,
                        biHeight: -(f.height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetStretchBltMode(mem, HALFTONE);
                let _ = SetBrushOrgEx(mem, 0, 0, None);
                let lines = StretchDIBits(
                    mem,
                    0,
                    0,
                    w,
                    ht,
                    0,
                    0,
                    f.width as i32,
                    f.height as i32,
                    Some(f.bgra.as_ptr() as *const c_void),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                frosted_drawn = lines != 0;
            }
        });
        if !frosted_drawn {
            let brush = CreateSolidBrush(rgb(color.0, color.1, color.2));
            FillRect(mem, &full, brush);
            let _ = DeleteObject(brush.into());
        }

        let light = !frosted_drawn && is_light(color);
        let (fg, muted, btn_bg, btn_fg) = if light {
            (rgb(28, 28, 30), rgb(72, 72, 79), rgb(10, 132, 255), rgb(255, 255, 255))
        } else {
            (rgb(245, 245, 247), rgb(200, 200, 210), rgb(185, 188, 255), rgb(28, 28, 30))
        };
        let l = layout::overlay(w, ht, GetDpiForWindow(h));
        SetBkMode(mem, TRANSPARENT);
        if let Some(r) = l.icon {
            // Lock glyph from the system icon font (present on Windows 10 and 11).
            text(mem, "\u{E72E}", r, l.icon_px, FW_NORMAL.0 as i32, w!("Segoe MDL2 Assets"), fg);
        }
        if let Some(r) = l.title {
            text(mem, "Protected Content", r, l.title_px, FW_SEMIBOLD.0 as i32, w!("Segoe UI"), fg);
        }
        if let Some(r) = l.subtitle {
            text(mem, "Enter your Clipet password to view it", r, l.body_px, FW_NORMAL.0 as i32, w!("Segoe UI"), muted);
        }
        let b = l.button;
        let brush = CreateSolidBrush(btn_bg);
        let pen = CreatePen(PS_NULL, 0, btn_bg);
        let ob = SelectObject(mem, brush.into());
        let op = SelectObject(mem, pen.into());
        let radius = b.h.min(b.w);
        let _ = RoundRect(mem, b.x, b.y, b.right() + 1, b.bottom() + 1, radius, radius);
        SelectObject(mem, ob);
        SelectObject(mem, op);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
        text(mem, "Unlock", b, l.body_px, FW_SEMIBOLD.0 as i32, w!("Segoe UI"), btn_fg);

        let _ = BitBlt(hdc, 0, 0, w, ht, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        let _ = EndPaint(h, &ps);
    }
}
