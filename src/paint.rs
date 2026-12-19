//! Windows layered-window rendering. GDI rasterizes white text into a mask.
//! Only a premultiplied BGRA buffer is submitted to the desktop compositor.
//! There is no color key, corner region, title bar, or global opacity.
use crate::{
    app::{Alignment, Settings, View},
    layout::{self, Text},
    pixels,
};
use std::{
    ptr::{null, null_mut},
    slice,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::{GetClientRect, UpdateLayeredWindow, ULW_ALPHA},
};

/// Convert between 0xRRGGBB and Windows COLORREF. The operation is symmetric.
pub fn color(rgb: u32) -> u32 {
    (rgb & 0xff00) | ((rgb & 255) << 16) | ((rgb >> 16) & 255)
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    len: usize,
}

impl Surface {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let count = (w as usize).checked_mul(h as usize)?;
        if count > isize::MAX as usize / 4 {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap);
            }
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bitmap);
        if old.is_null() {
            DeleteObject(bitmap);
            DeleteDC(dc);
            return None;
        }
        // Establish initialization before creating any Rust slice over the DIB.
        std::ptr::write_bytes(bits.cast::<u32>(), 0, count);
        Some(Self {
            dc,
            bitmap,
            old,
            bits: bits.cast(),
            len: count,
        })
    }
    unsafe fn data(&mut self) -> &mut [u32] {
        // The top-down 32-bit DIB has no row padding. Flush all GDI writes
        // before touching the data. The DC is private to this UI thread.
        GdiFlush();
        slice::from_raw_parts_mut(self.bits, self.len)
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn face_name(family: &str) -> [u16; 32] {
    let mut name = [0u16; 32];
    for (slot, ch) in name[..31].iter_mut().zip(family.encode_utf16()) {
        *slot = ch;
    }
    name
}

// Resolve an unavailable user font explicitly. Otherwise GDI can silently
// select a different family, particularly on a second machine.
unsafe fn installed_face(dc: HDC, family: &str) -> [u16; 32] {
    if family == layout::DEFAULT_FAMILY {
        return face_name(family);
    }
    unsafe extern "system" fn first(
        _: *const LOGFONTW,
        _: *const TEXTMETRICW,
        _: u32,
        ctx: LPARAM,
    ) -> i32 {
        // EnumFontFamiliesExW is synchronous. The context points at the
        // local flag below until the callback returns.
        *(ctx as *mut bool) = true;
        0
    }
    let filter = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        lfFaceName: face_name(family),
        ..Default::default()
    };
    let mut found = false;
    EnumFontFamiliesExW(
        dc,
        &filter,
        Some(first),
        (&mut found as *mut bool) as LPARAM,
        0,
    );
    if found {
        filter.lfFaceName
    } else {
        face_name(layout::DEFAULT_FAMILY)
    }
}

/// Restoring the selection before deleting it also covers early returns from
/// the header drawing and measurement paths.
struct SelectedFont {
    dc: HDC,
    old: HGDIOBJ,
    font: HFONT,
}
impl SelectedFont {
    unsafe fn new(dc: HDC, spec: &LOGFONTW) -> Option<Self> {
        let font = CreateFontIndirectW(spec);
        if font.is_null() {
            return None;
        }
        let old = SelectObject(dc, font);
        if old.is_null() {
            DeleteObject(font);
            return None;
        }
        Some(Self { dc, old, font })
    }
}
impl Drop for SelectedFont {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.font);
        }
    }
}

fn encode(text: &str, out: &mut Vec<u16>) {
    out.clear();
    for ch in text.chars().take(2048) {
        let ch = if ch.is_control() { ' ' } else { ch };
        out.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
}

unsafe fn header(
    dc: HDC,
    area: RECT,
    alignment: Alignment,
    title: &[u16],
    artist: &[u16],
    font_size: i32,
) {
    let separator = [layout::SEPARATOR as u16];
    let single = DT_SINGLELINE | DT_NOPREFIX;
    let measure = |s: &[u16]| {
        let mut r = area;
        DrawTextW(dc, s.as_ptr(), s.len() as i32, &mut r, single | DT_CALCRECT);
        r.right - r.left
    };
    let widths = [measure(title), measure(&separator), measure(artist)];
    let [offset, a, b, c] = layout::header_columns(
        alignment,
        area.right - area.left,
        widths[0],
        widths[1] + font_size,
        widths[2],
    );
    let mut left = area.left + offset;
    for (text, w, natural, align) in [
        (title, a, widths[0], DT_LEFT),
        (&separator[..], b, widths[1], DT_CENTER),
        (artist, c, widths[2], DT_LEFT),
    ] {
        if w > 0 {
            let mut target = RECT {
                left,
                right: left + w,
                ..area
            };
            let overflow = if w < natural {
                DT_END_ELLIPSIS
            } else {
                DT_NOCLIP
            };
            DrawTextW(
                dc,
                text.as_ptr(),
                text.len() as i32,
                &mut target,
                single | DT_VCENTER | align | overflow,
            );
        }
        left += w;
    }
}

unsafe fn draw_mask(
    dc: HDC,
    line: &Text<'_>,
    scale: f64,
    face: [u16; 32],
    scratch: &mut [Vec<u16>; 2],
) -> Option<()> {
    let px = |x: i32| (x as f64 * scale).round() as i32;
    let [x, y, w, h] = line.area;
    let mut area = RECT {
        left: px(x),
        right: px(x + w),
        top: px(y),
        bottom: px(y + h),
    };
    let (width, height) = (area.right - area.left, area.bottom - area.top);
    let [text, detail] = scratch;
    encode(line.label, text);
    if let Some(artist) = line.detail {
        encode(artist, detail);
    }
    let count = text.len() as i32;
    let mut size = px(line.size).max(1);
    let minimum = px(if line.wrap { (h / 3).clamp(13, 16) } else { 13 }).max(1);
    let wrap_at = px((h * 2 / 5).min(26)).max(minimum);
    let align = match line.alignment {
        Alignment::Left => DT_LEFT,
        Alignment::Center => DT_CENTER,
        Alignment::Right => DT_RIGHT,
    };
    let mut spec = LOGFONTW {
        lfFaceName: face,
        lfWeight: line.weight,
        lfItalic: u8::from(line.italic),
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: ANTIALIASED_QUALITY,
        ..Default::default()
    };
    loop {
        spec.lfHeight = -size;
        let _selected = SelectedFont::new(dc, &spec)?;
        if line.detail.is_some() {
            header(dc, area, line.alignment, text, detail, size);
            return Some(());
        }
        // Measure using the same API as the final render. Drawing uses the
        // original column width so each wrapped row follows the chosen anchor.
        let mut one = area;
        let single = DT_NOPREFIX | DT_SINGLELINE;
        DrawTextW(dc, text.as_ptr(), count, &mut one, single | DT_CALCRECT);
        let (tw, th) = (one.right - one.left, one.bottom - one.top);
        let fits = tw <= width && th <= height;
        let mut flags = single | DT_VCENTER | align;
        let mut draw = fits;
        if !fits && line.wrap && size <= wrap_at {
            let mut check = area;
            let fmt = DT_WORDBREAK | DT_NOPREFIX;
            DrawTextW(dc, text.as_ptr(), count, &mut check, fmt | DT_CALCRECT);
            let used = check.bottom - check.top;
            if used > 0 && used <= height && check.right - check.left <= width {
                area.top += (height - used) / 2;
                flags = fmt | align;
                draw = true;
            }
        }
        // Preserve small italic overhangs within the reserved side margins.
        if draw {
            flags |= DT_NOCLIP;
        } else if size <= minimum {
            flags |= DT_END_ELLIPSIS;
            draw = true;
        }
        if draw {
            DrawTextW(dc, text.as_ptr(), count, &mut area, flags);
            return Some(());
        }
        let fit = (size as i64 * width as i64 / i64::from(tw.max(1))) as i32;
        size = if line.wrap && size <= wrap_at {
            size - 1
        } else if line.wrap {
            fit.max(wrap_at)
        } else {
            fit
        }
        .min(size - 1)
        .max(minimum);
    }
}

/// Geometry and font attributes of a rendered mask band. Colors can change
/// independently without invalidating the antialiased glyphs.
#[derive(PartialEq, Eq)]
struct MaskStyle {
    area: layout::Area,
    size: i32,
    weight: i32,
    italic: bool,
    alignment: Alignment,
    wrap: bool,
}
impl From<&Text<'_>> for MaskStyle {
    fn from(t: &Text<'_>) -> Self {
        Self {
            area: t.area,
            size: t.size,
            weight: t.weight,
            italic: t.italic,
            alignment: t.alignment,
            wrap: t.wrap,
        }
    }
}

struct CachedRow {
    style: MaskStyle,
    label: String,
    detail: Option<String>,
}

impl CachedRow {
    fn matches(&self, t: &Text<'_>) -> bool {
        self.style == MaskStyle::from(t)
            && self.label == t.label
            && self.detail.as_deref() == t.detail
    }
}
struct Frame {
    size: (i32, i32),
    image: Surface,
    mask: Surface,
    rows: Vec<CachedRow>,
}
impl Frame {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        let image = Surface::new(w, h)?;
        let mask = Surface::new(w, h)?;
        SetBkMode(mask.dc, TRANSPARENT as i32);
        SetTextColor(mask.dc, 0xffffff);
        Some(Self {
            size: (w, h),
            image,
            mask,
            rows: Vec::with_capacity(3),
        })
    }
}

/// The UI thread owns exactly one pair of DIBs, reused until the overlay
/// changes size. Both DCs and both bitmaps are released with the renderer.
#[derive(Default)]
pub struct Renderer {
    frame: Option<Frame>,
    family: Option<([u16; 32], [u16; 32])>,
    scratch: [Vec<u16>; 2],
}

impl Renderer {
    unsafe fn compose(&mut self, w: i32, h: i32, v: &View, s: &Settings) -> Option<&mut Surface> {
        if self.frame.as_ref().is_none_or(|f| f.size != (w, h)) {
            self.frame = Some(Frame::new(w, h)?);
        }
        let frame = self.frame.as_mut()?;
        if v.empty() {
            frame.rows.clear();
            frame.image.data().fill(0);
            return Some(&mut frame.image);
        }
        let style = layout::scene(v, s);
        let Some(first) = style.lines.first() else {
            frame.rows.clear();
            frame.image.data().fill(0);
            return Some(&mut frame.image);
        };
        let requested = face_name(first.family);
        let face = match self.family {
            Some((name, installed)) if name == requested => installed,
            _ => {
                frame.rows.clear();
                let installed = installed_face(frame.mask.dc, first.family);
                self.family = Some((requested, installed));
                installed
            }
        };
        let scale = w as f64 / layout::W as f64;
        let y_px = |y: i32| ((y as f64 * scale).round() as i32).clamp(0, h);
        let row = |y: i32| y_px(y) as usize * w as usize;
        let band = |line: &Text<'_>| row(line.area[1])..row(line.area[1] + line.area[3]);
        // Each mask band spans the full width. Moving any line may overwrite
        // the previous contents of a different band, invalidating all of them.
        if frame.rows.len() != style.lines.len()
            || frame
                .rows
                .iter()
                .zip(&style.lines)
                .any(|(r, t)| r.style.area != t.area)
        {
            frame.rows.clear();
        }
        let mut dirty = [false; 3];
        for (i, line) in style.lines.iter().enumerate() {
            dirty[i] = frame.rows.get(i).is_none_or(|r| !r.matches(line));
        }
        if dirty.contains(&true) {
            let bits = frame.mask.data();
            for (i, line) in style.lines.iter().enumerate() {
                if dirty[i] {
                    bits[band(line)].fill(0);
                }
            }
            let dc = frame.mask.dc;
            for (i, line) in style.lines.iter().enumerate() {
                if !dirty[i] {
                    continue;
                }
                let y = line.area[1];
                // Limit italic overhang to this row so it cannot corrupt an
                // unchanged neighboring row, even with unusual fonts.
                let clip = IntersectClipRect(dc, 0, y_px(y), w, y_px(y + line.area[3]));
                let ok = clip != 0 && draw_mask(dc, line, scale, face, &mut self.scratch).is_some();
                let cleared = SelectClipRgn(dc, null_mut()) != 0;
                if !ok || !cleared {
                    frame.rows.clear();
                    return None;
                }
                let cached = CachedRow {
                    style: MaskStyle::from(line),
                    label: line.label.into(),
                    detail: line.detail.map(str::to_owned),
                };
                if i < frame.rows.len() {
                    frame.rows[i] = cached;
                } else {
                    frame.rows.push(cached);
                }
            }
        }

        let coverage = frame.mask.data();
        let dst = frame.image.data();
        let bg = pixels::background(style.background, style.opacity);
        let panel_start = row(style.panel[1]);
        let panel_end = row(style.panel[1] + style.panel[3]);
        dst[..panel_start].fill(0);
        dst[panel_end..].fill(0);
        let mut cursor = panel_start;
        for line in &style.lines {
            let range = band(line);
            dst[cursor..range.start].fill(bg);
            cursor = range.end;
            pixels::paint_band(
                &mut dst[range.clone()],
                &coverage[range],
                bg,
                line.color,
                line.alpha,
            );
        }
        dst[cursor..panel_end].fill(bg);
        Some(&mut frame.image)
    }

    /// Commit the complete frame in one operation without moving the window.
    pub unsafe fn present(&mut self, hwnd: HWND, v: &View, s: &Settings) -> bool {
        let mut area = RECT::default();
        if GetClientRect(hwnd, &mut area) == 0 {
            return false;
        }
        let size = SIZE {
            cx: area.right,
            cy: area.bottom,
        };
        let Some(img) = self.compose(size.cx, size.cy, v, s) else {
            return false;
        };
        let mix = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            hwnd,
            null_mut(),
            null(),
            &size,
            img.dc,
            &POINT::default(),
            0,
            &mix,
            ULW_ALPHA,
        ) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colors_round_trip() {
        assert_eq!(color(0x1ed760), 0x60d71e);
        assert_eq!(color(color(0x74a4e1)), 0x74a4e1);
    }
    #[test]
    fn actual_gdi_mask_keeps_the_four_corners_clean() {
        let v = View {
            title: "Title".into(),
            artist: "Artist".into(),
            primary: "UTF-8 • テスト".into(),
            secondary: "Next cue".into(),
            cover: None,
        };
        for (w, h) in [(752, 168), (940, 210), (1504, 336)] {
            for transparent in [false, true] {
                let s = Settings {
                    transparent,
                    cover_background: false,
                    lyric_color: 0x010203,
                    background_color: 0xffffff,
                    ..Default::default()
                };
                let mut renderer = Renderer::default();
                let surface = unsafe { renderer.compose(w, h, &v, &s) }.unwrap();
                let data = unsafe { surface.data() };
                for i in [0, w - 1, w * (h - 1), w * h - 1] {
                    assert_eq!(data[i as usize], if transparent { 0 } else { 0xffffffff });
                }
                assert!(data.contains(&0xff010203));
            }
        }
    }

    #[test]
    fn unavailable_font_falls_back_to_segoe_ui() {
        let surface = unsafe { Surface::new(24, 24) }.unwrap();
        let found = unsafe { installed_face(surface.dc, "LyricPane absent face 9812") };
        assert_eq!(found, face_name(layout::DEFAULT_FAMILY));
    }

    #[test]
    fn reused_surfaces_match_fresh_renders_across_cue_and_style_changes() {
        let mut renderer = Renderer::default();
        let mut v = View {
            title: "An unusually long title ".repeat(30),
            artist: "名前".into(),
            primary: "A long first cue".into(),
            secondary: "Next".into(),
            cover: None,
        };
        let mut s = Settings::default();
        let mut image = null_mut();
        for step in 0..8 {
            match step {
                1 => v.primary = "A".into(),
                2 => s.transparent = true,
                3 => v.artist = "Another artist".into(),
                4 => s.alignment = Alignment::Right,
                5 => v.secondary.clear(),
                6 => v.primary.clear(),
                7 => v = View::default(),
                _ => {}
            }
            let mut fresh = Renderer::default();
            unsafe {
                let result = renderer.compose(layout::W, layout::H, &v, &s).unwrap();
                if step == 0 {
                    image = result.bitmap;
                }
                assert_eq!(result.bitmap, image);
                let reference = fresh.compose(layout::W, layout::H, &v, &s).unwrap();
                let data = result.data();
                assert!(data == reference.data(), "residual pixels at step {step}");
                if v.empty() {
                    assert!(data.iter().all(|&p| p == 0));
                }
            }
        }
    }

    #[test]
    fn transparent_gdi_renders_use_only_the_selected_rgb() {
        let v = View {
            primary: "Aテスト 中文".into(),
            ..Default::default()
        };
        let s = Settings {
            transparent: true,
            lyric_color: 0xff007f,
            font_italic: true,
            ..Default::default()
        };
        let mut renderer = Renderer::default();
        let surface = unsafe { renderer.compose(layout::W, layout::H, &v, &s) }.unwrap();
        let data = unsafe { surface.data() };
        assert!(data.iter().any(|&p| p != 0));
        for &p in data.iter() {
            let a = p >> 24;
            assert_eq!((p >> 16) & 255, a);
            assert_eq!((p >> 8) & 255, 0);
            assert_eq!(p & 255, (a * 127 + 127) / 255);
        }
    }

    #[test]
    fn gdi_aligns_every_line_to_the_same_side() {
        let v = View {
            title: "Title".into(),
            artist: "A".into(),
            primary: "Test".into(),
            secondary: "Next".into(),
            cover: None,
        };
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            let s = Settings {
                transparent: true,
                alignment,
                ..Default::default()
            };
            let mut renderer = Renderer::default();
            let surface = unsafe { renderer.compose(layout::W, layout::H, &v, &s) }.unwrap();
            let data = unsafe { surface.data() };
            for run in layout::scene(&v, &s).lines {
                let [_, y, _, height] = run.area;
                let band = &data[(y * layout::W) as usize..((y + height) * layout::W) as usize];
                let (mut left, mut right) = (layout::W, 0);
                for (i, p) in band.iter().enumerate() {
                    if *p != 0 {
                        let x = i as i32 % layout::W;
                        left = left.min(x);
                        right = right.max(x);
                    }
                }
                assert!(left <= right);
                match alignment {
                    Alignment::Left => assert!(left < 50),
                    Alignment::Right => assert!(right > layout::W - 50),
                    Alignment::Center => assert!((left + right - layout::W).abs() < 20),
                }
            }
        }
    }
}
