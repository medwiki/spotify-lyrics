//! Premultiplied 0xAARRGGBB pixels (BGRA bytes on Windows). GDI rasterizes
//! a coverage mask, and the chosen RGB is applied exactly once, at blend time.

/// Background opacity never changes the glyph opacity.
pub fn background(rgb: u32, opacity_percent: u8) -> u32 {
    let alpha = (u32::from(opacity_percent.min(100)) * 255 + 50) / 100;
    over(0, rgb, alpha)
}

#[inline]
fn gray(rgb: u32) -> u32 {
    (54 * ((rgb >> 16) & 255) + 183 * ((rgb >> 8) & 255) + 19 * (rgb & 255) + 128) >> 8
}

/// Straight input color over a premultiplied destination. Round only once per
/// channel so antialiased edge pixels keep the foreground's intended hue.
#[inline]
fn over(dst: u32, color: u32, alpha: u32) -> u32 {
    if alpha == 0 {
        return dst;
    }
    if alpha == 255 {
        return color | 0xff00_0000;
    }
    let inv = 255 - alpha;
    let channel = |shift: u32| {
        let a = (color >> shift) & 255;
        let b = (dst >> shift) & 255;
        ((a * alpha + b * inv + 127) / 255) << shift
    };
    let out_a = alpha + ((dst >> 24) * inv + 127) / 255;
    (out_a << 24) | channel(16) | channel(8) | channel(0)
}

/// Replace a whole row band, including unpainted pixels from a previous
/// frame. There are only 256 mask values for any foreground and background.
/// Computing the premultiplied colors once also avoids reading the old DIB.
pub fn paint_band(dst: &mut [u32], mask: &[u32], base: u32, color: u32, alpha: u8) {
    if dst.len() != mask.len() {
        return;
    }
    let mut table = [base; 256];
    for (i, value) in table.iter_mut().enumerate().skip(1) {
        *value = over(base, color, (i as u32 * u32::from(alpha) + 127) / 255);
    }
    // Most of the mask is empty, including the full margins of each row.
    // Skip color conversion for blank blocks, keeping the tail in bounds.
    let mut rows = dst.chunks_exact_mut(8);
    let mut samples = mask.chunks_exact(8);
    for (out, block) in (&mut rows).zip(&mut samples) {
        if block == [0; 8] {
            out.fill(base);
        } else {
            for (pixel, &sample) in out.iter_mut().zip(block) {
                *pixel = table[gray(sample) as u8 as usize];
            }
        }
    }
    for (pixel, &sample) in rows.into_remainder().iter_mut().zip(samples.remainder()) {
        *pixel = table[gray(sample) as u8 as usize];
    }
}

/// Reference compositor for independent per-pixel checks.
#[cfg(test)]
fn draw_text(dst: &mut [u32], mask: &[u32], color: u32, alpha: u8) {
    if alpha == 0 || dst.len() != mask.len() {
        return;
    }
    let opacity = u32::from(alpha);
    for (pixel, &sample) in dst.iter_mut().zip(mask) {
        if sample & 0x00ff_ffff != 0 {
            *pixel = over(*pixel, color, (gray(sample) * opacity + 127) / 255);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_lookup_matches_direct_compositing_and_clears_stale_glyphs() {
        let mask: Vec<_> = [0; 16]
            .into_iter()
            .chain((0..=255).map(|n| 0xfeed_0000 ^ (n * 0x010101)).chain([
                0,
                0xff00_0000,
                0xffff_ffff,
            ]))
            .collect();
        for opacity in [0, 40, 100] {
            let base = background(0xabc629, opacity);
            for alpha in [0, 1, 127, 158, 255] {
                let mut reference = vec![base; mask.len()];
                draw_text(&mut reference, &mask, 0x019fc4, alpha);
                let mut cached = vec![0xdead_beef; mask.len()];
                paint_band(&mut cached, &mask, base, 0x019fc4, alpha);
                assert_eq!(reference, cached);
            }
        }
    }

    #[test]
    fn background_is_premultiplied_and_clamped() {
        assert_eq!(background(0xfebc19, 0), 0);
        assert_eq!(background(0xff8040, 50), 0x8080_4020);
        assert_eq!(background(0x010203, 100), 0xff01_0203);
        assert_eq!(background(0xfa3c01, 200), 0xfffa_3c01);
    }

    #[test]
    fn coverage_preserves_antialiasing_and_ignores_gdi_alpha() {
        let mut dst = [0; 4];
        let samples = [0xff00_0000, 0x808080, 0x00ff_ffff, 0xffff_ffff];
        draw_text(&mut dst, &samples, 0xff8040, 255);
        assert_eq!(dst, [0, 0x8080_4020, 0xffff_8040, 0xffff_8040]);
        draw_text(&mut dst, &[0xffffff; 4], 0, 255);
        assert_eq!(dst, [0xff00_0000; 4]);
    }

    #[test]
    fn source_over_handles_clear_translucent_and_solid_surfaces() {
        let mut dst = [0, background(0x0000ff, 50), background(0x0000ff, 100)];
        draw_text(&mut dst, &[0xffffff; 3], 0xff0000, 128);
        assert_eq!(dst, [0x8080_0000, 0xc080_0040, 0xff80_007f]);
        let mut white = [0; 1];
        draw_text(&mut white, &[0x808080], 0xffffff, 128);
        assert_eq!(white, [0x4040_4040]);
    }

    #[test]
    fn text_cannot_paint_outside_the_mask() {
        for opacity in [0, 40, 100] {
            let base = background(0x1a723f, opacity);
            let mut dst = [base; 25];
            let mut mask = [0; 15];
            mask[4] = 0xffffff;
            draw_text(&mut dst[5..20], &mask, 0xff0088, 255);
            for (i, p) in dst.iter().enumerate() {
                assert_eq!(*p, if i == 9 { 0xffff_0088 } else { base });
            }
        }
    }

    #[test]
    fn malformed_or_invisible_input_is_a_noop() {
        let expected = [0xff12_3456; 4];
        let mut dst = expected;
        draw_text(&mut dst, &[0xffffff; 3], 0xffffff, 255);
        draw_text(&mut dst, &[0xffffff; 4], 0xffffff, 0);
        draw_text(&mut dst, &[0xff00_0000; 4], 0xffffff, 255);
        assert_eq!(dst, expected);
    }

    #[test]
    fn every_transparent_edge_uses_only_the_selected_ink() {
        let mask: Vec<_> = (0..=255).map(|v| v * 0x010101).collect();
        for color in [0, 0x010203, 0xff9966, 0x1ed760, 0xffffff] {
            for alpha in [1, 127, 192, 255] {
                let mut dst = [0; 256];
                draw_text(&mut dst, &mask, color, alpha);
                for (i, p) in dst.iter().enumerate() {
                    let a = (i as u32 * u32::from(alpha) + 127) / 255;
                    assert_eq!(p >> 24, a);
                    for shift in [0, 8, 16] {
                        let c = (color >> shift) & 255;
                        assert_eq!((p >> shift) & 255, (c * a + 127) / 255);
                    }
                }
            }
        }
    }
}
