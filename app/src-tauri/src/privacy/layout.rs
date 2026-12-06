//! Where things go on an overlay: lock icon, title, subtitle, Unlock button.
//! Pure, so the button's hit area and its drawing always agree and can be
//! tested at any size and DPI.

use super::geometry::{Rect, scale};

#[derive(Debug, PartialEq)]
pub struct OverlayLayout {
    /// Square for the lock glyph.
    pub icon: Option<Rect>,
    pub title: Option<Rect>,
    pub subtitle: Option<Rect>,
    /// The only interactive element. `None` never happens for a visible
    /// overlay: at worst the button fills the overlay.
    pub button: Rect,
    /// Font heights in pixels.
    pub icon_px: i32,
    pub title_px: i32,
    pub body_px: i32,
}

/// Lays out an overlay of `w × h` client pixels at `dpi`. Content is centered
/// and drops pieces (subtitle, then title, then icon) as space runs out.
pub fn overlay(w: i32, h: i32, dpi: u32) -> OverlayLayout {
    let s = |v: i32| scale(v, dpi);
    let (icon_px, title_px, body_px) = (s(36), s(18), s(13));
    let button_w = s(132).min(w);
    let button_h = s(34).min(h);
    let gap = s(10);

    let full = s(36) + gap + s(24) + s(4) + s(18) + gap + s(8) + button_h;
    let no_sub = s(36) + gap + s(24) + gap + button_h;
    let icon_only = s(36) + gap + button_h;
    let fits_w = |need: i32| w >= need;

    let (show_icon, show_title, show_sub) = if h >= full + 2 * gap && fits_w(s(220)) {
        (true, true, true)
    } else if h >= no_sub + 2 * gap && fits_w(s(160)) {
        (true, true, false)
    } else if h >= icon_only + 2 * gap && fits_w(s(36) + 2 * gap) {
        (true, false, false)
    } else {
        (false, false, false)
    };

    let content_h = match (show_icon, show_title, show_sub) {
        (true, true, true) => full,
        (true, true, false) => no_sub,
        (true, false, false) => icon_only,
        _ => button_h,
    };
    let mut y = (h - content_h) / 2;
    let text_w = (w - 2 * gap).max(0);
    let mut icon = None;
    let mut title = None;
    let mut subtitle = None;
    if show_icon {
        icon = Some(Rect::new((w - s(36)) / 2, y, s(36), s(36)));
        y += s(36) + gap;
    }
    if show_title {
        title = Some(Rect::new(gap, y, text_w, s(24)));
        y += s(24);
        if show_sub {
            y += s(4);
            subtitle = Some(Rect::new(gap, y, text_w, s(18)));
            y += s(18) + s(8);
        }
        y += gap;
    }
    let button = Rect::new((w - button_w) / 2, y, button_w, button_h);
    OverlayLayout { icon, title, subtitle, button, icon_px, title_px, body_px }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inside(inner: &Rect, w: i32, h: i32) -> bool {
        inner.x >= 0 && inner.y >= 0 && inner.right() <= w && inner.bottom() <= h
    }

    #[test]
    fn large_overlay_shows_everything_centered() {
        let l = overlay(1200, 800, 96);
        assert!(l.icon.is_some() && l.title.is_some() && l.subtitle.is_some());
        assert_eq!(l.button.w, 132);
        assert_eq!(l.button.x + l.button.w / 2, 600);
        assert!(l.icon.unwrap().bottom() <= l.title.unwrap().y);
        assert!(l.subtitle.unwrap().bottom() <= l.button.y);
    }

    #[test]
    fn everything_stays_inside_at_any_size_and_dpi() {
        for dpi in [96, 120, 144, 192] {
            for (w, h) in [(40, 30), (120, 60), (200, 120), (300, 200), (640, 400), (3840, 2160)] {
                let l = overlay(w, h, dpi);
                assert!(inside(&l.button, w, h), "{w}x{h}@{dpi}: {:?}", l.button);
                assert!(!l.button.is_empty());
                for r in [l.icon, l.title, l.subtitle].into_iter().flatten() {
                    assert!(inside(&r, w, h), "{w}x{h}@{dpi}: {r:?}");
                    assert!(r.intersect(&l.button).is_none(), "overlaps the button");
                }
            }
        }
    }

    #[test]
    fn scales_with_dpi() {
        let a = overlay(2000, 1500, 96);
        let b = overlay(2000, 1500, 192);
        assert_eq!(b.button.w, a.button.w * 2);
        assert_eq!(b.title_px, a.title_px * 2);
    }

    #[test]
    fn tiny_overlay_is_all_button() {
        let l = overlay(50, 20, 96);
        assert_eq!(l.icon, None);
        assert_eq!(l.button, Rect::new(0, 0, 50, 20));
    }
}
