//! Read-only Windows media session adapter. The UI never waits on a WinRT call.
use std::time::{Duration, Instant};
mod art;

#[derive(Debug, Clone)]
pub enum Status {
    Waiting,
    Error(String),
    Playback(Snapshot),
}

impl Status {
    // Compare with the last *sent* clock. Repeated events and small timestamp
    // rounding errors must not keep rescheduling the UI's next lyric cue.
    fn equivalent(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Waiting, Self::Waiting) => true,
            (Self::Error(a), Self::Error(b)) => a == b,
            (Self::Playback(a), Self::Playback(b)) => {
                a.playing == b.playing
                    && a.title == b.title
                    && a.artist == b.artist
                    && a.album == b.album
                    && a.cover == b.cover
                    && a.duration_ms == b.duration_ms
                    && a.position_at(b.captured).abs_diff(b.position_ms)
                        <= if b.playing { 30 } else { 0 }
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Unmodified 0xRRGGBB from the Windows thumbnail, if present.
    pub cover: Option<u32>,
    /// Zero when the player has not supplied a duration.
    pub duration_ms: i64,
    pub position_ms: i64,
    pub playing: bool,
    pub captured: Instant,
}

impl Snapshot {
    fn duration_changed(&self, duration_ms: i64) -> bool {
        self.duration_ms > 0 && duration_ms > 0 && self.duration_ms.abs_diff(duration_ms) > 1_000
    }

    pub fn position_at(&self, now: Instant) -> i64 {
        let elapsed = if self.playing {
            now.saturating_duration_since(self.captured).as_millis() as i64
        } else {
            0
        };
        let end = if self.duration_ms > 0 {
            self.duration_ms
        } else {
            i64::MAX
        };
        self.position_ms.saturating_add(elapsed).clamp(0, end)
    }
}

fn is_spotify(app_id: &str) -> bool {
    let id = app_id.trim().to_ascii_lowercase();
    let name = id.rsplit(['\\', '/']).next().unwrap_or_default();
    matches!(
        name,
        "spotify" | "spotify.exe" | "spotify.spotify" | "com.spotify.music"
    ) || id.starts_with("spotifyab.spotifymusic_")
}

// WinRT DateTime counts 100 ns intervals since 1601-01-01 UTC.
const EPOCH_MS: i64 = 11_644_473_600_000;

#[derive(Default)]
struct Clock {
    previous: Option<(i64, i64, Snapshot)>,
    stale_timeline: Option<(i64, i64, i64)>,
    // Spotify can publish a new timeline just *before* the title, too.
    changed_at: Option<Instant>,
}

impl Clock {
    fn observe(&mut self, mut s: Snapshot, updated_ticks: i64, unix_ms: i64) -> Snapshot {
        let raw = s.position_ms;
        let sample_id = (raw, updated_ticks, s.duration_ms);
        let missing = raw == 0 && s.duration_ms == 0;
        if !missing && self.stale_timeline != Some(sample_id) {
            self.stale_timeline = None;
        }
        // SMTC's Position describes LastUpdatedTime, not necessarily the time of
        // this poll. Use the wall clock once per new sample, then Instant so a
        // local time adjustment cannot perturb an unchanged timeline.
        let age = unix_ms.saturating_sub(updated_ticks / 10_000 - EPOCH_MS);
        if s.playing
            && !missing
            && (0..=86_400_000).contains(&age)
            && (s.duration_ms <= 0 || age <= s.duration_ms)
        {
            s.position_ms = raw.saturating_add(age);
        }
        let mut identity = (raw, updated_ticks);
        let mut keep_anchor = None;
        if let Some((last_raw, last_ticks, prev)) = &self.previous {
            // A temporary empty timeline must not cause the last valid sample
            // to be reinterpreted as a seek when it reappears.
            if missing {
                identity = (*last_raw, *last_ticks);
            }
            let same_track = s.title == prev.title && s.artist == prev.artist;
            let duration_changed = prev.duration_changed(s.duration_ms);
            let timeline_first = self.changed_at.is_some_and(|when| {
                s.captured.saturating_duration_since(when) < Duration::from_millis(1200)
            });
            if missing || (!duration_changed && raw == *last_raw && updated_ticks == *last_ticks) {
                // A pause/resume can arrive before the timeline changes. Freeze
                // at our last prediction and restart there, excluding paused time.
                // For new metadata, ignore the old track's still-published position.
                if same_track || (timeline_first && !missing) {
                    if missing || self.stale_timeline.is_some() {
                        s.duration_ms = prev.duration_ms;
                    }
                    s.position_ms = prev.position_at(s.captured);
                    if same_track && s.playing && prev.playing && s.duration_ms == prev.duration_ms
                    {
                        // Interpolating from a new integer-millisecond position
                        // on every notification loses fractions of a millisecond
                        // each time. Preserve the actual playback anchor.
                        keep_anchor = Some((prev.position_ms, prev.captured));
                    }
                } else {
                    s.position_ms = 0;
                    if missing || s.duration_ms == prev.duration_ms {
                        self.stale_timeline = Some((*last_raw, *last_ticks, prev.duration_ms));
                        s.duration_ms = 0;
                    }
                }
            } else if same_track && duration_changed {
                self.changed_at = Some(s.captured);
            }
            if !same_track {
                self.changed_at = None;
            }
        }
        s.position_ms = s.position_at(s.captured);
        let mut anchor = s.clone();
        if let Some((position, captured)) = keep_anchor {
            anchor.position_ms = position;
            anchor.captured = captured;
        }
        self.previous = Some((identity.0, identity.1, anchor));
        s
    }
}

#[cfg(windows)]
pub use win::run;

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU8, Ordering},
            mpsc::{self, SyncSender},
            Arc,
        },
        time::{SystemTime, UNIX_EPOCH},
    };
    use windows::{
        core::{Result, RuntimeType},
        Foundation::TypedEventHandler,
        Media::Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as State,
        },
        Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    };

    // Each callback only sets bits and wakes the owning thread. A capacity-one
    // queue coalesces bursts without dropping the reason for an update.
    const SESSIONS: u8 = 1;
    const TRACK: u8 = 2;
    const PLAYBACK: u8 = 4;
    const TIMELINE: u8 = 8;
    #[derive(Clone)]
    struct Wake {
        flags: Arc<AtomicU8>,
        tx: SyncSender<()>,
    }
    impl Wake {
        fn on<S: RuntimeType + 'static, A: RuntimeType + 'static>(
            &self,
            flags: u8,
        ) -> TypedEventHandler<S, A> {
            let wake = self.clone();
            TypedEventHandler::new(move |_, _| {
                wake.flags.fetch_or(flags, Ordering::Release);
                let _ = wake.tx.try_send(());
                Ok(())
            })
        }
    }

    struct Listener {
        session: Session,
        track: Option<i64>,
        playback: Option<i64>,
        timeline: Option<i64>,
    }
    impl Listener {
        fn attach(session: Session, wake: &Wake) -> Self {
            Self {
                track: session.MediaPropertiesChanged(&wake.on(TRACK)).ok(),
                playback: session.PlaybackInfoChanged(&wake.on(PLAYBACK)).ok(),
                timeline: session.TimelinePropertiesChanged(&wake.on(TIMELINE)).ok(),
                session,
            }
        }
    }
    impl Drop for Listener {
        fn drop(&mut self) {
            if let Some(token) = self.track {
                let _ = self.session.RemoveMediaPropertiesChanged(token);
            }
            if let Some(token) = self.playback {
                let _ = self.session.RemovePlaybackInfoChanged(token);
            }
            if let Some(token) = self.timeline {
                let _ = self.session.RemoveTimelinePropertiesChanged(token);
            }
        }
    }

    // Keep a stopped Spotify session subscribed: pressing Play may reuse it
    // without a SessionsChanged event. Never follow the foreground browser.
    fn spotify(manager: &Manager) -> Result<Option<Session>> {
        let sessions = manager.GetSessions()?;
        let mut best = None;
        for index in 0..sessions.Size()? {
            let Ok(session) = sessions.GetAt(index) else {
                continue;
            };
            let Ok(app) = session.SourceAppUserModelId() else {
                continue;
            };
            if !is_spotify(&app.to_string_lossy()) {
                continue;
            }
            match session.GetPlaybackInfo()?.PlaybackStatus()? {
                State::Playing => return Ok(Some(session)),
                State::Paused => best = Some(session),
                State::Closed => {}
                _ if best.is_none() => best = Some(session),
                _ => {}
            }
        }
        Ok(best)
    }

    #[derive(Default)]
    struct Player {
        metadata: Option<[String; 3]>,
        refresh_at: Option<Instant>,
        clock: Clock,
        art: Option<art::Artwork>,
    }

    impl Player {
        fn poll(
            &mut self,
            listener: &Listener,
            wake: &Wake,
            refresh: bool,
            want_cover: bool,
        ) -> Result<Option<Snapshot>> {
            let session = &listener.session;
            let playing = match session.GetPlaybackInfo()?.PlaybackStatus()? {
                State::Playing => true,
                State::Paused => false,
                _ => {
                    self.refresh_at = None;
                    return Ok(None);
                }
            };
            if !want_cover {
                self.art = None;
            }
            let now = Instant::now();
            let (position_ms, duration_ms, updated) = if let Ok(t) = session.GetTimelineProperties()
            {
                let start = t.StartTime()?.Duration;
                let pos = t.Position()?.Duration.saturating_sub(start).max(0) / 10_000;
                let len = t.EndTime()?.Duration.saturating_sub(start).max(0) / 10_000;
                (pos, len, t.LastUpdatedTime()?.UniversalTime)
            } else {
                (0, 0, 0)
            };
            let prior = self.clock.previous.as_ref().map(|(_, _, s)| s);
            let duration_changed = prior.is_some_and(|s| s.duration_changed(duration_ms));
            // The asynchronous properties call is substantially more work than
            // reading the timeline. A seek alone needs no metadata or image.
            let cover_due = self
                .art
                .as_ref()
                .and_then(art::Artwork::deadline)
                .is_some_and(|t| t <= now);
            let mut image = None;
            if refresh || duration_changed || cover_due || self.refresh_at.is_none_or(|t| t <= now)
            {
                let info = session.TryGetMediaPropertiesAsync()?.get()?;
                let title = info.Title()?.to_string_lossy().trim().to_owned();
                if title.is_empty() {
                    self.refresh_at = None;
                    return Ok(None);
                }
                self.metadata = Some([
                    title,
                    info.Artist()?.to_string_lossy().trim().to_owned(),
                    info.AlbumTitle()?.to_string_lossy().trim().to_owned(),
                ]);
                if want_cover {
                    image = Some(info);
                }
                self.refresh_at = Some(
                    now + if duration_changed {
                        // Metadata may still be catching up with the timeline.
                        Duration::from_millis(300)
                    } else if listener.track.is_none() {
                        Duration::from_millis(500)
                    } else if playing {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_secs(12)
                    },
                );
            }
            let Some([title, artist, album]) = &self.metadata else {
                return Ok(None);
            };
            // Retain the single computed color across hide/show and theme
            // changes without retaining an idle decoder while disabled.
            let cached = prior
                .filter(|s| s.title == *title && s.artist == *artist && s.album == *album)
                .and_then(|s| s.cover);
            let cover = if want_cover && cached.is_none() {
                let art = self
                    .art
                    .get_or_insert_with(|| art::Artwork::new(wake.tx.clone()));
                art.observe([title, artist, album], image)
            } else {
                cached
            };
            let snap = Snapshot {
                title: title.clone(),
                artist: artist.clone(),
                album: album.clone(),
                cover,
                duration_ms,
                position_ms,
                playing,
                captured: Instant::now(),
            };
            let unix_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            Ok(Some(self.clock.observe(snap, updated, unix_ms)))
        }
    }

    fn watch(send: &mut impl FnMut(Status) -> bool, want_cover: &AtomicBool) -> Result<()> {
        let manager = Manager::RequestAsync()?.get()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let wake = Wake {
            flags: Arc::new(AtomicU8::new(SESSIONS)),
            tx,
        };
        let token = manager.SessionsChanged(&wake.on(SESSIONS)).ok();
        let mut listener: Option<Listener> = None;
        let mut player = Player::default();
        let mut scan_at = Instant::now();
        let mut missing_since = None;
        let result = (|| loop {
            let now = Instant::now();
            let mut flags = wake.flags.swap(0, Ordering::Acquire);
            if now >= scan_at || flags & SESSIONS != 0 {
                let found = spotify(&manager)?;
                if listener.as_ref().map(|l| &l.session) != found.as_ref() {
                    listener = found.map(|s| Listener::attach(s, &wake));
                    flags |= TRACK;
                }
                scan_at = now + Duration::from_secs(if token.is_some() { 10 } else { 1 });
            }

            // These watchdogs cover missed events and Windows versions on
            // which an individual subscription couldn't be established.
            let mut next = scan_at;
            let snapshot = if let Some(l) = &listener {
                let s = player.poll(
                    l,
                    &wake,
                    flags & TRACK != 0,
                    want_cover.load(Ordering::Relaxed),
                )?;
                let delay = if l.playback.is_none() || l.timeline.is_none() {
                    Duration::from_millis(500)
                } else if s.as_ref().is_some_and(|s| s.playing) {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(3)
                };
                next = next.min(now + delay);
                s
            } else {
                None
            };
            if let Some(s) = snapshot {
                missing_since = None;
                if let Some(at) = player.refresh_at {
                    next = next.min(at);
                }
                if let Some(at) = player.art.as_ref().and_then(art::Artwork::deadline) {
                    next = next.min(at);
                }
                if !send(Status::Playback(s)) {
                    return Ok(());
                }
            } else {
                // A transient Changing state must not clear lyrics and force a
                // second network lookup when Windows republishes the same song.
                let until = *missing_since.get_or_insert(now) + Duration::from_millis(350);
                if player.metadata.is_some() && now < until {
                    next = next.min(until);
                } else {
                    player = Player::default();
                    if !send(Status::Waiting) {
                        return Ok(());
                    }
                }
            }
            let delay = next
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(20));
            if rx.recv_timeout(delay).is_ok() {
                // A track change often raises all three notifications together.
                // Bound frequent progress-only events while retaining fast
                // pause, resume, and metadata updates.
                let debounce = if wake.flags.load(Ordering::Acquire) == TIMELINE {
                    120
                } else {
                    30
                };
                std::thread::sleep(Duration::from_millis(debounce));
                let _ = rx.try_recv();
            }
        })();
        if let Some(token) = token {
            let _ = manager.RemoveSessionsChanged(token);
        }
        result
    }

    /// Call on a dedicated thread. Recreate disconnected Windows media managers.
    pub fn run(tx: impl Fn(Status) -> bool, want_cover: Arc<AtomicBool>) {
        let mut previous: Option<Status> = None;
        let mut send = |status: Status| {
            if previous.as_ref().is_some_and(|s| s.equivalent(&status)) {
                return true;
            }
            previous = Some(status.clone());
            tx(status)
        };
        loop {
            // SAFETY: this worker owns the apartment, and watch drops every
            // WinRT object before we balance each successful initialization.
            let result = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.and_then(|()| {
                let res = watch(&mut send, &want_cover);
                unsafe { RoUninitialize() };
                res
            });
            let Err(err) = result else { break };
            let msg = format!(
                "Windows media unavailable (0x{:08X}). Retrying…",
                err.code().0
            );
            if !send(Status::Error(msg)) {
                break;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(start: Instant, elapsed_ms: u64, raw_ms: i64, playing: bool) -> Snapshot {
        Snapshot {
            title: "Track A".into(),
            artist: "Artist".into(),
            album: String::new(),
            cover: None,
            duration_ms: 240_000,
            position_ms: raw_ms,
            captured: start + Duration::from_millis(elapsed_ms),
            playing,
        }
    }

    #[test]
    fn selects_desktop_and_store_but_not_browsers() {
        assert!(is_spotify("Spotify.exe"));
        assert!(is_spotify(r"C:\Users\User\Spotify\Spotify.exe"));
        assert!(is_spotify("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!is_spotify("Chrome"));
        assert!(!is_spotify("OtherSpotifyTool.exe"));
    }

    #[test]
    fn accounts_for_age_pauses_and_backward_seeks() {
        let start = Instant::now();
        let mut clock = Clock::default();
        let update = EPOCH_MS * 10_000;
        let observe = |clock: &mut Clock, elapsed, raw, playing, stamp| {
            clock
                .observe(
                    sample(start, elapsed, raw, playing),
                    stamp,
                    elapsed as i64 + 20_000,
                )
                .position_ms
        };
        assert_eq!(observe(&mut clock, 0, 10_000, true, update), 30_000);
        assert_eq!(observe(&mut clock, 500, 10_000, false, update), 30_500);
        assert_eq!(observe(&mut clock, 1_500, 10_000, false, update), 30_500);
        assert_eq!(observe(&mut clock, 6_000, 10_000, true, update), 30_500);
        assert_eq!(observe(&mut clock, 6_500, 10_000, true, update), 31_000);
        assert_eq!(
            observe(&mut clock, 7_000, 1_000, true, update + 270_000_000),
            1_000
        );
    }

    #[test]
    fn absent_timeline_keeps_advancing_until_a_real_update() {
        let start = Instant::now();
        let mut clock = Clock::default();
        for ms in [0, 500, 1400] {
            let mut empty = sample(start, ms, 0, true);
            empty.duration_ms = 0;
            let stamp = (EPOCH_MS + ms as i64) * 10_000;
            let observation = clock.observe(empty, stamp, ms as i64);
            assert_eq!(observation.position_ms, ms as i64);
        }
        let s = clock.observe(sample(start, 1500, 72_000, true), 0, 1500);
        assert_eq!(s.position_ms, 72_000);
    }

    #[test]
    fn empty_poll_does_not_rewind_a_sparse_clock() {
        let start = Instant::now();
        let mut clock = Clock::default();
        clock.observe(sample(start, 0, 53_000, true), 0, 0);
        let mut gap = sample(start, 1_000, 0, true);
        gap.duration_ms = 0;
        let first = clock.observe(gap, 0, 1000);
        assert_eq!((first.position_ms, first.duration_ms), (54_000, 240_000));
        let second = clock.observe(sample(start, 2_000, 53_000, true), 0, 2_000);
        assert_eq!(second.position_ms, 55_000);
    }

    #[test]
    fn repeated_notifications_do_not_accumulate_rounding_drift() {
        let start = Instant::now();
        let mut clock = Clock::default();
        for i in 0..1_000 {
            let mut s = sample(start, 0, 1_200, true);
            let elapsed = Duration::from_micros(i * 120_995);
            s.captured += elapsed;
            let current = clock.observe(s, 0, elapsed.as_millis() as i64);
            assert_eq!(current.position_ms, 1_200 + elapsed.as_millis() as i64);
        }
    }

    #[test]
    fn timeline_arriving_before_title_stays_current() {
        let start = Instant::now();
        let mut clock = Clock::default();
        clock.observe(sample(start, 0, 238_000, true), 0, 0);
        let mut s = sample(start, 400, 1_200, true);
        s.duration_ms = 127_000;
        clock.observe(s.clone(), 0, 400);
        s.captured += Duration::from_millis(350);
        s.title = "Track B".into();
        let next = clock.observe(s, 0, 750);
        assert_eq!((next.duration_ms, next.position_ms), (127_000, 1550));
    }

    #[test]
    fn filters_duplicate_events_but_reports_seeks_pauses_and_art() {
        let start = Instant::now();
        let last = Status::Playback(sample(start, 0, 10_000, true));
        let same = Status::Playback(sample(start, 2_000, 12_000, true));
        assert!(last.equivalent(&same));
        let seek = Status::Playback(sample(start, 2_000, 7_000, true));
        assert!(!last.equivalent(&seek));
        let mut pause = sample(start, 2_000, 12_000, false);
        assert!(!last.equivalent(&Status::Playback(pause.clone())));
        pause.playing = true;
        pause.cover = Some(0x334455);
        assert!(!last.equivalent(&Status::Playback(pause)));
        assert!(Status::Waiting.equivalent(&Status::Waiting));
        assert!(!Status::Waiting.equivalent(&last));
    }

    #[test]
    fn stale_duration_stays_hidden_until_the_new_timeline_arrives() {
        let start = Instant::now();
        let mut clock = Clock::default();
        clock.observe(sample(start, 0, 238_100, true), 0, 0);
        for ms in [350, 700, 1050] {
            let mut s = sample(start, ms, 238_100, true);
            s.title = "Track B".into();
            let next = clock.observe(s, 0, ms as i64);
            assert_eq!(next.duration_ms, 0);
            assert_eq!(next.position_ms, ms as i64 - 350);
        }
        let mut s = sample(start, 1400, 1100, true);
        s.title = "Track B".into();
        s.duration_ms = 121_000;
        let next = clock.observe(s, 0, 1400);
        assert_eq!((next.duration_ms, next.position_ms), (121_000, 1100));
    }
    #[test]
    fn missing_timestamps_new_track_and_end_clamp() {
        let start = Instant::now();
        let mut clock = Clock::default();
        let s = clock.observe(sample(start, 0, 239_900, true), 0, 0);
        assert_eq!(s.position_at(start + Duration::from_secs(1)), 240_000);
        let mut next = sample(start, 500, 239_900, true);
        next.title = "Track B".into();
        assert_eq!(clock.observe(next, 0, 500).position_ms, 0);
    }
}
