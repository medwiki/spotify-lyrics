//! Album art is reduced to one color on a separate WinRT worker. Neither the
//! encoded thumbnail nor any decoded pixels are sent to the UI.
use std::time::{Duration, Instant};

/// Choose a common color while favoring chromatic regions over letterboxing,
/// type and white margins. Average each coarse RGB cell to retain real hues.
fn dominant_bgra(pixels: &[u8]) -> Option<u32> {
    let mut bins = [[0_u32; 4]; 512];
    for p in pixels.chunks_exact(4) {
        if p[3] < 128 {
            continue;
        }
        let (r, g, b) = (p[2] as usize, p[1] as usize, p[0] as usize);
        let idx = ((r >> 5) << 6) | ((g >> 5) << 3) | (b >> 5);
        let bin = &mut bins[idx];
        bin[0] += 1;
        bin[1] += r as u32;
        bin[2] += g as u32;
        bin[3] += b as u32;
    }
    bins.into_iter()
        .filter(|[n, ..]| *n > 0)
        .map(|[n, r, g, b]| {
            let (r, g, b) = (r / n, g / n, b / n);
            let chroma = r.max(g).max(b) - r.min(g).min(b);
            let score = n * (32 + chroma);
            (score, (r << 16) | (g << 8) | b)
        })
        .max_by_key(|&(score, _)| score)
        .map(|(_, color)| color)
}

// Let Spotify update its image after its title. Retry only missing or
// potentially stale images, and stop as soon as a color is accepted.
const CHECK_MS: [u64; 4] = [250, 2_000, 7_000, 20_000];

#[derive(Default)]
struct Schedule {
    track: Option<([String; 3], Instant)>,
    generation: u64,
    attempts: usize,
    pending: bool,
    color: Option<u32>,
    previous: Option<u32>,
}
impl Schedule {
    fn reset(&mut self) {
        self.track = None;
        self.generation = self.generation.wrapping_add(1);
        self.previous = self.color.take();
        self.attempts = 0;
        self.pending = false;
    }
    fn start(&mut self, key: [&str; 3], now: Instant) {
        if self.track.as_ref().is_some_and(|(last, _)| *last == key) {
            return;
        }
        self.reset();
        self.track = Some((key.map(str::to_owned), now));
    }
    fn deadline(&self) -> Option<Instant> {
        if self.pending || self.color.is_some() {
            return None;
        }
        let (_, start) = self.track.as_ref()?;
        Some(*start + Duration::from_millis(*CHECK_MS.get(self.attempts)?))
    }
    fn due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|t| now >= t)
    }
    fn submitted(&mut self) {
        self.attempts += 1;
        self.pending = true;
    }
    fn receive(&mut self, generation: u64, value: Option<u32>) {
        if self.generation != generation || !self.pending {
            return;
        }
        self.pending = false;
        // A freshly changed title can still report the previous track's image.
        // The second attempt allows legitimate consecutive tracks on one album.
        if value.is_some() && (self.attempts > 1 || value != self.previous) {
            self.color = value;
        }
    }
}

#[cfg(windows)]
pub(super) use worker::Artwork;

#[cfg(windows)]
mod worker {
    use super::*;
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use windows::{
        Graphics::Imaging::{
            BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform,
            ColorManagementMode, ExifOrientationMode,
        },
        Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties as Info,
        Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    };

    fn decode(info: &Info) -> windows::core::Result<Option<u32>> {
        let stream = info.Thumbnail()?.OpenReadAsync()?.get()?;
        if stream.Size()? > 12 * 1024 * 1024 {
            return Ok(None);
        }
        let decoder = BitmapDecoder::CreateAsync(&stream)?.get()?;
        let (width, height) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
        if width == 0 || height == 0 || width.max(height) > 8192 || width * height > 24_000_000 {
            return Ok(None);
        }
        let transform = BitmapTransform::new()?;
        let (w, h) = (width.min(48), height.min(48));
        transform.SetScaledWidth(w)?;
        transform.SetScaledHeight(h)?;
        let pixels = decoder
            .GetPixelDataTransformedAsync(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Straight,
                &transform,
                ExifOrientationMode::IgnoreExifOrientation,
                ColorManagementMode::ColorManageToSRgb,
            )?
            .get()?
            .DetachPixelData()?;
        if pixels.len() != (w * h * 4) as usize {
            return Ok(None);
        }
        Ok(dominant_bgra(&pixels))
    }

    pub(in crate::media) struct Artwork {
        schedule: Schedule,
        tx: SyncSender<(u64, Info)>,
        rx: Receiver<(u64, Option<u32>)>,
    }
    impl Artwork {
        pub(in crate::media) fn new(wake: SyncSender<()>) -> Self {
            // The queue retains at most one waiting thumbnail. A stalled
            // decoder must never block a playback poll, including on shutdown.
            let (tx, requests) = mpsc::sync_channel::<(u64, Info)>(1);
            let (results, rx) = mpsc::channel();
            std::thread::spawn(move || {
                // SAFETY: Windows marks these media properties agile. All
                // streams and decoders are created and dropped on this MTA.
                if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
                    return;
                }
                for (generation, info) in requests {
                    let color = decode(&info).ok().flatten();
                    if results.send((generation, color)).is_err() {
                        break;
                    }
                    let _ = wake.try_send(());
                }
                unsafe {
                    RoUninitialize();
                }
            });
            Self {
                schedule: Schedule::default(),
                tx,
                rx,
            }
        }
        pub(in crate::media) fn deadline(&self) -> Option<Instant> {
            self.schedule.deadline()
        }
        pub(in crate::media) fn observe(
            &mut self,
            key: [&str; 3],
            info: Option<Info>,
        ) -> Option<u32> {
            let now = Instant::now();
            let s = &mut self.schedule;
            s.start(key, now);
            for (generation, color) in self.rx.try_iter() {
                s.receive(generation, color);
            }
            if let Some(info) = info {
                if s.due(now) {
                    // A full queue or failed worker is also a bounded attempt.
                    s.submitted();
                    if self.tx.try_send((s.generation, info)).is_err() {
                        s.receive(s.generation, None);
                    }
                }
            }
            s.color
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn successful_cover_requires_one_decode() {
        let now = Instant::now();
        let mut s = Schedule::default();
        s.start(["Song", "Artist", "Album"], now);
        assert_eq!(s.deadline(), Some(now + Duration::from_millis(250)));
        s.submitted();
        assert_eq!(s.deadline(), None);
        s.receive(s.generation, Some(0x00ff00));
        assert_eq!(s.deadline(), None);
        assert_eq!(s.color, Some(0x00ff00));
    }
    #[test]
    fn cover_color_ignores_alpha_and_favors_large_color_regions() {
        let mut pixels = [0, 0, 0, 255].repeat(200);
        pixels.extend([11, 60, 212, 255].repeat(75));
        pixels.extend([240, 10, 15, 3].repeat(600));
        pixels.extend([255, 255, 0, 255].repeat(2));
        assert_eq!(dominant_bgra(&pixels), Some(0xd43c0b));
        assert_eq!(dominant_bgra(&[0, 0, 0, 90]), None);
        assert_eq!(dominant_bgra(&[151, 151, 151, 255]), Some(0x979797));
        assert_eq!(dominant_bgra(&[]), None);
    }
    #[test]
    fn late_thumbnail_cannot_repaint_the_next_track() {
        let mut s = Schedule::default();
        let now = Instant::now();
        let t = |ms| now + Duration::from_millis(ms);
        s.start(["X", "A", "A"], now);
        assert!(!s.due(now));
        assert!(s.due(t(350)));
        let old = s.generation;
        s.submitted();
        s.start(["Y", "A", "A"], t(400));
        s.submitted();
        s.receive(old, Some(0xff0000));
        assert!(s.pending);
        assert_eq!(s.color, None);
        s.receive(s.generation, None);
        assert!(s.due(t(2500)));
        s.submitted();
        s.receive(s.generation, Some(0x00ff00));
        s.start(["Y", "A", "A"], t(5000));
        assert_eq!(s.color, Some(0x00ff00));
        assert!(!s.due(t(8000)));
        s.start(["Z", "A", "B"], t(9000));
        s.submitted();
        s.receive(s.generation, Some(0x00ff00));
        assert_eq!(s.color, None);
        s.submitted();
        s.receive(s.generation, Some(0x00ff00));
        assert_eq!(s.color, Some(0x00ff00));
    }
    #[test]
    fn absent_cover_retries_are_bounded() {
        let now = Instant::now();
        let mut s = Schedule::default();
        s.start(["Song", "Artist", "Album"], now);
        for ms in CHECK_MS {
            let at = now + Duration::from_millis(ms);
            assert!(s.due(at));
            s.submitted();
            assert!(!s.due(at));
            s.receive(s.generation, None);
        }
        assert!(!s.due(now + Duration::from_secs(60)));
        assert!(s.color.is_none());
    }
}
