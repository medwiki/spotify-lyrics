//! Platform-independent playback, persistence and presentation state.
use crate::{
    lookup::Error,
    lrc::{self, Line},
    media::{Snapshot, Status},
    providers::Provider,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Alignment {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Settings {
    pub online: Option<bool>,
    pub provider: Option<Provider>,
    pub alignment: Alignment,
    pub font_family: String,
    pub font_weight: i32,
    pub font_italic: bool,
    pub scale: i32,
    pub opacity: u8,
    pub offset: i64,
    #[serde(alias = "minimal")]
    pub transparent: bool,
    pub lyric_color: u32,
    pub background_color: u32,
    pub cover_background: bool,
    pub cover_lyrics: bool,
    pub position: Option<(i32, i32)>,
    pub preferred: BTreeMap<String, Provider>,
    pub files: BTreeMap<String, PathBuf>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            online: None,
            provider: None,
            alignment: Alignment::Left,
            font_family: crate::layout::DEFAULT_FAMILY.into(),
            font_weight: 800,
            font_italic: false,
            scale: 100,
            opacity: 100,
            offset: 0,
            transparent: false,
            lyric_color: 0xffffff,
            background_color: 0x121212,
            cover_background: true,
            cover_lyrics: false,
            position: None,
            preferred: BTreeMap::new(),
            files: BTreeMap::new(),
        }
    }
}
impl Settings {
    pub fn needs_cover(&self) -> bool {
        self.cover_lyrics || (self.cover_background && !self.transparent)
    }
    fn source(&self, song: &Song) -> Provider {
        match self.provider.unwrap_or(Provider::LrcLib) {
            Provider::Auto => self
                .preferred
                .get(&song.key())
                .copied()
                .filter(|p| p.is_catalog())
                .unwrap_or(Provider::Auto),
            other => other,
        }
    }
    pub fn read(path: &Path) -> Self {
        let mut s: Self = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.scale = s.scale.clamp(70, 180);
        s.font_weight = s.font_weight.clamp(1, 1000);
        if s.font_family.trim().is_empty()
            || s.font_family.encode_utf16().count() >= 32
            || s.font_family.chars().any(char::is_control)
        {
            s.font_family = crate::layout::DEFAULT_FAMILY.into();
        }
        s.opacity = s.opacity.clamp(10, 100);
        s.lyric_color &= 0xFFFFFF;
        s.background_color &= 0xFFFFFF;
        s.offset = s.offset.clamp(-30_000, 30_000);
        s
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub album: String,
}
impl From<&Snapshot> for Song {
    fn from(s: &Snapshot) -> Self {
        Self {
            title: s.title.clone(),
            artist: s.artist.clone(),
            album: s.album.clone(),
        }
    }
}
impl Song {
    // A stable key for filenames linked explicitly by the user. No lookup log.
    pub fn key(&self) -> String {
        let mut hash = 0xcbf29ce484222325_u64;
        for s in [&self.title, &self.artist, &self.album] {
            for b in s.to_lowercase().bytes().chain([0]) {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
        format!("{hash:016x}")
    }
}

pub fn load_file(path: &Path) -> Result<Vec<Line>, &'static str> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
    {
        return Err("Choose a timed .lrc file.");
    }
    let mut data = String::new();
    const MAX: u64 = 2 * 1024 * 1024;
    fs::File::open(path)
        .map_err(|_| "Cannot open this file. Choose it again.")?
        .take(MAX + 1)
        .read_to_string(&mut data)
        .map_err(|_| "Save the .lrc file as UTF-8.")?;
    if data.len() as u64 > MAX {
        return Err("This file exceeds 2 MB.");
    }
    let lines = lrc::parse(&data);
    if !lines.iter().any(|l| !l.text.is_empty()) {
        return Err("No timed lines found. Use [mm:ss.xx] timestamps.");
    }
    Ok(lines)
}

#[derive(Debug)]
pub struct Request {
    pub provider: Provider,
    pub id: u64,
    pub song: Song,
    pub duration_ms: i64,
}
pub type Answer = Result<(Provider, Vec<Line>), Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Local,
    Online(Provider),
    Demo,
}
enum Lyrics {
    None,
    Loading,
    Ready(Source, Vec<Line>),
    Failed(Error),
    FileError(&'static str),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub title: String,
    pub artist: String,
    pub primary: String,
    pub secondary: String,
    pub cover: Option<u32>,
}
impl View {
    pub fn empty(&self) -> bool {
        self.title.is_empty()
            && self.artist.is_empty()
            && self.primary.is_empty()
            && self.secondary.is_empty()
    }
}

fn lookup_file(root: &Path, song: &Song) -> Option<PathBuf> {
    // Build a single plain filename. Spotify metadata cannot supply paths.
    if song.artist.is_empty() || song.title.is_empty() {
        return None;
    }
    let file = format!("{} - {}.lrc", song.artist, song.title)
        .replace(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c), "_");
    if file.encode_utf16().count() > 255 {
        return None;
    }
    let path = root.join(file);
    path.is_file().then_some(path)
}

pub struct Model {
    pub config: Settings,
    pub status: Status,
    pub generation: u64,
    lyrics: Lyrics,
    due: Option<Instant>,
    requested_duration: Option<i64>,
    duration_retried: bool,
    pub demo: bool,
    pub local_dir: Option<PathBuf>,
}
impl Model {
    pub fn new(config: Settings) -> Self {
        Self {
            config,
            status: Status::Waiting,
            generation: 0,
            lyrics: Lyrics::None,
            due: None,
            requested_duration: None,
            duration_retried: false,
            demo: false,
            local_dir: std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("Lyrics"))),
        }
    }
    pub fn demo(now: Instant) -> Self {
        let config = Settings {
            online: Some(false),
            ..Default::default()
        };
        let mut model = Self::new(config);
        model.demo = true;
        model.status = Status::Playback(Snapshot {
            title: "LyricPane".into(),
            artist: "Sample Artist".into(),
            cover: Some(0x28685B),
            album: String::new(),
            duration_ms: 20_000,
            position_ms: 0,
            playing: true,
            captured: now,
        });
        let text = concat!(
            "[00:00]Your current line appears here\n",
            "[00:05]The next line follows below\n",
            "[00:10]Drag to move the overlay\n",
            "[00:15]Right-click to change settings"
        );
        model.lyrics = Lyrics::Ready(Source::Demo, lrc::parse(text));
        model
    }
    pub fn song(&self) -> Option<Song> {
        if let Status::Playback(s) = &self.status {
            Some(Song::from(s))
        } else {
            None
        }
    }
    pub fn receive(&mut self, status: Status, now: Instant) {
        let changed = match (&self.status, &status) {
            (Status::Playback(a), Status::Playback(b)) => {
                a.title != b.title || a.artist != b.artist || a.album != b.album
            }
            (Status::Playback(_), _) | (_, Status::Playback(_)) => true,
            _ => false,
        };
        self.status = status;
        if changed {
            self.duration_retried = false;
            self.reload(now);
        } else if let (Status::Playback(s), Some(last)) = (&self.status, self.requested_duration) {
            // The Windows timeline sometimes arrives after the title. Repeat
            // a metadata-only lookup once if a better signature is now known.
            // Reuse a successful result if the late duration confirms the cue
            // range. Re-querying here would blank the overlay during playback.
            let plausible = matches!(&self.lyrics, Lyrics::Ready(Source::Online(_), lines)
                if last <= 0 && lines.iter().rev().find(|line|!line.text.is_empty()).is_some_and(|cue|
                    cue.at_ms <= s.duration_ms.saturating_add(3000)
                    && cue.at_ms >= s.duration_ms.saturating_mul(3)/5));
            if plausible && s.duration_ms > 0 {
                self.requested_duration = Some(s.duration_ms);
            } else if !self.duration_retried
                && s.duration_ms > 0
                && (last <= 0 || s.duration_ms.abs_diff(last) > 2000)
            {
                self.duration_retried = true;
                self.reload(now);
            }
        }
    }
    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.due = None;
        self.requested_duration = None;
    }
    pub fn reload(&mut self, now: Instant) {
        if self.demo {
            return;
        }
        self.cancel();
        self.lyrics = Lyrics::None;
        let Some(song) = self.song() else { return };
        let local = self.config.files.get(&song.key()).cloned().or_else(|| {
            self.local_dir
                .as_deref()
                .and_then(|dir| lookup_file(dir, &song))
        });
        if let Some(path) = local {
            self.lyrics = match load_file(&path) {
                Ok(lines) => Lyrics::Ready(Source::Local, lines),
                Err(msg) => Lyrics::FileError(msg),
            };
        } else if self.config.online == Some(true) {
            self.lyrics = Lyrics::Loading;
            self.due = Some(now + Duration::from_millis(450));
        }
    }
    pub fn link(&mut self, path: PathBuf) -> Result<(), &'static str> {
        if self.demo {
            return Err("File linking is disabled in preview mode.");
        }
        let song = self.song().ok_or("Play a song in Spotify first.")?;
        let lines = load_file(&path)?;
        self.cancel();
        self.config.files.insert(song.key(), path);
        self.config.online.get_or_insert(false);
        self.lyrics = Lyrics::Ready(Source::Local, lines);
        Ok(())
    }
    pub fn request(&mut self, now: Instant) -> Option<Request> {
        if self.due.is_some_and(|t| t <= now) {
            self.due = None;
            if let Status::Playback(s) = &self.status {
                self.requested_duration = Some(s.duration_ms);
                let song = Song::from(s);
                return Some(Request {
                    provider: self.config.source(&song),
                    id: self.generation,
                    song,
                    duration_ms: s.duration_ms,
                });
            }
        }
        None
    }
    pub fn accept(&mut self, id: u64, answer: Answer) {
        if id != self.generation || !matches!(self.lyrics, Lyrics::Loading) {
            return;
        }
        self.lyrics = match answer {
            Ok((p, lines)) => Lyrics::Ready(Source::Online(p), lines),
            Err(e) => Lyrics::Failed(e),
        }
    }
    /// Keep operational messages in the tray and its menu only.
    pub fn status_text(&self) -> &str {
        match &self.status {
            Status::Waiting => "Waiting for Spotify desktop",
            Status::Error(e) => e,
            Status::Playback(_) => match &self.lyrics {
                Lyrics::None => "Local mode · Link a timed .lrc file",
                Lyrics::Loading => "Looking for synced lyrics…",
                Lyrics::Failed(e) => match e {
                    Error::Network => "Lyrics service unavailable · Check your connection",
                    Error::RateLimited => "Rate limited · Retry later",
                    Error::InvalidData => "Could not read synced lyrics",
                    Error::Instrumental => "Instrumental track",
                    Error::Unsynced => "Only untimed lyrics found",
                    Error::NotFound => "No matching lyrics found",
                },
                Lyrics::FileError(e) => e,
                Lyrics::Ready(Source::Online(p), _) => match p {
                    Provider::LrcLib => "Synced lyrics · LRCLIB",
                    Provider::LrcApi => "Synced lyrics · LrcAPI",
                    Provider::Amll => "Synced lyrics · AMLL TTML DB",
                    Provider::Better => "Synced lyrics · Better Lyrics",
                    Provider::LyricsDb => "Synced lyrics · LyricsDB",
                    Provider::NetEase => "Synced lyrics · NetEase Cloud Music",
                    Provider::Auto | Provider::Classic | Provider::Apple => "Synced lyrics",
                },
                Lyrics::Ready(Source::Local, _) => "Synced lyrics · Local file",
                Lyrics::Ready(Source::Demo, _) => "Silent preview",
            },
        }
    }
    /// Reuse the text buffers and wake next at a cue, preview loop or pending lookup.
    /// A paused or idle session needs no clock ticks.
    pub fn refresh(&self, view: &mut View, now: Instant) -> (bool, Option<Duration>) {
        let Status::Playback(s) = &self.status else {
            let changed = !view.empty();
            if changed {
                *view = View::default();
            }
            return (changed, None);
        };
        let mut delay = self.due.map(|when| when.saturating_duration_since(now));
        let (mut primary, mut secondary) = ("", "");
        if let Lyrics::Ready(_, lines) = &self.lyrics {
            let position = if self.demo {
                now.saturating_duration_since(s.captured).as_millis() as i64 % s.duration_ms
            } else {
                s.position_at(now)
            };
            let clock = position.saturating_add(self.config.offset);
            let index = lrc::current_index(lines, clock);
            if let Some(i) = index {
                primary = &lines[i].text;
            }
            let upcoming = &lines[index.map_or(0, |i| i + 1)..];
            if let Some(line) = upcoming.iter().find(|line| !line.text.is_empty()) {
                secondary = &line.text;
            }
            if s.playing {
                // Blank cues must also fire, otherwise the last line lingers.
                let next = upcoming.first().map(|l| l.at_ms.saturating_sub(clock));
                let remaining = s.duration_ms.saturating_sub(position);
                let wait = if self.demo {
                    Some(next.unwrap_or(remaining).min(remaining))
                } else {
                    next.filter(|&ms| s.duration_ms <= 0 || ms <= remaining)
                };
                delay = wait.map(|ms| Duration::from_millis(ms.max(1) as u64));
            }
        }
        let mut changed = view.cover != s.cover;
        view.cover = s.cover;
        for (dst, src) in [
            (&mut view.title, s.title.as_str()),
            (&mut view.artist, s.artist.as_str()),
            (&mut view.primary, primary),
            (&mut view.secondary, secondary),
        ] {
            if dst != src {
                src.clone_into(dst);
                changed = true;
            }
        }
        (changed, delay)
    }
    #[cfg(test)]
    fn view(&self, now: Instant) -> View {
        let mut v = View::default();
        self.refresh(&mut v, now);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(title: &str, t: Instant) -> Status {
        Status::Playback(Snapshot {
            title: title.into(),
            artist: "Test".into(),
            cover: None,
            album: "".into(),
            duration_ms: 60000,
            position_ms: 0,
            playing: true,
            captured: t,
        })
    }
    #[test]
    fn consent_and_rapid_skipping() {
        let t = Instant::now();
        let later = t + Duration::from_secs(1);
        let mut m = Model::new(Settings::default());
        assert!(m.view(t).empty());
        m.receive(track("A", t), t);
        assert!(m.request(later).is_none());
        m.config.online = Some(true);
        m.reload(t);
        let a = m.request(later).unwrap();
        assert_eq!(a.song.title, "A");
        assert_eq!(a.duration_ms, 60000);
        m.receive(track("B", later), later);
        m.receive(track("C", later), later);
        assert!(m.request(later).is_none());
        let c = m.request(later + Duration::from_secs(1)).unwrap();
        assert_eq!(c.song.title, "C");
        m.accept(a.id, Ok((Provider::LrcLib, lrc::parse("[00:00]A"))));
        assert!(m.view(later).primary.is_empty());
        m.accept(c.id, Ok((Provider::LrcLib, lrc::parse("[00:00]C"))));
        assert_eq!(m.view(later).primary, "C");
        m.receive(Status::Waiting, later);
        assert!(m.view(later).primary.is_empty());
    }
    #[test]
    fn delayed_duration_gets_one_fresh_lookup_and_disabling_online_cancels_it() {
        let t = Instant::now();
        let mut m = Model::new(Settings {
            online: Some(true),
            ..Default::default()
        });
        let mut unknown = track("A", t);
        if let Status::Playback(s) = &mut unknown {
            s.duration_ms = 0;
        }
        m.receive(unknown, t);
        assert_eq!(m.view(t).artist, "Test");
        let first = m.request(t + Duration::from_secs(1)).unwrap();
        assert_eq!(first.duration_ms, 0);
        let t = t + Duration::from_secs(2);
        m.receive(track("A", t), t);
        let better = m.request(t + Duration::from_secs(1)).unwrap();
        assert_eq!(better.duration_ms, 60_000);
        assert_ne!(better.id, first.id);
        m.receive(track("A", t), t);
        assert!(m.request(t + Duration::from_secs(2)).is_none());
        m.config.online = Some(false);
        m.reload(t);
        m.accept(better.id, Ok((Provider::LrcLib, lrc::parse("[00:00]A"))));
        assert!(m.view(t).primary.is_empty());
        assert!(m.request(t + Duration::from_secs(2)).is_none());
    }
    #[test]
    fn local_links_override_late_replies_and_survive_restart() {
        let t = Instant::now();
        let dir = std::env::temp_dir().join(format!("lyricpane-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("テスト.lrc");
        fs::write(&file, "[00:00.10]A\n[00:04.00]\n[00:06.00]B").unwrap();
        let config = dir.join("settings.json");
        let mut m = Model::new(Settings {
            online: Some(true),
            ..Default::default()
        });
        m.receive(track("X", t), t);
        let req = m.request(t + Duration::from_secs(1)).unwrap();
        m.link(file.clone()).unwrap();
        m.accept(req.id, Err(Error::NotFound));
        assert_eq!(m.view(t).secondary, "A");
        m.config.offset = 100;
        assert_eq!(m.view(t).primary, "A");
        assert_eq!(m.view(t).secondary, "B");
        m.config.save(&config).unwrap();
        m.config.save(&config).unwrap();
        let mut m = Model::new(Settings::read(&config));
        m.receive(track("X", t), t);
        assert_eq!(m.view(t).primary, "A");
        assert!(m.request(t + Duration::from_secs(1)).is_none());
        fs::remove_file(file).unwrap();
        m.reload(t);
        assert!(m.view(t).primary.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn preview_loops_and_shows_two_lines() {
        let t = Instant::now();
        let m = Model::demo(t);
        assert_eq!(
            m.view(t).secondary,
            m.view(t + Duration::from_secs(5)).primary
        );
        assert_eq!(m.view(t), m.view(t + Duration::from_secs(20)));
    }

    #[test]
    fn title_and_artist_remain_visible_during_lookup_and_on_error() {
        let t = Instant::now();
        let mut m = Model::new(Settings {
            online: Some(true),
            ..Default::default()
        });
        m.receive(track("Song title", t), t);
        let expected = View {
            title: "Song title".into(),
            artist: "Test".into(),
            ..View::default()
        };
        assert_eq!(m.view(t), expected);
        let req = m.request(t + Duration::from_secs(1)).unwrap();
        m.accept(req.id, Err(Error::Unsynced));
        assert_eq!(m.view(t), expected);
        assert!(m.status_text().contains("untimed"));
        m.receive(Status::Error("lost session".into()), t);
        assert!(m.view(t).empty());
        assert_eq!(m.status_text(), "lost session");
    }
    #[test]
    fn auto_local_match_uses_one_safe_filename_and_skips_network() {
        let t = Instant::now();
        let folder = std::env::temp_dir().join(format!("lyricpane-auto-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("Test - A_B_C_.lrc");
        fs::write(&file, "[00:00.01]Test cue").unwrap();
        let mut m = Model::new(Settings {
            online: Some(true),
            ..Default::default()
        });
        m.local_dir = Some(folder.clone());
        m.receive(track("A/B:C?", t), t);
        assert!(m.request(t + Duration::from_secs(1)).is_none());
        assert_eq!(m.view(t + Duration::from_secs(2)).primary, "Test cue");
        assert!(m.status_text().contains("Local"));
        fs::remove_file(file).unwrap();
        fs::remove_dir(folder).unwrap();
    }
    #[test]
    fn old_settings_import_and_theme_roundtrip() {
        let v: Settings = serde_json::from_str(
            r#"{"minimal":true,"online":false,"offset":200,"files":{"k":"test.lrc"}}"#,
        )
        .unwrap();
        assert!(v.transparent && v.cover_background);
        assert_eq!(v.offset, 200);
        assert_eq!(v.files.len(), 1);
        let s = Settings {
            lyric_color: 0x1ed760,
            background_color: 0x421566,
            cover_background: false,
            opacity: 50,
            ..v
        };
        let copy: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(copy.lyric_color, 0x1ed760);
        assert_eq!(copy.background_color, 0x421566);
        assert!(copy.transparent && !copy.cover_background);
        assert_eq!(copy.opacity, 50);
    }

    #[test]
    fn upgrade_keeps_legacy_network_scope_and_new_preferences() {
        let t = Instant::now();
        let settings: Settings =
            serde_json::from_str(r#"{"online":true,"transparent":true}"#).unwrap();
        let mut m = Model::new(settings);
        m.receive(track("X", t), t);
        let a = m.request(t + Duration::from_secs(1)).unwrap();
        assert_eq!(a.provider, Provider::LrcLib);
        m.config.provider = Some(Provider::Amll);
        m.config.alignment = Alignment::Right;
        m.config.font_family = "Yu Gothic UI".into();
        m.config.font_italic = true;
        m.config.font_weight = 600;
        m.reload(t);
        let b = m.request(t + Duration::from_secs(1)).unwrap();
        assert_eq!(b.provider, Provider::Amll);
        assert_ne!(a.id, b.id);
        m.accept(b.id, Ok((Provider::Amll, lrc::parse("[00:00]Test"))));
        assert!(m.status_text().contains("AMLL"));
        let copy: Settings =
            serde_json::from_slice(&serde_json::to_vec(&m.config).unwrap()).unwrap();
        assert_eq!(copy.alignment, Alignment::Right);
        assert_eq!(copy.font_family, "Yu Gothic UI");
        assert!(copy.font_italic && copy.transparent);
        assert_eq!(copy.font_weight, 600);
        assert_eq!(copy.provider, Some(Provider::Amll));
    }

    #[test]
    fn preferred_source_is_scoped_to_song_and_auto_mode() {
        let mut s = Settings {
            provider: Some(Provider::Auto),
            ..Default::default()
        };
        let mut song = Song {
            title: "テスト".into(),
            artist: "测试".into(),
            album: "1".into(),
        };
        s.preferred.insert(song.key(), Provider::NetEase);
        let mut saved: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(saved.source(&song), Provider::NetEase);
        song.album = "2".into();
        assert_eq!(saved.source(&song), Provider::Auto);
        song.album = "1".into();
        for other in [Provider::Classic, Provider::Better] {
            saved.provider = Some(other);
            assert_eq!(saved.source(&song), other);
        }
        saved.provider = Some(Provider::Auto);
        saved.preferred.remove(&song.key());
        assert_eq!(saved.source(&song), Provider::Auto);
    }

    #[test]
    fn cue_deadlines_handle_offset_gaps_pauses_and_seek() {
        let t = Instant::now();
        let mut view = View::default();
        let mut m = Model::new(Settings {
            online: Some(true),
            offset: 100,
            ..Settings::default()
        });
        assert_eq!(m.refresh(&mut view, t), (false, None));
        m.receive(track("題名", t), t);
        let ms = |n| Some(Duration::from_millis(n));
        assert_eq!(m.refresh(&mut view, t), (true, ms(450)));
        let req = m.request(t + Duration::from_millis(450)).unwrap();
        m.accept(
            req.id,
            Ok((
                Provider::LrcLib,
                lrc::parse("[00:01]A\n[00:03]\n[00:05]B\n[01:10]C"),
            )),
        );
        let mut advance = |n| m.refresh(&mut view, t + Duration::from_millis(n));
        assert_eq!(advance(500), (true, ms(400)));
        assert_eq!(advance(700), (false, ms(200)));
        assert_eq!(advance(900), (true, ms(2000)));
        assert_eq!(advance(2900), (true, ms(2000)));
        assert!(view.primary.is_empty());
        assert_eq!(view.secondary, "B");
        assert_eq!(
            m.refresh(&mut view, t + Duration::from_secs(5)),
            (true, None)
        );
        assert_eq!(view.primary, "B");
        let mut paused = track("題名", t);
        if let Status::Playback(s) = &mut paused {
            s.playing = false;
            s.position_ms = 1000;
        }
        m.receive(paused, t);
        assert_eq!(
            m.refresh(&mut view, t + Duration::from_secs(50)),
            (true, None)
        );
        assert_eq!(view.primary, "A");
        m.receive(Status::Waiting, t);
        assert_eq!(m.refresh(&mut view, t), (true, None));
        assert!(view.empty());
    }

    #[test]
    fn title_alone_is_visible_and_demo_restarts() {
        let t = Instant::now();
        let mut view = View {
            title: "曲名".into(),
            ..Default::default()
        };
        assert!(!view.empty());
        let m = Model::demo(t);
        let dt = m.refresh(&mut view, t + Duration::from_millis(19900)).1;
        assert_eq!(dt, Some(Duration::from_millis(100)));
        assert_eq!(view.title, "LyricPane");
        assert_eq!(
            m.refresh(&mut view, t + Duration::from_secs(20)),
            (true, Some(Duration::from_secs(5)))
        );
    }
    #[test]
    fn transparent_background_skips_unused_cover() {
        let mut s = Settings::default();
        assert!(s.needs_cover());
        s.transparent = true;
        assert!(!s.needs_cover());
        s.cover_lyrics = true;
        assert!(s.needs_cover());
    }

    #[test]
    fn late_duration_does_not_blank_a_good_match() {
        let t = Instant::now();
        let mut m = Model::new(Settings {
            online: Some(true),
            ..Default::default()
        });
        let mut unknown = track("Title", t);
        if let Status::Playback(s) = &mut unknown {
            s.duration_ms = 0;
        }
        m.receive(unknown, t);
        let req = m.request(t + Duration::from_millis(500)).unwrap();
        m.accept(
            req.id,
            Ok((Provider::LrcApi, lrc::parse("[00:00]Test A\n[00:55]Test B"))),
        );
        m.receive(track("Title", t), t + Duration::from_secs(1));
        assert_eq!(m.view(t).primary, "Test A");
        assert!(m.request(t + Duration::from_secs(3)).is_none());
        assert_eq!(m.generation, req.id);
    }
}
