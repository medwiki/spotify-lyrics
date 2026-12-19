//! One metadata row above up to two timed lines. A single scale applies to
//! logical pixel coordinates and type together.
use crate::app::{Alignment, Settings, View};
pub const W: i32 = 752;
pub const H: i32 = 168;
pub const GREEN: u32 = 0x1ed760;
pub const DARK: u32 = 0x121212;
pub const WHITE: u32 = 0xffffff;
pub const DEFAULT_FAMILY: &str = "Segoe UI";
pub const SEPARATOR: char = '·';
pub type Area = [i32; 4];
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Text<'a> {
    pub area: Area,
    pub label: &'a str,
    /// An optional artist beside the title. Give each side its own ellipsis.
    pub detail: Option<&'a str>,
    pub size: i32,
    pub weight: i32,
    pub family: &'a str,
    pub italic: bool,
    pub alignment: Alignment,
    pub color: u32,
    pub alpha: u8,
    pub wrap: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Scene<'a> {
    pub background: u32,
    pub opacity: u8,
    pub panel: Area,
    pub lines: Vec<Text<'a>>,
}

/// Allocate a single row in device pixels using actual GDI text widths.
/// A short credit leaves all spare room for the song title and vice versa.
/// When both are long, reserve two fifths of the text area for the artist.
/// The result is the aligned start offset and the three segment widths.
pub fn header_columns(
    alignment: Alignment,
    width: i32,
    title: i32,
    separator: i32,
    artist: i32,
) -> [i32; 4] {
    let width = width.max(0);
    let separator = separator.clamp(0, width);
    let room = width - separator;
    let title = title.clamp(0, room);
    let artist = artist.clamp(0, room);
    let share = ((i64::from(room) * 3 + 2) / 5) as i32;
    let title = title.min(share.max(room - artist));
    let artist = artist.min(room - title);
    let slack = room - title - artist;
    let start = match alignment {
        Alignment::Left => 0,
        Alignment::Center => slack / 2,
        Alignment::Right => slack,
    };
    [start, title, separator, artist]
}
fn blend(a: u32, b: u32, ratio: u32) -> u32 {
    let ch =
        |s: u32| ((((a >> s) & 255) * (100 - ratio) + ((b >> s) & 255) * ratio + 50) / 100) << s;
    ch(16) | ch(8) | ch(0)
}
fn luminance(rgb: u32) -> f32 {
    let channel = |s| {
        let f = ((rgb >> s) & 255u32) as f32 / 255.;
        if f <= 0.04045 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        }
    };
    channel(16) * 0.2126 + channel(8) * 0.7152 + channel(0) * 0.0722
}
fn contrast(a: u32, b: u32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}
// Keep as much of the sampled hue as possible while making the text readable.
fn readable(base: u32, other: u32, ratio: f32) -> u32 {
    if contrast(base, other) >= ratio {
        return base;
    }
    let goal = if contrast(WHITE, other) > contrast(0, other) {
        WHITE
    } else {
        0
    };
    // Channels move monotonically toward black or white. After the initial
    // failed contrast check, the first passing step can be found by bisection.
    let (mut lo, mut hi) = (1, 50);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if contrast(blend(base, goal, mid * 2), other) >= ratio {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    blend(base, goal, lo * 2)
}
/// GDI's fixed face-name field holds 31 UTF-16 units and its terminator.
fn family_or_default(name: &str) -> &str {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) || name.encode_utf16().count() >= 32 {
        DEFAULT_FAMILY
    } else {
        name
    }
}
pub fn scene<'a>(v: &'a View, s: &'a Settings) -> Scene<'a> {
    let family = family_or_default(&s.font_family);
    let weight = s.font_weight.clamp(1, 1000);
    let smaller = |amount: i32| (weight - amount).max(400.min(weight));
    let alignment = s.alignment;
    let italic = s.font_italic;
    let cover = v.cover;
    let auto_bg = s.cover_background && !s.transparent;
    let mut bg = s.background_color;
    let mut ink = s.lyric_color;
    if let Some(rgb) = cover {
        if auto_bg {
            bg = blend(rgb, DARK, 24);
        }
        if s.cover_lyrics {
            ink = if s.transparent {
                rgb
            } else {
                readable(rgb, bg, 5.5)
            };
        }
    }
    if auto_bg && cover.is_some() {
        bg = readable(bg, ink, 5.5);
    }
    let (title, artist) = (v.title.trim(), v.artist.trim());
    let has_header = !(title.is_empty() && artist.is_empty());
    let header_only = v.primary.is_empty() && v.secondary.is_empty();
    let opacity = if s.transparent || (!has_header && header_only) {
        0
    } else {
        s.opacity
    };
    let boost_next = opacity < 85 || contrast(ink, bg) < 3.5;
    let accent = if opacity == 0 || (bg == DARK && !s.cover_lyrics) {
        GREEN
    } else if auto_bg && cover.is_some() {
        readable(blend(ink, bg, 13), bg, 4.5)
    } else {
        readable(GREEN, bg, 4.5)
    };
    let mut panel = [0, 0, W, H];
    let mut lines = Vec::with_capacity(3);
    let single = !header_only && (v.primary.is_empty() || v.secondary.is_empty());
    if header_only {
        panel = [0, 54, W, 60];
    }
    if single {
        panel = [0, 20, W, 128];
    }
    if has_header {
        lines.push(Text {
            area: [
                30,
                if header_only {
                    68
                } else if single {
                    32
                } else {
                    14
                },
                W - 60,
                30,
            ],
            label: if title.is_empty() { artist } else { title },
            detail: (!title.is_empty() && !artist.is_empty()).then_some(artist),
            size: if header_only { 21 } else { 17 },
            weight: smaller(150),
            family,
            italic,
            alignment,
            color: accent,
            alpha: 255,
            wrap: false,
        });
    }
    if !v.primary.is_empty() {
        let top = if single {
            if !has_header {
                48
            } else {
                63
            }
        } else if !has_header {
            23
        } else {
            44
        };
        lines.push(Text {
            area: [30, top, W - 60, 66],
            label: &v.primary,
            detail: None,
            size: 37,
            weight,
            family,
            italic,
            alignment,
            color: ink,
            alpha: 255,
            wrap: true,
        });
    }
    if !v.secondary.is_empty() {
        let top = if single {
            if !has_header {
                62
            } else {
                72
            }
        } else if !has_header {
            93
        } else {
            110
        };
        lines.push(Text {
            area: [30, top, W - 60, 42],
            label: &v.secondary,
            detail: None,
            size: 26,
            weight: smaller(100),
            family,
            italic,
            alignment,
            color: ink,
            alpha: if single {
                208
            } else if boost_next {
                192
            } else {
                158
            },
            wrap: true,
        });
    }
    Scene {
        background: bg,
        opacity,
        panel,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track() -> View {
        View {
            title: "Title".into(),
            artist: "Artist".into(),
            primary: "Active line".into(),
            secondary: "Next line".into(),
            cover: Some(0xe4b80a),
        }
    }
    #[test]
    fn overlay_only_draws_the_three_text_runs() {
        let v = track();
        let s = Settings::default();
        let scene = scene(&v, &s);
        assert_eq!(
            scene.lines.iter().map(|l| l.label).collect::<Vec<_>>(),
            ["Title", "Active line", "Next line"]
        );
        assert_eq!(scene.lines[0].detail, Some("Artist"));
        assert!(!scene.lines[0].wrap);
        assert!(scene.lines[1..].iter().all(|line| line.detail.is_none()));
        assert_eq!(scene.panel, [0, 0, W, H]);
        assert!(scene.lines[1].size > scene.lines[2].size);
        assert_eq!(scene.lines[1].alpha, 255);
        assert!(scene.lines[2].alpha < 255);
    }
    #[test]
    fn left_center_right_anchors_apply_to_both_parts_together() {
        for (alignment, offset) in [
            (Alignment::Left, 0),
            (Alignment::Center, 124),
            (Alignment::Right, 248),
        ] {
            assert_eq!(
                header_columns(alignment, 400, 100, 12, 40),
                [offset, 100, 12, 40]
            );
        }
    }
    #[test]
    fn long_metadata_keeps_the_shorter_side_and_separator() {
        let left = Alignment::Left;
        assert_eq!(header_columns(left, 420, 1000, 20, 70), [0, 330, 20, 70]);
        assert_eq!(header_columns(left, 420, 90, 20, 1000), [0, 90, 20, 310]);
        assert_eq!(header_columns(left, 420, 900, 20, 1000), [0, 240, 20, 160]);
        assert_eq!(header_columns(left, 0, 900, 20, 1000), [0; 4]);
    }
    #[test]
    fn header_fallback_never_leaves_a_stray_separator() {
        for (title, artist, label, detail) in [
            (" 題名 ", " 名前 ", "題名", Some("名前")),
            (" 題名 ", "", "題名", None),
            (" ", " 名前 ", "名前", None),
        ] {
            let v = View {
                title: title.into(),
                artist: artist.into(),
                ..Default::default()
            };
            let settings = Settings::default();
            let result = scene(&v, &settings);
            assert_eq!(result.lines.len(), 1);
            assert_eq!(result.lines[0].label, label);
            assert_eq!(result.lines[0].detail, detail);
            assert_eq!(result.panel, [0, 54, W, 60]);
            assert_ne!(result.opacity, 0);
        }
    }
    #[test]
    fn transparent_mode_leaves_lyrics_opaque_and_uses_no_key() {
        let v = track();
        for color in [0x010203, 0x000000, 0xffffff, 0x1ed760] {
            let s = Settings {
                lyric_color: color,
                transparent: true,
                ..Default::default()
            };
            let view = scene(&v, &s);
            assert_eq!(view.opacity, 0);
            assert_eq!(view.lines[1].alpha, 255);
            assert_eq!(view.lines[1].color, color);
        }
    }
    #[test]
    fn type_options_apply_to_all_text_runs() {
        let v = View {
            title: "題名".into(),
            artist: "テスト".into(),
            primary: "中文".into(),
            secondary: "다음".into(),
            cover: None,
        };
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            let settings = Settings {
                alignment,
                font_family: "  游ゴシック  ".into(),
                font_italic: true,
                font_weight: 600,
                ..Default::default()
            };
            let style = scene(&v, &settings);
            for run in &style.lines {
                assert_eq!(run.alignment, alignment);
                assert_eq!(run.family, "游ゴシック");
                assert!(run.italic);
                assert_eq!((run.area[0], run.area[2]), (30, W - 60));
            }
            assert_eq!(style.lines[1].weight, 600);
            assert!(style.lines[0].weight <= style.lines[1].weight);
            assert!(style.lines[1].wrap && style.lines[2].wrap);
        }
    }

    #[test]
    fn face_names_fit_win32_utf16_limits() {
        for name in ["", "    ", "A\0B", &"a".repeat(32), &"𠮷".repeat(16)] {
            assert_eq!(family_or_default(name), DEFAULT_FAMILY);
        }
        let name = "A".repeat(31);
        assert_eq!(family_or_default(&name), name);
    }

    #[test]
    fn combination_of_custom_and_cover_colors() {
        let mut v = track();
        for x in [0, 0x080808, 0x12958b, 0xff0c55, 0xfbf3cb, 0xffffff] {
            v.cover = Some(x);
            for ink in [0, 0xffffff, 0x1ed760, 0x8260ae] {
                let s = Settings {
                    lyric_color: ink,
                    ..Default::default()
                };
                let a = scene(&v, &s);
                assert_eq!(a.lines[1].color, ink);
                assert!(contrast(a.background, ink) >= 4.5);
                let custom = Settings {
                    cover_background: false,
                    background_color: x,
                    opacity: 60,
                    ..s
                };
                let b = scene(&v, &custom);
                assert_eq!(b.background, x);
                assert_eq!(b.opacity, 60);
                assert_eq!(b.lines[1].color, ink);
                let themed = Settings {
                    cover_lyrics: true,
                    ..custom
                };
                let c = scene(&v, &themed);
                assert!(contrast(c.lines[1].color, x) >= 4.5);
            }
        }
    }
    #[test]
    fn no_album_cover_uses_configured_background() {
        let mut v = track();
        v.cover = None;
        let theme = Settings {
            background_color: 0x452c33,
            ..Default::default()
        };
        let scene = scene(&v, &theme);
        assert_eq!(scene.background, 0x452c33);
    }
    #[test]
    fn empty_and_short_cues_have_no_blank_card_or_extra_labels() {
        let cfg = Settings::default();
        for flags in 0..16 {
            let v = View {
                title: if flags & 8 == 8 { "Title" } else { "" }.into(),
                artist: if flags & 1 == 1 { "A" } else { "" }.into(),
                primary: if flags & 2 == 2 { "B" } else { "" }.into(),
                secondary: if flags & 4 == 4 { "C" } else { "" }.into(),
                cover: None,
            };
            let result = scene(&v, &cfg);
            if flags == 0 {
                assert_eq!(result.opacity, 0);
            }
            for t in result.lines {
                let [x, y, w, h] = t.area;
                assert!(
                    x >= 0
                        && y >= result.panel[1]
                        && x + w <= W
                        && y + h <= result.panel[1] + result.panel[3]
                );
                assert!(!t.label.is_empty());
            }
        }
    }
}
