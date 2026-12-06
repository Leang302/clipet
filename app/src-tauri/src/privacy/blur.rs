//! Turns a captured window into an unreadable "frosted" image.
//!
//! The capture is averaged down by a large factor (at least 8×, so a line of
//! text becomes a pixel or two), box-blurred three times (≈ Gaussian), and
//! tinted toward the overlay color. The small result is what the overlay keeps
//! and stretches back up when painting; the full-resolution capture is dropped
//! as soon as this returns and is never shown or written anywhere.

/// Strength 1–10 from settings. Maps to a downscale factor of 8×–26×.
pub fn factor_for(strength: u8) -> u32 {
    6 + 2 * strength.clamp(1, 10) as u32
}

pub struct Frosted {
    pub width: u32,
    pub height: u32,
    /// Top-down BGRA (the layout GDI DIBs use), alpha = 255.
    pub bgra: Vec<u8>,
}

/// `src` is top-down BGRA `width × height` with `stride` bytes per row.
/// `crop` = (x, y, w, h) inside it. `tint` = (r, g, b, amount 0–255).
pub fn frost(src: &[u8], width: u32, height: u32, stride: usize, crop: (u32, u32, u32, u32), strength: u8, tint: (u8, u8, u8, u8)) -> Option<Frosted> {
    let (cx, cy, cw, ch) = crop;
    if cw == 0 || ch == 0 || cx + cw > width || cy + ch > height || src.len() < stride * height as usize {
        return None;
    }
    let f = factor_for(strength);
    let sw = cw.div_ceil(f).max(1);
    let sh = ch.div_ceil(f).max(1);

    // Area-average downscale into f32 RGB.
    let mut small = vec![[0f32; 3]; (sw * sh) as usize];
    let mut counts = vec![0u32; (sw * sh) as usize];
    for y in 0..ch {
        let row = &src[(cy + y) as usize * stride..];
        let sy = (y / f) as usize;
        for x in 0..cw {
            let p = ((cx + x) * 4) as usize;
            let i = sy * sw as usize + (x / f) as usize;
            small[i][0] += row[p] as f32;
            small[i][1] += row[p + 1] as f32;
            small[i][2] += row[p + 2] as f32;
            counts[i] += 1;
        }
    }
    for (px, n) in small.iter_mut().zip(&counts) {
        let n = (*n).max(1) as f32;
        px.iter_mut().for_each(|c| *c /= n);
    }

    let radius = 2;
    for _ in 0..3 {
        box_blur(&mut small, sw as usize, sh as usize, radius);
    }

    let (tr, tg, tb, ta) = tint;
    let a = ta as f32 / 255.0;
    let mut bgra = Vec::with_capacity(small.len() * 4);
    for px in &small {
        bgra.push((px[0] * (1.0 - a) + tb as f32 * a).round() as u8);
        bgra.push((px[1] * (1.0 - a) + tg as f32 * a).round() as u8);
        bgra.push((px[2] * (1.0 - a) + tr as f32 * a).round() as u8);
        bgra.push(255);
    }
    Some(Frosted { width: sw, height: sh, bgra })
}

/// Separable box blur with edge clamping.
fn box_blur(img: &mut [[f32; 3]], w: usize, h: usize, r: usize) {
    let mut tmp = vec![[0f32; 3]; img.len()];
    let pass = |src: &[[f32; 3]], dst: &mut [[f32; 3]], len: usize, lines: usize, at: &dyn Fn(usize, usize) -> usize| {
        for line in 0..lines {
            for i in 0..len {
                let lo = i.saturating_sub(r);
                let hi = (i + r).min(len - 1);
                let mut acc = [0f32; 3];
                for k in lo..=hi {
                    let p = src[at(line, k)];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                }
                let n = (hi - lo + 1) as f32;
                dst[at(line, i)] = [acc[0] / n, acc[1] / n, acc[2] / n];
            }
        }
    };
    pass(img, &mut tmp, w, h, &|y, x| y * w + x);
    pass(&tmp, img, h, w, &|x, y| y * w + x);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checker(w: u32, h: u32, cell: u32) -> Vec<u8> {
        let mut v = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let on = ((x / cell) + (y / cell)) % 2 == 0;
                let c = if on { 255 } else { 0 };
                let i = ((y * w + x) * 4) as usize;
                v[i..i + 4].copy_from_slice(&[c, c, c, 255]);
            }
        }
        v
    }

    #[test]
    fn fine_detail_is_destroyed() {
        // 2-px checkerboard ≈ high-contrast text strokes.
        let (w, h) = (320, 160);
        let src = checker(w, h, 2);
        let out = frost(&src, w, h, (w * 4) as usize, (0, 0, w, h), 1, (0, 0, 0, 0)).unwrap();
        assert_eq!((out.width, out.height), (40, 20));
        let (min, max) = out.bgra.chunks(4).fold((255u8, 0u8), |(lo, hi), p| (lo.min(p[0]), hi.max(p[0])));
        assert!(max - min <= 4, "contrast left: {min}..{max}");
    }

    #[test]
    fn crop_and_stride_are_respected() {
        // Left half white, right half black; padded rows.
        let (w, h, stride) = (64u32, 32u32, 64 * 4 + 16);
        let mut src = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..32 {
                src[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let right = frost(&src, w, h, stride, (32, 0, 32, 32), 5, (0, 0, 0, 0)).unwrap();
        assert!(right.bgra.chunks(4).all(|p| p[0] == 0 && p[3] == 255));
        let left = frost(&src, w, h, stride, (0, 0, 32, 32), 5, (0, 0, 0, 0)).unwrap();
        assert!(left.bgra.chunks(4).all(|p| p[0] == 255));
    }

    #[test]
    fn tint_and_bad_input() {
        let src = vec![255u8; 16 * 16 * 4];
        let out = frost(&src, 16, 16, 64, (0, 0, 16, 16), 3, (0, 0, 0, 128)).unwrap();
        assert!(out.bgra.chunks(4).all(|p| (126..=128).contains(&p[0])));
        assert!(frost(&src, 16, 16, 64, (8, 0, 16, 16), 3, (0, 0, 0, 0)).is_none());
        assert!(frost(&src, 16, 16, 64, (0, 0, 0, 16), 3, (0, 0, 0, 0)).is_none());
        assert!(frost(&src[..10], 16, 16, 64, (0, 0, 16, 16), 3, (0, 0, 0, 0)).is_none());
    }

    #[test]
    fn strength_maps_to_at_least_8x() {
        assert_eq!(factor_for(0), 8);
        assert_eq!(factor_for(1), 8);
        assert_eq!(factor_for(5), 16);
        assert_eq!(factor_for(200), 26);
    }
}
