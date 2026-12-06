//! Desktop geometry for overlays and region selection.
//!
//! Everything is in physical pixels of the Windows virtual screen: the process
//! is Per-Monitor-V2 DPI aware (Tauri's manifest), so `GetCursorPos`,
//! `GetWindowRect` and `SetWindowPos` all agree on one coordinate space, which
//! can be negative (monitors left of or above the primary one). DPI only
//! matters when sizing things we draw (text, button, minimum region size).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }

    pub fn from_ltrb(l: i32, t: i32, r: i32, b: i32) -> Self {
        Rect { x: l, y: t, w: (r - l).max(0), h: (b - t).max(0) }
    }

    /// The rectangle spanned by a drag from `a` to `b`, in either direction.
    /// Both end points are inside it.
    pub fn from_drag(a: (i32, i32), b: (i32, i32)) -> Self {
        let (l, r) = (a.0.min(b.0), a.0.max(b.0));
        let (t, btm) = (a.1.min(b.1), a.1.max(b.1));
        Rect::from_ltrb(l, t, r + 1, btm + 1)
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    pub fn contains(&self, p: (i32, i32)) -> bool {
        p.0 >= self.x && p.0 < self.right() && p.1 >= self.y && p.1 < self.bottom()
    }

    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let r = Rect::from_ltrb(self.x.max(o.x), self.y.max(o.y), self.right().min(o.right()), self.bottom().min(o.bottom()));
        (!r.is_empty()).then_some(r)
    }

    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect::from_ltrb(self.x.min(o.x), self.y.min(o.y), self.right().max(o.right()), self.bottom().max(o.bottom()))
    }

    pub fn area(&self) -> i64 {
        if self.is_empty() { 0 } else { self.w as i64 * self.h as i64 }
    }
}

/// The bounding box of all monitors (Windows' "virtual screen").
pub fn virtual_screen(monitors: &[Rect]) -> Rect {
    monitors.iter().fold(Rect::new(0, 0, 0, 0), |acc, m| acc.union(m))
}

/// How much of `r` is actually on some monitor. A region on a monitor that
/// was unplugged covers nothing visible (and its content isn't visible either).
pub fn visible_area(r: &Rect, monitors: &[Rect]) -> i64 {
    // Monitors never overlap, so the per-monitor sum is exact.
    monitors.iter().filter_map(|m| m.intersect(r)).map(|i| i.area()).sum()
}

/// Scales a length given at 96 DPI ("logical") to `dpi`.
pub fn scale(logical: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((logical as i64 * dpi as i64 + 48) / 96) as i32
}

/// Smallest region accepted, in logical pixels, so a stray click can't make
/// an invisible one-pixel overlay that the user then can't find.
pub const MIN_REGION_LOGICAL: i32 = 24;

/// A drag result, clipped to the virtual screen. `None` if it's too small to
/// be intentional.
pub fn finish_region(drag: Rect, monitors: &[Rect], dpi: u32) -> Option<Rect> {
    let clipped = drag.intersect(&virtual_screen(monitors))?;
    let min = scale(MIN_REGION_LOGICAL, dpi);
    (clipped.w >= min && clipped.h >= min).then_some(clipped)
}

/// `PrintWindow` renders the whole window rectangle, including Windows 10/11's
/// invisible resize borders; the overlay covers only the visible frame
/// (`DWMWA_EXTENDED_FRAME_BOUNDS`). Returns where the frame sits inside the
/// captured bitmap.
pub fn frame_in_capture(window_rect: Rect, frame: Rect) -> Option<Rect> {
    let inner = frame.intersect(&window_rect)?;
    Some(Rect::new(inner.x - window_rect.x, inner.y - window_rect.y, inner.w, inner.h))
}

/// Label for the selection UI: "1280 × 720".
pub fn dimensions_label(r: &Rect) -> String {
    format!("{} × {}", r.w, r.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_in_any_direction() {
        let a = Rect::from_drag((10, 20), (110, 70));
        let b = Rect::from_drag((110, 70), (10, 20));
        assert_eq!(a, b);
        assert_eq!(a, Rect::new(10, 20, 101, 51));
        assert!(a.contains((10, 20)) && a.contains((110, 70)));
    }

    #[test]
    fn negative_desktop_coordinates() {
        // A monitor left of and above the primary.
        let monitors = [Rect::new(0, 0, 1920, 1080), Rect::new(-2560, -360, 2560, 1440)];
        let vs = virtual_screen(&monitors);
        assert_eq!(vs, Rect::from_ltrb(-2560, -360, 1920, 1080));
        let drag = Rect::from_drag((-100, 20), (300, 200));
        let r = finish_region(drag, &monitors, 96).unwrap();
        assert_eq!(r, drag);
        // Spans both monitors: both parts are visible.
        assert_eq!(visible_area(&r, &monitors), r.area());
        // Poking above the primary monitor reaches a corner with no screen.
        let r = Rect::from_drag((-100, -50), (300, 200));
        assert_eq!(visible_area(&r, &monitors), r.area() - 301 * 50);
    }

    #[test]
    fn region_clipped_to_screen_and_minimum_size_follows_dpi() {
        let monitors = [Rect::new(0, 0, 1920, 1080)];
        let r = finish_region(Rect::new(1880, 1000, 200, 200), &monitors, 96).unwrap();
        assert_eq!(r, Rect::new(1880, 1000, 40, 80));
        // Too narrow once clipped? Then it's refused rather than shrunk.
        assert!(finish_region(Rect::new(1910, 500, 200, 200), &monitors, 96).is_none());
        // 30 px passes at 100 % but not at 150 % (minimum becomes 36 px).
        let small = Rect::new(10, 10, 30, 30);
        assert!(finish_region(small, &monitors, 96).is_some());
        assert!(finish_region(small, &monitors, 144).is_none());
        // Entirely off-screen.
        assert!(finish_region(Rect::new(5000, 5000, 100, 100), &monitors, 96).is_none());
    }

    #[test]
    fn dpi_scaling() {
        assert_eq!(scale(100, 96), 100);
        assert_eq!(scale(100, 120), 125);
        assert_eq!(scale(100, 144), 150);
        assert_eq!(scale(100, 192), 200);
        assert_eq!(scale(13, 144), 20); // 19.5 rounds up
        assert_eq!(scale(10, 0), 10); // unknown DPI → 100 %
    }

    #[test]
    fn unplugged_monitor_leaves_region_invisible() {
        let before = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080)];
        let r = Rect::new(2000, 100, 400, 300);
        assert_eq!(visible_area(&r, &before), r.area());
        assert_eq!(visible_area(&r, &before[..1]), 0);
    }

    #[test]
    fn capture_frame_offset() {
        // Window rect includes 7 px invisible borders left/right/bottom.
        let window = Rect::new(93, 50, 1014, 707);
        let frame = Rect::new(100, 50, 1000, 700);
        assert_eq!(frame_in_capture(window, frame), Some(Rect::new(7, 0, 1000, 700)));
    }
}
