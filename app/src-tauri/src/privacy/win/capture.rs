//! Blur source ("BlurRenderer", capture half). The target window is rendered
//! with `PrintWindow(PW_RENDERFULLCONTENT)`, which draws *that window only*
//! (even when covered), so the overlay can never end up in its own capture.
//! The raw pixels are frosted immediately and freed before this returns:
//! nothing unblurred is kept, displayed or written to disk.
//!
//! Captures run on their own thread because `PrintWindow` can wait on the
//! target app; a slow or hung app must not stall the overlay thread.

use super::super::blur::{self, Frosted};
use super::super::geometry::{Rect, frame_in_capture};
use super::discovery::{hwnd, window_rect};
use std::ffi::c_void;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GdiFlush, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{IsHungAppWindow, PostMessageW};

/// PW_RENDERFULLCONTENT (Windows 8.1+): uses DWM's copy, so GPU-rendered
/// content (Chrome, VS Code, Office) comes out instead of black.
const PW_RENDERFULLCONTENT: u32 = 0x2;
const MAX_SIDE: i32 = 16384;

pub struct Job {
    pub id: u64,
    pub generation: u64,
    pub target: isize,
    pub frame: Rect,
    pub strength: u8,
    pub tint: (u8, u8, u8, u8),
}

pub struct Done {
    pub id: u64,
    pub generation: u64,
    /// `Err((permanent, reason))`: permanent failures switch the overlay to
    /// blackout; transient ones (busy or moving window) just skip a frame.
    pub result: Result<Frosted, (bool, String)>,
    pub millis: u128,
}

/// Runs jobs until the sender is dropped; posts `notify_msg` to `notify` after
/// each so the overlay thread picks the result up.
pub fn worker(jobs: Receiver<Job>, done: Sender<Done>, notify: isize, notify_msg: u32) {
    for job in jobs {
        let t = Instant::now();
        let result = capture(hwnd(job.target), job.frame, job.strength, job.tint);
        let _ = done.send(Done { id: job.id, generation: job.generation, result, millis: t.elapsed().as_millis() });
        unsafe {
            let _ = PostMessageW(Some(hwnd(notify)), notify_msg, WPARAM(0), LPARAM(0));
        }
    }
}

fn capture(target: HWND, frame: Rect, strength: u8, tint: (u8, u8, u8, u8)) -> Result<Frosted, (bool, String)> {
    let transient = |s: &str| (false, s.to_string());
    let permanent = |s: &str| (true, s.to_string());
    if unsafe { IsHungAppWindow(target).as_bool() } {
        return Err(transient("the app isn't responding"));
    }
    let wr = window_rect(target).ok_or_else(|| transient("the window is gone"))?;
    if wr.w <= 0 || wr.h <= 0 || wr.w > MAX_SIDE || wr.h > MAX_SIDE {
        return Err(transient("the window has no usable size"));
    }
    let crop = frame_in_capture(wr, frame).ok_or_else(|| transient("the window moved"))?;
    unsafe {
        let mem = CreateCompatibleDC(None);
        if mem.is_invalid() {
            return Err(permanent("out of graphics resources"));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: wr.w,
                biHeight: -wr.h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(d) if !bits.is_null() => d,
            _ => {
                let _ = DeleteDC(mem);
                return Err(permanent("out of graphics resources"));
            }
        };
        let old = SelectObject(mem, dib.into());
        let printed = PrintWindow(target, mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let _ = GdiFlush();
        let result = if printed {
            let stride = wr.w as usize * 4;
            let pixels = std::slice::from_raw_parts(bits as *const u8, stride * wr.h as usize);
            blur::frost(
                pixels,
                wr.w as u32,
                wr.h as u32,
                stride,
                (crop.x as u32, crop.y as u32, crop.w as u32, crop.h as u32),
                strength,
                tint,
            )
            .ok_or_else(|| transient("the capture had an unexpected size"))
        } else {
            Err(permanent("Windows couldn't render this window for blurring"))
        };
        SelectObject(mem, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem);
        result
    }
}
