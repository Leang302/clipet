//! Live Windows tests for the overlay host. They open real Notepad windows,
//! protect them, and check the screen itself (by sampling pixels), so they
//! need an interactive desktop. Ignored by default; CI runs them with:
//!
//! ```text
//! cargo test --lib privacy::win -- --include-ignored --test-threads=1 --nocapture
//! ```
//!
//! Screenshots of every step are written to `target/privacy-shots/`.

use super::super::geometry::Rect;
use super::super::session::{Look, OverlayHost, Target, WindowIdentity};
use super::super::settings::RenderMode;
use super::super::HostEvent;
use super::discovery::{self, frame_bounds, hwnd, to_isize};
use super::WinHost;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, OUT_DEFAULT_PRECIS,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GW_HWNDPREV, GetForegroundWindow, GetWindow, HWND_TOP, IsWindowVisible, SW_MINIMIZE, SW_RESTORE,
    SWP_SHOWWINDOW, SetCursorPos, SetForegroundWindow, SetWindowPos, SendMessageW, ShowWindow, WM_SETFONT, WM_SETTEXT,
    WindowFromPoint,
};
use windows::core::{PCWSTR, w};

const BLACKOUT: (u8, u8, u8) = (22, 22, 28);

fn note(title: &str, msg: impl AsRef<str>) {
    // A GitHub Actions annotation, so results are readable without the log.
    println!("::notice title=privacy {title}::{}", msg.as_ref().replace('\n', " "));
}

fn wait_until(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    f()
}

fn settle(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn dpi_aware() {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// A Notepad window full of large, high-contrast text. Killed on drop.
struct Notepad {
    h: HWND,
    pid: u32,
}

impl Notepad {
    fn open(x: i32, y: i32, w: i32, h: i32) -> Notepad {
        dpi_aware();
        let before: HashSet<isize> = discovery::top_level_windows().into_iter().map(to_isize).collect();
        std::process::Command::new("notepad.exe").spawn().expect("notepad.exe");
        let mut found = None;
        let ok = wait_until(10_000, || {
            found = discovery::top_level_windows().into_iter().find(|w| {
                !before.contains(&to_isize(*w))
                    && discovery::class_name(*w) == "Notepad"
                    && unsafe { IsWindowVisible(*w).as_bool() }
            });
            found.is_some()
        });
        assert!(ok, "Notepad's window didn't appear");
        let win = found.unwrap();
        settle(400);
        unsafe {
            let _ = SetWindowPos(win, Some(HWND_TOP), x, y, w, h, SWP_SHOWWINDOW);
            let _ = SetForegroundWindow(win);
            // Classic Notepad uses an Edit control, the newer one a RichEdit.
            let edit = FindWindowExW(Some(win), None, w!("Edit"), PCWSTR::null())
                .or_else(|_| FindWindowExW(Some(win), None, w!("RichEditD2DPT"), PCWSTR::null()));
            match edit {
                Ok(edit) => {
                    let font = CreateFontW(-56, 0, 0, 0, 800, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Consolas"));
                    SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    let text: Vec<u16> = "SECRET 4111 1111 1111 1111\r\n".repeat(30).encode_utf16().chain([0]).collect();
                    SendMessageW(edit, WM_SETTEXT, None, Some(LPARAM(text.as_ptr() as isize)));
                }
                Err(_) => note("setup", "couldn't find Notepad's text control; content checks are weaker"),
            }
        }
        settle(500);
        Notepad { h: win, pid: discovery::pid_of(win) }
    }

    fn frame(&self) -> Rect {
        frame_bounds(self.h).expect("frame")
    }

    fn target(&self) -> Target {
        let (identity, _p) = discovery::identify(self.h).expect("identify");
        Target::Window { identity, title: "Notepad".into() }
    }

    fn kill(&self) {
        unsafe {
            if let Ok(p) = OpenProcess(PROCESS_TERMINATE, false, self.pid) {
                let _ = TerminateProcess(p, 0);
            }
        }
    }
}

impl Drop for Notepad {
    fn drop(&mut self) {
        self.kill();
    }
}

fn host() -> (Arc<WinHost>, Receiver<HostEvent>) {
    dpi_aware();
    let (tx, rx) = mpsc::channel();
    let h = WinHost::start(tx);
    assert_ne!(h.controller, 0, "overlay thread didn't start");
    (h, rx)
}

fn look(render: RenderMode, strength: u8) -> Look {
    Look { render, blur_strength: strength, color: BLACKOUT }
}

/// Screen pixels (BGRA, top-down) of `r`, straight from the desktop.
fn grab(r: Rect) -> Vec<u8> {
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: r.w,
                biHeight: -r.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).expect("dib");
        let old = SelectObject(mem, dib.into());
        let _ = BitBlt(mem, 0, 0, r.w, r.h, Some(screen), r.x, r.y, SRCCOPY | CAPTUREBLT);
        let out = std::slice::from_raw_parts(bits as *const u8, (r.w * r.h * 4) as usize).to_vec();
        SelectObject(mem, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

fn shot(name: &str, r: Rect) -> Vec<u8> {
    let px = grab(r);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("privacy-shots");
    let _ = std::fs::create_dir_all(&dir);
    let rgba: Vec<u8> = px.chunks(4).flat_map(|p| [p[2], p[1], p[0], 255]).collect();
    let _ = image::save_buffer(dir.join(format!("{name}.png")), &rgba, r.w as u32, r.h as u32, image::ColorType::Rgba8);
    px
}

/// Share of pixels within `tol` of `c`.
fn near(px: &[u8], c: (u8, u8, u8), tol: i32) -> f64 {
    let n = px.chunks(4).filter(|p| {
        (p[2] as i32 - c.0 as i32).abs() <= tol && (p[1] as i32 - c.1 as i32).abs() <= tol && (p[0] as i32 - c.2 as i32).abs() <= tol
    });
    n.count() as f64 / (px.len() / 4).max(1) as f64
}

/// Average brightness change between horizontal neighbours: high for text,
/// near zero for a blur.
fn edges(px: &[u8], w: i32) -> f64 {
    let lum = |p: &[u8]| (p[0] as f64 + p[1] as f64 + p[2] as f64) / 3.0;
    let rows = px.chunks((w * 4) as usize);
    let (mut sum, mut n) = (0.0, 0usize);
    for row in rows {
        for x in 1..w as usize {
            sum += (lum(&row[x * 4..x * 4 + 4]) - lum(&row[(x - 1) * 4..x * 4])).abs();
            n += 1;
        }
    }
    sum / n.max(1) as f64
}

/// The top band of the document area: away from the centered lock card.
fn text_band(f: Rect) -> Rect {
    Rect::new(f.x + f.w / 10, f.y + f.h / 6, f.w * 8 / 10, f.h / 5)
}

fn overlay_of(host: &WinHost, id: u64) -> Option<HWND> {
    let _ = host;
    let (tx, rx) = mpsc::channel();
    // Ask the overlay thread for its state through a harmless command round
    // trip: read UI state there and send it back.
    let probe = move || {
        let ov = super::with_ui(|u| u.sessions.get(&id).and_then(|t| t.overlay)).flatten();
        let _ = tx.send(ov);
    };
    PROBES.lock().unwrap().push(Box::new(probe));
    host.send(super::Cmd::Probe);
    rx.recv_timeout(Duration::from_secs(3)).ok().flatten().map(hwnd)
}

pub(super) static PROBES: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(Vec::new());

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn blackout_hides_and_blocks_a_real_window() {
    let (host, _rx) = host();
    let np = Notepad::open(120, 120, 900, 640);
    let f = np.frame();
    let band = text_band(f);
    let before = shot("blackout-1-before", band);
    note("blackout", format!("before: {:.0}% white, edges {:.1}", near(&before, (255, 255, 255), 20) * 100.0, edges(&before, band.w)));
    host.cover(1, &np.target(), &look(RenderMode::Blackout, 6)).expect("cover");
    settle(300);
    let after = shot("blackout-2-covered", band);
    let dark = near(&after, BLACKOUT, 12);
    note("blackout", format!("covered: {:.0}% overlay color", dark * 100.0));
    assert!(dark > 0.95, "content still visible: only {:.0}% covered", dark * 100.0);
    let full = shot("blackout-3-full", f);
    assert!(near(&full, BLACKOUT, 12) > 0.75, "whole window isn't covered");
    let ov = overlay_of(&host, 1).expect("overlay window");
    let centre = POINT { x: f.x + f.w / 2, y: f.y + f.h / 4 };
    assert_eq!(unsafe { WindowFromPoint(centre) }, ov, "the mouse would reach the app, not the overlay");
    assert_eq!(unsafe { GetWindow(np.h, GW_HWNDPREV) }.ok(), Some(ov), "overlay isn't directly above its window");
    host.uncover(1);
    settle(300);
    let open = shot("blackout-4-unlocked", band);
    assert!(near(&open, BLACKOUT, 12) < 0.2, "unlocking didn't remove the cover");
    host.dispose(1);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn overlay_follows_move_resize_minimize_restore() {
    let (host, _rx) = host();
    let np = Notepad::open(100, 100, 700, 500);
    host.cover(2, &np.target(), &look(RenderMode::Blackout, 6)).expect("cover");
    let ov = overlay_of(&host, 2).expect("overlay");
    unsafe {
        let _ = SetWindowPos(np.h, Some(HWND_TOP), 400, 260, 820, 560, SWP_SHOWWINDOW);
    }
    let f = np.frame();
    let followed = wait_until(1500, || discovery::window_rect(ov) == Some(f));
    note("follow", format!("after move/resize: overlay {:?}, window {:?}", discovery::window_rect(ov), f));
    assert!(followed, "overlay didn't follow the window");
    assert!(near(&shot("follow-1-moved", text_band(f)), BLACKOUT, 12) > 0.95, "moved window shows content");

    unsafe {
        let _ = ShowWindow(np.h, SW_MINIMIZE);
    }
    assert!(wait_until(1500, || !unsafe { IsWindowVisible(ov).as_bool() }), "overlay stayed up while minimized");
    let t = Instant::now();
    unsafe {
        let _ = ShowWindow(np.h, SW_RESTORE);
    }
    let back = wait_until(1500, || unsafe { IsWindowVisible(ov).as_bool() });
    note("follow", format!("overlay back {} ms after restore", t.elapsed().as_millis()));
    assert!(back, "overlay didn't come back after restore");
    settle(400);
    assert!(near(&shot("follow-2-restored", text_band(np.frame())), BLACKOUT, 12) > 0.95, "restored window shows content");
    host.dispose(2);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn other_apps_in_front_stay_uncovered() {
    let (host, _rx) = host();
    let back = Notepad::open(80, 80, 900, 600);
    host.cover(3, &back.target(), &look(RenderMode::Blackout, 6)).expect("cover");
    settle(300);
    let front = Notepad::open(300, 200, 700, 450);
    unsafe {
        let _ = SetWindowPos(front.h, Some(HWND_TOP), 300, 200, 700, 450, SWP_SHOWWINDOW);
    }
    settle(800);
    let fb = text_band(front.frame());
    let px = shot("zorder-1-front-window", fb);
    let dark = near(&px, BLACKOUT, 12);
    note("z-order", format!("window in front: {:.0}% overlay color (should be ~0)", dark * 100.0));
    assert!(dark < 0.1, "the overlay covers an unrelated window in front");
    // The part of the protected window still visible stays covered.
    let visible = Rect::new(back.frame().x + 20, back.frame().y + 40, 180, 100);
    assert!(near(&shot("zorder-2-back-window", visible), BLACKOUT, 12) > 0.95, "protected window shows content");
    host.dispose(3);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn blur_makes_text_unreadable() {
    let (host, rx) = host();
    let np = Notepad::open(120, 120, 900, 640);
    let band = text_band(np.frame());
    let before = shot("blur-1-before", band);
    let e0 = edges(&before, band.w);
    host.cover(4, &np.target(), &look(RenderMode::Blur, 1)).expect("cover");
    settle(2500);
    let fell_back = rx.try_iter().find_map(|e| match e {
        HostEvent::RenderFellBack(_, why) => Some(why),
        _ => None,
    });
    let after = shot("blur-2-weakest-blur", band);
    let e1 = edges(&after, band.w);
    let solid = near(&after, BLACKOUT, 12);
    note("blur", format!("edges before {e0:.1}, after {e1:.2}; solid {:.0}%; fallback: {fell_back:?}", solid * 100.0));
    assert!(e0 > 3.0, "test setup: Notepad shows no text to blur (edges {e0:.1})");
    assert!(e1 < e0 / 8.0, "text detail survived the blur ({e0:.1} → {e1:.2})");
    assert!(fell_back.is_none(), "blur fell back to blackout: {fell_back:?}");
    assert!(solid < 0.9, "looks solid, not blurred");
    host.dispose(4);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn region_is_covered_and_fixed() {
    let (host, rx) = host();
    let np = Notepad::open(100, 100, 900, 640);
    let r = Rect::new(250, 260, 400, 220);
    host.cover(5, &Target::Region { rect: r }, &look(RenderMode::Blur, 6)).expect("cover");
    settle(300);
    let inner = Rect::new(r.x + 10, r.y + 10, 120, 60);
    assert!(near(&shot("region-1-covered", inner), BLACKOUT, 12) > 0.95, "region shows content");
    let fell = rx.try_iter().any(|e| matches!(e, HostEvent::RenderFellBack(5, _)));
    assert!(fell, "a region asked for blur should report the blackout fallback");
    // Bringing the app to the front doesn't uncover a region.
    unsafe {
        let _ = SetWindowPos(np.h, Some(HWND_TOP), 100, 100, 900, 640, SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(np.h);
    }
    settle(500);
    assert!(near(&shot("region-2-app-in-front", inner), BLACKOUT, 12) > 0.95, "region uncovered by the app coming forward");
    let outside = shot("region-3-outside", Rect::new(r.right() + 20, r.y, 100, 60));
    assert!(near(&outside, BLACKOUT, 12) < 0.1, "covers outside the region");
    host.dispose(5);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn closing_the_window_releases_it() {
    let (host, rx) = host();
    let np = Notepad::open(100, 100, 600, 400);
    host.cover(6, &np.target(), &look(RenderMode::Blackout, 6)).expect("cover");
    let ov = overlay_of(&host, 6).expect("overlay");
    np.kill();
    let t = Instant::now();
    let gone = wait_until(3000, || rx.try_iter().any(|e| matches!(e, HostEvent::TargetGone(6))));
    note("close", format!("reported {} ms after the app ended", t.elapsed().as_millis()));
    assert!(gone, "no TargetGone after the window closed");
    assert!(!unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(ov)).as_bool() }, "overlay window left behind");
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn a_recycled_identity_is_refused() {
    let (host, _rx) = host();
    let np = Notepad::open(100, 100, 600, 400);
    let Target::Window { identity, .. } = np.target() else { unreachable!() };
    let wrong = WindowIdentity { process_started: identity.process_started + 1, ..identity };
    assert!(host.cover(7, &Target::Window { identity: wrong, title: String::new() }, &look(RenderMode::Blackout, 6)).is_err());
    assert!(overlay_of(&host, 7).is_none());
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn two_windows_unlock_independently() {
    let (host, _rx) = host();
    let a = Notepad::open(60, 60, 600, 420);
    let b = Notepad::open(700, 300, 600, 420);
    host.cover(8, &a.target(), &look(RenderMode::Blackout, 6)).expect("cover a");
    host.cover(9, &b.target(), &look(RenderMode::Blackout, 6)).expect("cover b");
    settle(300);
    host.uncover(8);
    settle(400);
    let pa = shot("two-1-a-unlocked", text_band(a.frame()));
    let pb = shot("two-2-b-locked", Rect::new(b.frame().x + 20, b.frame().y + 40, 200, 80));
    assert!(near(&pa, BLACKOUT, 12) < 0.2, "a is still covered");
    assert!(near(&pb, BLACKOUT, 12) > 0.95, "b was uncovered too");
    host.dispose(8);
    host.dispose(9);
}

#[test]
#[ignore = "needs an interactive Windows desktop"]
fn unlock_button_asks_and_keyboard_moves_to_overlay() {
    let (host, rx) = host();
    let np = Notepad::open(150, 120, 900, 640);
    unsafe {
        let _ = SetForegroundWindow(np.h);
    }
    settle(300);
    let fg_before = unsafe { GetForegroundWindow() } == np.h;
    host.cover(10, &np.target(), &look(RenderMode::Blackout, 6)).expect("cover");
    let ov = overlay_of(&host, 10).expect("overlay");
    settle(300);
    let fg_after = unsafe { GetForegroundWindow() };
    note(
        "keyboard",
        format!("Notepad had focus: {fg_before}; after locking, focus is on the overlay: {}", fg_after == ov),
    );
    // Click the Unlock button (center of the layout's button).
    let f = np.frame();
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(ov) };
    let b = super::super::layout::overlay(f.w, f.h, dpi).button;
    let (x, y) = (f.x + b.x + b.w / 2, f.y + b.y + b.h / 2);
    unsafe {
        let _ = SetCursorPos(x, y);
        settle(100);
        let input = |flags| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } } };
        SendInput(&[input(MOUSEEVENTF_LEFTDOWN), input(MOUSEEVENTF_LEFTUP)], size_of::<INPUT>() as i32);
    }
    let asked = wait_until(1500, || rx.try_iter().any(|e| matches!(e, HostEvent::UnlockClicked(10))));
    assert!(asked, "clicking Unlock didn't ask for the password");
    assert!(near(&shot("unlock-1-after-click", text_band(f)), BLACKOUT, 12) > 0.95, "clicking Unlock removed the cover");
    host.dispose(10);
}
