//! Native message loop. There is a single UI thread. WinRT and network I/O
//! happen on separate workers. The UI ignores replies for obsolete tracks.
use crate::{
    app::{Alignment, Answer, Model, Request, Settings, View},
    layout, lookup, media, net, paint,
    providers::{self, Provider, Site},
};
use std::{
    cell::RefCell,
    ffi::OsString,
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    time::Instant,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::Dialogs::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*,
            WindowsAndMessaging::*,
        },
    },
};

const TRAY: u32 = WM_APP + 1;
const REOPEN: u32 = WM_APP + 2;
const REPOSITION: u32 = WM_APP + 3;
const WARN_SAVE: u32 = WM_APP + 4;
const WARN_DRAW: u32 = WM_APP + 5;
const REFRESH: u32 = WM_APP + 6;
const CUE_TIMER: usize = 1;
const SAVE_TIMER: usize = 2;
const VISIBILITY: usize = 1;
const LOCK: usize = 2;
const TRANSPARENT_BG: usize = 3;
const BIGGER: usize = 4;
const SMALLER: usize = 5;
const CENTER: usize = 6;
const EARLIER: usize = 7;
const LATER: usize = 8;
const RESET: usize = 9;
const ALL_SOURCES: usize = 10;
const ONLY_LIB: usize = 31;
const ONLY_API: usize = 32;
const ONLY_AMLL: usize = 33;
const SITE_PETIT: usize = 34;
const SITE_NETEASE: usize = 35;
const SITE_MELON: usize = 36;
const ALIGN_LEFT: usize = 37;
const ALIGN_CENTER: usize = 38;
const ALIGN_RIGHT: usize = 39;
const FONT: usize = 40;
const FONT_RESET: usize = 41;
const ALIGN_CYCLE: usize = 42;
const CLASSIC: usize = 43;
const ONLY_NETEASE: usize = 44;
const ONLY_BETTER: usize = 45;
const ONLY_DB: usize = 46;
const SONG_AUTO: usize = 60;
const SONG_START: usize = 61;
const SOURCES: [(usize, Provider, &str); 8] = [
    (ALL_SOURCES, Provider::Auto, "Automatic · 6 sources"),
    (
        CLASSIC,
        Provider::Classic,
        "Classic · LRCLIB, LrcAPI and AMLL",
    ),
    (
        ONLY_NETEASE,
        Provider::NetEase,
        "NetEase Cloud Music · 网易云音乐",
    ),
    (ONLY_BETTER, Provider::Better, "Better Lyrics"),
    (ONLY_DB, Provider::LyricsDb, "LyricsDB"),
    (ONLY_LIB, Provider::LrcLib, "LRCLIB"),
    (ONLY_API, Provider::LrcApi, "LrcAPI"),
    (ONLY_AMLL, Provider::Amll, "AMLL TTML DB"),
];
const NETWORK_INFO:&str=concat!(
    "Automatic checks NetEase Cloud Music, LrcAPI, AMLL, LRCLIB, Better Lyrics and LyricsDB as needed. ",
    "They receive the title and artist. LRCLIB and Better Lyrics can also receive album and duration. LyricsDB can receive duration. ",
    "If all six miss, Apple may receive the title and artist to find a local spelling."
);
const LOCAL: usize = 11;
const OPEN: usize = 12;
const UNLINK: usize = 13;
const RETRY: usize = 14;
const EXIT: usize = 15;
const HELP: usize = 16;
const CUSTOM_LYRIC: usize = 20;
const CUSTOM_BG: usize = 21;
const COVER_LYRIC: usize = 22;
const COVER_BG: usize = 23;
const WHITE_LYRIC: usize = 24;
const GREEN_LYRIC: usize = 25;
const BLACK_LYRIC: usize = 26;
const DARK_BG: usize = 27;
const RESET_COLORS: usize = 28;
const SOLID_BG: usize = 29;
const LAST_LYRIC: usize = 30;
const OPACITY: usize = 100;
const OPACITIES: [u8; 6] = [100, 96, 85, 70, 50, 25];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct Ui {
    model: Model,
    view: View,
    renderer: paint::Renderer,
    want_cover: Arc<AtomicBool>,
    pending_save: bool,
    path: PathBuf,
    save_warned: bool,
    updates: Receiver<media::Status>,
    queue: Sender<Request>,
    answers: Receiver<(u64, Answer)>,
    current: Arc<AtomicU64>,
    status_tip: String,
    warned_draw: bool,
    locked: bool,
    keys: [bool; 3],
    tray: bool,
    taskbar: u32,
    icon: HICON,
}
thread_local! { static STATE:RefCell<Option<Ui>>=const{RefCell::new(None)}; }

// A handler may synchronously trigger a nested window message. Never create a
// second reference to the UI during that call. Modal dialogs run outside this.
fn state<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

impl Ui {
    unsafe fn new(hwnd: HWND, demo: bool, icon: HICON) -> Self {
        let path = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("LyricPane")
            .join("settings-v14.json");
        let now = Instant::now();
        let model = if demo {
            Model::demo(now)
        } else {
            let mut settings = Settings::read(&path);
            if !path.exists() {
                let old = ["settings-v13.json", "settings-v12.json", "settings.json"]
                    .map(|name| path.with_file_name(name));
                if let Some(file) = old.iter().find(|file| file.is_file()) {
                    settings = Settings::read(file);
                    // Before 1.4, automatic mode covered only the original three services.
                    if settings.provider == Some(Provider::Auto) {
                        settings.provider = Some(Provider::Classic);
                    }
                }
            }
            Model::new(settings)
        };
        let want_cover = Arc::new(AtomicBool::new(model.config.needs_cover()));
        let (tx, updates) = mpsc::channel();
        let (queue, rx) = mpsc::channel::<Request>();
        let (done, answers) = mpsc::channel();
        let current = Arc::new(AtomicU64::new(0));
        if !demo {
            // Only the numeric window handle crosses threads. Messages carry
            // no pointers. All data stays in the Rust channels.
            let window = hwnd as usize;
            let wake = move || PostMessageW(window as HWND, REFRESH, 0, 0);
            let cover = want_cover.clone();
            std::thread::spawn(move || {
                media::run(
                    move |status| {
                        if tx.send(status).is_err() {
                            return false;
                        }
                        wake();
                        true
                    },
                    cover,
                )
            });
            let generation = current.clone();
            std::thread::spawn(move || {
                let mut client = net::Client::default();
                while let Ok(first) = rx.recv() {
                    let job = rx.try_iter().last().unwrap_or(first);
                    let stale = || generation.load(Ordering::Acquire) != job.id;
                    if stale() {
                        continue;
                    }
                    let started = Instant::now();
                    let canceled = || stale() || started.elapsed().as_secs() >= 32;
                    let result = providers::find(&job, |provider, path| {
                        client.get(provider, path, canceled)
                    });
                    if !stale() {
                        if done.send((job.id, result)).is_err() {
                            break;
                        }
                        wake();
                    }
                }
            });
        }
        Self {
            model,
            view: View::default(),
            renderer: paint::Renderer::default(),
            want_cover,
            pending_save: false,
            path,
            save_warned: false,
            updates,
            queue,
            answers,
            current,
            status_tip: String::new(),
            warned_draw: false,
            locked: false,
            keys: [false; 3],
            tray: false,
            taskbar: RegisterWindowMessageW(w!("TaskbarCreated")),
            icon,
        }
    }
    unsafe fn save(&mut self, hwnd: HWND) {
        if self.pending_save {
            KillTimer(hwnd, SAVE_TIMER);
            self.pending_save = false;
        }
        if !self.model.demo && self.model.config.save(&self.path).is_err() && !self.save_warned {
            self.save_warned = true;
            PostMessageW(hwnd, WARN_SAVE, 0, 0);
        }
    }
    unsafe fn tick(&mut self, hwnd: HWND) {
        let now = Instant::now();
        if let Some(status) = self.updates.try_iter().last() {
            self.model.receive(status, now);
        }
        self.current.store(self.model.generation, Ordering::Release);
        KillTimer(hwnd, CUE_TIMER);
        let visible = IsWindowVisible(hwnd) != 0;
        self.want_cover.store(
            visible && self.model.config.needs_cover(),
            Ordering::Relaxed,
        );
        for (id, result) in self.answers.try_iter() {
            self.model.accept(id, result);
        }
        if visible {
            if let Some(job) = self.model.request(now) {
                if let Err(e) = self.queue.send(job) {
                    self.model.accept(e.0.id, Err(lookup::Error::Network));
                }
            }
            let (changed, next) = self.model.refresh(&mut self.view, now);
            if let Some(delay) = next {
                // Windows timers repeat. Each tick disarms this one and schedules
                // the next deadline from the latest Spotify position.
                let ms = delay.as_millis().clamp(1, 0x7fff_ffff) as u32;
                if SetTimer(hwnd, CUE_TIMER, ms, None) == 0 && !self.warned_draw {
                    self.warned_draw = true;
                    PostMessageW(hwnd, WARN_DRAW, 0, 0);
                }
            }
            if changed {
                self.draw(hwnd);
            }
        }
        if self.status_tip != self.model.status_text() {
            self.tray_icon(hwnd, if self.tray { NIM_MODIFY } else { NIM_ADD });
        }
    }
    unsafe fn draw(&mut self, hwnd: HWND) {
        if IsWindowVisible(hwnd) != 0
            && !self.renderer.present(hwnd, &self.view, &self.model.config)
            && !self.warned_draw
        {
            self.warned_draw = true;
            PostMessageW(hwnd, WARN_DRAW, 0, 0);
        }
        // Drop the two full-size bitmap buffers when Spotify goes away.
        if self.view.empty() {
            self.renderer = Default::default();
        }
    }
    unsafe fn tray_icon(&mut self, hwnd: HWND, action: u32) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_TIP | NIF_ICON | NIF_MESSAGE,
            uCallbackMessage: TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        self.status_tip = self.model.status_text().to_owned();
        let tip = wide(&format!(
            "LyricPane   •   {}\nRight-click for settings",
            self.status_tip
        ));
        // NOTIFYICONDATAW is packed on x86. Only slice an aligned local copy.
        let mut tooltip = data.szTip;
        let count = (tip.len() - 1).min(tooltip.len() - 1);
        tooltip[..count].copy_from_slice(&tip[..count]);
        data.szTip = tooltip;
        self.tray = Shell_NotifyIconW(action, &data) != 0 && action != NIM_DELETE;
    }
    unsafe fn layer(&self, hwnd: HWND) {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let style = if self.locked {
            style | WS_EX_TRANSPARENT
        } else {
            style & !WS_EX_TRANSPARENT
        };
        SetWindowLongW(hwnd, GWL_EXSTYLE, style as i32);
    }
    unsafe fn place(&mut self, hwnd: HWND, resize: bool) {
        let before = rect(hwnd);
        let center = POINT {
            x: (before.left + before.right) / 2,
            y: (before.top + before.bottom) / 2,
        };
        let at = self
            .model
            .config
            .position
            .map(|(x, y)| POINT {
                x: x.saturating_add(40),
                y: y.saturating_add(30),
            })
            .unwrap_or_default();
        let mon = MonitorFromPoint(if resize { center } else { at }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut info) == 0 {
            return;
        }
        let area = info.rcWork;
        let (aw, ah) = (area.right - area.left, area.bottom - area.top);
        let mut dpi = GetDpiForSystem();
        let mut dy = dpi;
        GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let scale = (dpi as f64 / 96. * self.model.config.scale as f64 / 100.)
            .min(aw as f64 / layout::W as f64)
            .min(ah as f64 / layout::H as f64);
        let w = (scale * layout::W as f64).round() as i32;
        let h = (scale * layout::H as f64).round() as i32;
        let (x, y) = if resize {
            (center.x - w / 2, center.y - h / 2)
        } else {
            self.model.config.position.unwrap_or((
                area.left + (aw - w) / 2,
                area.bottom - h - (50. * scale) as i32,
            ))
        };
        let x = x.clamp(area.left, (area.right - w).max(area.left));
        let y = y.clamp(area.top, (area.bottom - h).max(area.top));
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        if resize || self.model.config.position.is_some() {
            self.model.config.position = Some((x, y));
        }
        self.draw(hwnd);
    }
    unsafe fn lock(&mut self, hwnd: HWND, on: bool) {
        if on && !self.keys[1] && !self.tray {
            return;
        }
        self.locked = on;
        self.layer(hwnd);
    }
    unsafe fn show(&mut self, hwnd: HWND) {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // A hidden window can change size or theme without a new lyric.
        self.view = View::default();
        self.tick(hwnd);
        if self.view.empty() {
            self.draw(hwnd);
        }
    }
    unsafe fn choose(&mut self, hwnd: HWND, id: usize) {
        match id {
            VISIBILITY => {
                if IsWindowVisible(hwnd) != 0 && (self.tray || self.keys[0]) {
                    ShowWindow(hwnd, SW_HIDE);
                    self.renderer = Default::default();
                    self.view = View::default();
                    self.tick(hwnd);
                } else {
                    self.show(hwnd);
                }
                return;
            }
            LOCK => {
                self.lock(hwnd, !self.locked);
                return;
            }
            TRANSPARENT_BG => self.model.config.transparent ^= true,
            ALIGN_LEFT | ALIGN_CENTER | ALIGN_RIGHT | ALIGN_CYCLE => {
                let c = &mut self.model.config;
                c.alignment = match id {
                    ALIGN_LEFT => Alignment::Left,
                    ALIGN_CENTER => Alignment::Center,
                    ALIGN_RIGHT => Alignment::Right,
                    _ => match c.alignment {
                        Alignment::Left => Alignment::Center,
                        Alignment::Center => Alignment::Right,
                        Alignment::Right => Alignment::Left,
                    },
                };
                self.draw(hwnd);
            }
            FONT_RESET => {
                let c = &mut self.model.config;
                c.font_family = layout::DEFAULT_FAMILY.to_owned();
                c.font_weight = 800;
                c.font_italic = false;
                c.scale = 100;
                self.place(hwnd, true);
            }
            COVER_BG | SOLID_BG | DARK_BG => {
                let c = &mut self.model.config;
                c.transparent = false;
                c.cover_background = id == COVER_BG;
                if id == DARK_BG {
                    c.background_color = layout::DARK;
                }
            }
            GREEN_LYRIC | WHITE_LYRIC | BLACK_LYRIC | COVER_LYRIC | LAST_LYRIC => {
                let c = &mut self.model.config;
                c.cover_lyrics = id == COVER_LYRIC;
                match id {
                    GREEN_LYRIC => c.lyric_color = layout::GREEN,
                    WHITE_LYRIC => c.lyric_color = layout::WHITE,
                    BLACK_LYRIC => c.lyric_color = 0,
                    _ => {}
                }
            }
            RESET_COLORS => {
                let c = &mut self.model.config;
                c.cover_background = true;
                c.cover_lyrics = false;
                c.lyric_color = layout::WHITE;
                c.background_color = layout::DARK;
                c.transparent = false;
                c.opacity = 100;
            }
            BIGGER | SMALLER => {
                let step = if id == BIGGER { 10 } else { -10 };
                self.model.config.scale = (self.model.config.scale + step).clamp(70, 180);
                self.place(hwnd, true);
            }
            CENTER => {
                self.model.config.scale = 100;
                self.model.config.position = None;
                self.lock(hwnd, false);
                self.place(hwnd, false);
                if IsWindowVisible(hwnd) == 0 {
                    self.show(hwnd);
                }
            }
            EARLIER | LATER | RESET => {
                let val = self.model.config.offset;
                self.model.config.offset = match id {
                    EARLIER => val + 100,
                    LATER => val - 100,
                    _ => 0,
                }
                .clamp(-30000, 30000);
            }
            LOCAL => {
                self.model.config.online = Some(false);
                self.model.config.provider = Some(Provider::LrcLib);
                self.model.reload(Instant::now());
            }
            RETRY => self.model.reload(Instant::now()),
            UNLINK => {
                if let Some(s) = self.model.song() {
                    self.model.config.files.remove(&s.key());
                    self.model.reload(Instant::now());
                }
            }
            id if (OPACITY..OPACITY + OPACITIES.len()).contains(&id) => {
                self.model.config.opacity = OPACITIES[id - OPACITY];
                self.model.config.transparent = false;
            }
            _ => return,
        }
        // Coalesce rapid mouse wheel changes into one settings write.
        if matches!(id, BIGGER | SMALLER | EARLIER | LATER)
            && !self.model.demo
            && SetTimer(hwnd, SAVE_TIMER, 350, None) != 0
        {
            self.pending_save = true;
        } else if id != RETRY {
            self.save(hwnd);
        }
        self.tick(hwnd);
        if matches!(
            id,
            TRANSPARENT_BG
                | COVER_BG
                | SOLID_BG
                | DARK_BG
                | GREEN_LYRIC
                | WHITE_LYRIC
                | BLACK_LYRIC
                | COVER_LYRIC
                | LAST_LYRIC
                | RESET_COLORS
        ) || id >= OPACITY
        {
            self.draw(hwnd);
        }
    }
}

unsafe fn rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    GetWindowRect(hwnd, &mut rect);
    rect
}
unsafe fn notice(hwnd: HWND, text: &str) {
    MessageBoxW(
        hwnd,
        wide(text).as_ptr(),
        w!("LyricPane"),
        MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
    );
}
unsafe fn open_file(hwnd: HWND) -> Option<PathBuf> {
    let mut buf = vec![0_u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: w!("Timed lyrics (*.lrc)\0*.lrc\0"),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        lpstrTitle: w!("Link lyrics to this track"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut dialog) == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(
        &buf[..buf.iter().position(|x| *x == 0)?],
    )))
}
unsafe fn link(hwnd: HWND, path: PathBuf) {
    let result = state(|ui| {
        ui.model.link(path)?;
        ui.save(hwnd);
        ui.tick(hwnd);
        Ok::<(), &'static str>(())
    });
    if let Some(Err(msg)) = result {
        notice(hwnd, msg);
    }
}

unsafe fn menu_item(menu: HMENU, id: usize, text: &str, checked: bool, enabled: bool) {
    let flags = if checked { MF_CHECKED } else { MF_STRING } | if enabled { 0 } else { MF_GRAYED };
    AppendMenuW(menu, flags, id, wide(text).as_ptr());
}
unsafe fn sep(menu: HMENU) {
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
}
unsafe fn popup(hwnd: HWND) {
    let root = CreatePopupMenu();
    if root.is_null() {
        return;
    }
    let popup_song = state(|ui| ui.model.song()).flatten();
    state(|ui| {
        let c = &ui.model.config;
        let add = |id, text: &str, check, enabled| menu_item(root, id, text, check, enabled);
        menu_item(root, 0, ui.model.status_text(), false, false);
        sep(root);
        let visible = IsWindowVisible(hwnd) != 0;
        add(
            VISIBILITY,
            match (visible, ui.keys[0]) {
                (true, true) => "Hide overlay\tCtrl+Alt+H",
                (false, true) => "Show overlay\tCtrl+Alt+H",
                (true, false) => "Hide overlay",
                (false, false) => "Show overlay",
            },
            false,
            !visible || ui.tray || ui.keys[0],
        );
        add(
            LOCK,
            if ui.keys[1] {
                "Click-through\tCtrl+Alt+L"
            } else {
                "Click-through"
            },
            ui.locked,
            ui.tray || ui.keys[1],
        );
        sep(root);
        let type_menu = CreatePopupMenu();
        let current_face = c.font_family.replace('&', "&&");
        menu_item(
            type_menu,
            FONT,
            &format!("Choose font…    {current_face}"),
            false,
            true,
        );
        menu_item(type_menu, FONT_RESET, "Reset font and size", false, true);
        sep(type_menu);
        menu_item(
            type_menu,
            ALIGN_LEFT,
            "Align left",
            c.alignment == Alignment::Left,
            true,
        );
        menu_item(
            type_menu,
            ALIGN_CENTER,
            "Center",
            c.alignment == Alignment::Center,
            true,
        );
        menu_item(
            type_menu,
            ALIGN_RIGHT,
            "Align right",
            c.alignment == Alignment::Right,
            true,
        );
        menu_item(
            type_menu,
            ALIGN_CYCLE,
            "Cycle alignment (when focused)\tCtrl+Shift+A",
            false,
            true,
        );
        AppendMenuW(root, MF_POPUP, type_menu as usize, w!("Font and alignment"));
        let text = CreatePopupMenu();
        menu_item(text, CUSTOM_LYRIC, "Choose color…", false, true);
        menu_item(
            text,
            LAST_LYRIC,
            &format!("Fixed   #{:06X}", c.lyric_color),
            !c.cover_lyrics,
            true,
        );
        menu_item(text, COVER_LYRIC, "From album cover", c.cover_lyrics, true);
        sep(text);
        menu_item(text, WHITE_LYRIC, "White", false, true);
        menu_item(text, GREEN_LYRIC, "Spotify green", false, true);
        menu_item(text, BLACK_LYRIC, "Black", false, true);
        AppendMenuW(root, MF_POPUP, text as usize, w!("Lyrics color"));
        let bg = CreatePopupMenu();
        menu_item(bg, CUSTOM_BG, "Choose color…", false, true);
        menu_item(
            bg,
            SOLID_BG,
            &format!("Solid   #{:06X}", c.background_color),
            !c.transparent && !c.cover_background,
            true,
        );
        menu_item(bg, DARK_BG, "Charcoal", false, true);
        menu_item(
            bg,
            COVER_BG,
            "From album cover",
            c.cover_background && !c.transparent,
            true,
        );
        menu_item(
            bg,
            TRANSPARENT_BG,
            if ui.keys[2] {
                "Transparent\tCtrl+Alt+M"
            } else {
                "Transparent"
            },
            c.transparent,
            true,
        );
        sep(bg);
        for (i, p) in OPACITIES.into_iter().enumerate() {
            menu_item(
                bg,
                OPACITY + i,
                &format!("{p}% background opacity"),
                !c.transparent && c.opacity == p,
                true,
            );
        }
        AppendMenuW(root, MF_POPUP, bg as usize, w!("Background"));
        let appearance = CreatePopupMenu();
        menu_item(appearance, BIGGER, "Larger\tWheel up", false, c.scale < 180);
        menu_item(
            appearance,
            SMALLER,
            "Smaller\tWheel down",
            false,
            c.scale > 70,
        );
        sep(appearance);
        menu_item(appearance, CENTER, "Reset size and position", false, true);
        menu_item(
            appearance,
            RESET_COLORS,
            "Reset colors and opacity",
            false,
            true,
        );
        AppendMenuW(root, MF_POPUP, appearance as usize, w!("Size and defaults"));
        let timing = CreatePopupMenu();
        menu_item(
            timing,
            EARLIER,
            "Show earlier\tCtrl + wheel up",
            false,
            true,
        );
        menu_item(timing, LATER, "Show later\tCtrl + wheel down", false, true);
        menu_item(timing, RESET, "Reset timing", false, true);
        AppendMenuW(
            root,
            MF_POPUP,
            timing as usize,
            wide(&format!("Timing    {:+.1} s", c.offset as f64 / 1000.)).as_ptr(),
        );
        if !ui.model.demo {
            sep(root);
            let song = ui.model.song();
            let file = song
                .as_ref()
                .is_some_and(|s| c.files.contains_key(&s.key()));
            add(OPEN, "Link a .lrc file…", false, song.is_some());
            if file {
                add(UNLINK, "Unlink this file", false, true);
            }
            add(RETRY, "Retry / reload lyrics", false, song.is_some());
            sep(root);
            let sources = CreatePopupMenu();
            let selected = if c.online == Some(true) {
                Some(c.provider.unwrap_or(Provider::LrcLib))
            } else {
                None
            };
            for (id, provider, label) in SOURCES {
                menu_item(sources, id, label, selected == Some(provider), true);
                if id == CLASSIC {
                    sep(sources);
                }
            }
            sep(sources);
            menu_item(sources, LOCAL, "Local files only", selected.is_none(), true);
            AppendMenuW(root, MF_POPUP, sources as usize, w!("Lyrics sources"));
            if let (Some(Provider::Auto), Some(current)) = (selected, song.as_ref()) {
                let priority = CreatePopupMenu();
                let pinned = c.preferred.get(&current.key()).copied();
                menu_item(
                    priority,
                    SONG_AUTO,
                    "Use automatic lookup",
                    pinned.is_none(),
                    true,
                );
                sep(priority);
                for (i, (_, provider, label)) in SOURCES.iter().copied().enumerate() {
                    if provider.is_catalog() {
                        menu_item(
                            priority,
                            SONG_START + i,
                            label,
                            pinned == Some(provider),
                            true,
                        );
                    }
                }
                AppendMenuW(
                    root,
                    MF_POPUP,
                    priority as usize,
                    w!("Source for this song"),
                );
            }
            let search = CreatePopupMenu();
            for (id, label) in [
                (SITE_NETEASE, "NetEase Cloud Music · 网易云音乐"),
                (SITE_PETIT, "PetitLyrics · プチリリ"),
                (SITE_MELON, "Melon · 멜론"),
            ] {
                menu_item(search, id, label, false, song.is_some());
            }
            AppendMenuW(
                root,
                MF_POPUP,
                search as usize,
                w!("Search song in browser"),
            );
        }
        sep(root);
        add(HELP, "Help and privacy", false, true);
        add(EXIT, "Quit LyricPane", false, true);
    });
    let mut point = POINT::default();
    GetCursorPos(&mut point);
    SetForegroundWindow(hwnd);
    let command = TrackPopupMenu(
        root,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        point.x,
        point.y,
        0,
        hwnd,
        null(),
    );
    DestroyMenu(root);
    PostMessageW(hwnd, WM_NULL, 0, 0);
    if (SONG_AUTO..SONG_START + SOURCES.len()).contains(&(command as usize)) {
        if let Some(song) = popup_song {
            let changed = state(|ui| {
                if ui.model.song().as_ref() != Some(&song) {
                    return true;
                }
                let c = &mut ui.model.config;
                if c.online != Some(true) || c.provider != Some(Provider::Auto) {
                    return false;
                }
                if command as usize == SONG_AUTO {
                    c.preferred.remove(&song.key());
                } else {
                    let p = SOURCES[command as usize - SONG_START].1;
                    if !p.is_catalog() {
                        return false;
                    }
                    c.preferred.insert(song.key(), p);
                }
                ui.model.reload(Instant::now());
                ui.save(hwnd);
                ui.tick(hwnd);
                false
            });
            if changed == Some(true) {
                notice(hwnd, "The song changed. Select the source again.");
            }
        }
    } else if command > 0 {
        PostMessageW(hwnd, WM_COMMAND, command as usize, 0);
    }
}

const HELP_TEXT: &str = concat!(
    "Right-click for font, alignment, colors and lyric sources. ",
    "The background follows the album cover by default.\n\n",
    "Wheel resizes. Ctrl + wheel changes timing by 0.1 seconds.\n",
    "Ctrl + Alt + H   Show or hide\n",
    "Ctrl + Alt + L   Toggle click-through\n",
    "Ctrl + Alt + M   Toggle transparent background\n\n",
    "Drop a timed .lrc file or place Artist - Title.lrc in the Lyrics folder beside the app. ",
    "In Automatic mode, Source for this song remembers one service for this recording. ",
    "Regional searches open in your browser only when selected. ",
    "Cover colors use the Windows media thumbnail.\n\n",
    "LyricPane ",
    env!("CARGO_PKG_VERSION"),
    "   •   Independent desktop tool"
);

unsafe fn choose_color(hwnd: HWND, id: usize) {
    let Some(current) = state(|ui| {
        if id == CUSTOM_LYRIC {
            ui.model.config.lyric_color
        } else {
            ui.model.config.background_color
        }
    }) else {
        return;
    };
    let mut choices = [
        0xffffff, 0x1ed760, 0x121212, 0x232323, 0x0c3e2e, 0x154573, 0x70286d, 0x000000, 0xffc547,
        0xff9972, 0x62e0bc, 0x86c9ff, 0xbb99ff, 0xff91c2, 0xededed, 0x474747,
    ]
    .map(paint::color);
    let mut cc = CHOOSECOLORW {
        lStructSize: size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: hwnd,
        rgbResult: paint::color(current),
        lpCustColors: choices.as_mut_ptr(),
        Flags: CC_FULLOPEN | CC_RGBINIT | CC_ANYCOLOR,
        ..Default::default()
    };
    if ChooseColorW(&mut cc) == 0 {
        return;
    }
    let rgb = paint::color(cc.rgbResult);
    state(|ui| {
        if id == CUSTOM_LYRIC {
            ui.model.config.lyric_color = rgb;
            ui.choose(hwnd, LAST_LYRIC);
        } else {
            ui.model.config.background_color = rgb;
            ui.choose(hwnd, SOLID_BG);
        }
    });
}
unsafe fn choose_font(hwnd: HWND) {
    let Some((family, weight, italic, scale)) = state(|u| {
        let c = &u.model.config;
        (c.font_family.clone(), c.font_weight, c.font_italic, c.scale)
    }) else {
        return;
    };
    let dpi = GetDpiForSystem().max(72) as i32;
    let points = (scale * 28 + 50) / 100;
    let mut font = LOGFONTW {
        lfHeight: -((points * dpi + 36) / 72),
        lfWeight: weight,
        lfItalic: italic as u8,
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    for (dst, src) in font.lfFaceName[..31].iter_mut().zip(family.encode_utf16()) {
        *dst = src;
    }
    let mut chooser = CHOOSEFONTW {
        lStructSize: size_of::<CHOOSEFONTW>() as u32,
        hwndOwner: hwnd,
        lpLogFont: &mut font,
        Flags: CF_SCREENFONTS
            | CF_SCALABLEONLY
            | CF_INITTOLOGFONTSTRUCT
            | CF_FORCEFONTEXIST
            | CF_NOVERTFONTS
            | CF_LIMITSIZE,
        nSizeMin: 20,
        nSizeMax: 50,
        iPointSize: points * 10,
        ..Default::default()
    };
    if ChooseFontW(&mut chooser) == 0 {
        return;
    }
    let end = font.lfFaceName.iter().position(|c| *c == 0).unwrap_or(31);
    let selected = String::from_utf16_lossy(&font.lfFaceName[..end]);
    if selected.trim().is_empty() {
        return;
    }
    state(|u| {
        let c = &mut u.model.config;
        c.font_family = selected;
        c.font_weight = font.lfWeight.clamp(1, 1000);
        c.font_italic = font.lfItalic != 0;
        if chooser.iPointSize > 0 && chooser.iPointSize != points * 10 {
            c.scale = ((chooser.iPointSize * 100 + 140) / 280).clamp(70, 180);
        }
        u.place(hwnd, true);
        u.save(hwnd);
    });
}

unsafe fn open_search(hwnd: HWND, id: usize) {
    let site = match id {
        SITE_PETIT => Site::PetitLyrics,
        SITE_NETEASE => Site::NetEase,
        SITE_MELON => Site::Melon,
        _ => return,
    };
    let Some(url) = state(|u| u.model.song().and_then(|s| site.url(&s))).flatten() else {
        notice(hwnd, "Play a song with a title in Spotify.");
        return;
    };
    // Only a fixed HTTPS origin and encoded search text are passed to Windows.
    if ShellExecuteW(
        hwnd,
        w!("open"),
        wide(&url).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    ) as isize
        <= 32
    {
        notice(
            hwnd,
            "Windows could not open the search. Check your default browser.",
        );
    }
}
unsafe fn command(hwnd: HWND, id: usize) {
    match id {
        EXIT => {
            DestroyWindow(hwnd);
        }
        OPEN => {
            let song = state(|u| u.model.song()).flatten();
            if let Some(file) = open_file(hwnd) {
                if song != state(|u| u.model.song()).flatten() {
                    notice(hwnd, "The song changed. Choose the file again.");
                } else {
                    link(hwnd, file);
                }
            }
        }
        HELP => notice(hwnd, &format!("{HELP_TEXT}\n\n{NETWORK_INFO}")),
        CUSTOM_LYRIC | CUSTOM_BG => choose_color(hwnd, id),
        FONT => choose_font(hwnd),
        SITE_NETEASE | SITE_PETIT | SITE_MELON => open_search(hwnd, id),
        id if SOURCES.iter().any(|item| item.0 == id) => {
            let Some(&(_, mode, name)) = SOURCES.iter().find(|item| item.0 == id) else {
                return;
            };
            let current = state(|ui| {
                let c = &ui.model.config;
                c.provider.filter(|_| c.online == Some(true))
            })
            .flatten();
            let known = current == Some(mode)
                || current == Some(Provider::Auto)
                || (current == Some(Provider::Classic)
                    && matches!(mode, Provider::LrcLib | Provider::LrcApi | Provider::Amll));
            if !known {
                let text = match mode {
                    Provider::Auto => format!("Enable all six sources?\n\n{NETWORK_INFO}"),
                    Provider::Classic => concat!(
                        "Enable Classic lookup?\n\nLRCLIB, LrcAPI and AMLL may receive title and artist. ",
                        "LRCLIB may receive album and duration."
                    ).to_string(),
                    _ => {
                        let metadata = match mode {
                            Provider::LrcLib | Provider::Better => "title, artist, album and duration",
                            Provider::LyricsDb => "title, artist and duration",
                            _ => "title and artist",
                        };
                        format!("Use {name} for lyrics?\n\nThis sends the {metadata} to {name}. Local files take priority.")
                    }
                };
                if MessageBoxW(
                    hwnd,
                    wide(&text).as_ptr(),
                    w!("LyricPane · Lyrics sources"),
                    MB_YESNO | MB_ICONQUESTION | MB_TOPMOST,
                ) != IDYES
                {
                    return;
                }
            }
            state(|ui| {
                ui.model.config.online = Some(true);
                ui.model.config.provider = Some(mode);
                ui.model.reload(Instant::now());
                ui.save(hwnd);
                ui.tick(hwnd);
            });
        }
        _ => {
            state(|ui| ui.choose(hwnd, id));
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp == SAVE_TIMER => {
            state(|ui| {
                if ui.pending_save {
                    ui.save(hwnd);
                }
            });
        }
        WM_TIMER if wp == CUE_TIMER => {
            state(|ui| ui.tick(hwnd));
        }
        REFRESH => {
            state(|ui| ui.tick(hwnd));
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            ValidateRect(hwnd, null());
        }
        WM_LBUTTONDOWN => {
            ReleaseCapture();
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, GetMessagePos() as isize);
        }
        WM_RBUTTONUP | WM_CONTEXTMENU => popup(hwnd),
        WM_MOUSEWHEEL => {
            let up = (wp >> 16) as i16 > 0;
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let id = match (up, ctrl) {
                (true, true) => EARLIER,
                (false, true) => LATER,
                (true, false) => BIGGER,
                (false, false) => SMALLER,
            };
            command(hwnd, id);
        }
        WM_HOTKEY | WM_COMMAND => command(hwnd, wp & 0xffff),
        WM_KEYDOWN
            if wp == b'A' as usize
                && GetKeyState(VK_CONTROL as i32) < 0
                && GetKeyState(VK_SHIFT as i32) < 0
                && (lp & (1 << 30)) == 0 =>
        {
            command(hwnd, ALIGN_CYCLE);
        }
        WM_DROPFILES => {
            let drop = wp as HDROP;
            let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
            let n = DragQueryFileW(drop, 0, null_mut(), 0);
            if count == 1 && (1..=32768).contains(&n) {
                let mut buf = vec![0u16; n as usize + 1];
                let len = DragQueryFileW(drop, 0, buf.as_mut_ptr(), n + 1);
                DragFinish(drop);
                link(hwnd, OsString::from_wide(&buf[..len as usize]).into());
            } else {
                DragFinish(drop);
                notice(hwnd, "Drop one timed .lrc file at a time.");
            }
        }
        TRAY => match lp as u32 {
            WM_LBUTTONUP => command(hwnd, VISIBILITY),
            WM_RBUTTONUP => popup(hwnd),
            _ => {}
        },
        WM_EXITSIZEMOVE => {
            state(|ui| {
                let r = rect(hwnd);
                ui.model.config.position = Some((r.left, r.top));
                ui.place(hwnd, false);
                ui.save(hwnd);
            });
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            PostMessageW(hwnd, REPOSITION, 0, 0);
        }
        REPOSITION => {
            state(|ui| ui.place(hwnd, true));
        }
        REOPEN => {
            state(|ui| {
                ui.lock(hwnd, false);
                ui.show(hwnd);
            });
        }
        WARN_DRAW => notice(
            hwnd,
            "Windows could not update the overlay. Reopen LyricPane or reset its size from the tray menu.",
        ),
        WARN_SAVE => notice(
            hwnd,
            "Couldn’t save settings. Changes will last until you close LyricPane.",
        ),
        WM_DESTROY => {
            KillTimer(hwnd, CUE_TIMER);
            state(|ui| {
                ui.current.fetch_add(1, Ordering::Release);
                if ui.pending_save {ui.save(hwnd);}
                ui.tray_icon(hwnd, NIM_DELETE);
                for (i, registered) in ui.keys.iter().enumerate() {
                    if *registered {
                        UnregisterHotKey(hwnd, i as i32 + 1);
                    }
                }
            });
            PostQuitMessage(0);
        }
        _ => {
            if msg >= 0xc000 && state(|ui| ui.taskbar == msg) == Some(true) {
                state(|ui| {
                    ui.tray_icon(hwnd, NIM_ADD);
                    if !ui.tray {
                        ui.lock(hwnd, false);
                        ui.show(hwnd);
                    }
                });
            } else {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
        }
    }
    0
}

pub fn run(demo: bool) {
    // SAFETY: the class, UI and message loop belong to this thread. Win32
    // copies temporary text during each call. Worker threads own no UI handles.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let class = if demo {
            w!("LyricPane.Preview.15")
        } else {
            w!("LyricPane.Window.15")
        };
        let other = FindWindowW(class, null());
        if !other.is_null() {
            PostMessageW(other, REOPEN, 0, 0);
            return;
        }
        if !demo
            && (!FindWindowW(w!("LyricPane.Window.1"), null()).is_null()
                || !FindWindowW(w!("LyricPane.Window.12"), null()).is_null()
                || !FindWindowW(w!("LyricPane.Window.13"), null()).is_null()
                || !FindWindowW(w!("LyricPane.Window.14"), null()).is_null())
        {
            notice(
                null_mut(),
                "An older LyricPane is running. Quit it from the tray to avoid overlapping overlays and shortcuts.",
            );
        }
        let instance = GetModuleHandleW(null());
        let mut icon = LoadIconW(instance, 101usize as _);
        if icon.is_null() {
            icon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let wc = WNDCLASSW {
            hInstance: instance,
            lpfnWndProc: Some(window_proc),
            lpszClassName: class,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_SIZEALL),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            notice(null_mut(), "Couldn’t register the overlay window.");
            return;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            class,
            w!("LyricPane"),
            WS_POPUP,
            0,
            0,
            layout::W,
            layout::H,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            notice(null_mut(), "Couldn’t open the overlay window.");
            return;
        }
        // On Windows 11 also explicitly opt out of system frame rounding.
        let corners = DWMWCP_DONOTROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corners as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let mut initial = Ui::new(hwnd, demo, icon);
        if !demo && (!initial.path.exists() || initial.model.config.provider.is_none()) {
            let c = &mut initial.model.config;
            if c.online != Some(false) && matches!(c.provider, None | Some(Provider::Classic)) {
                let keep = match (c.online, c.provider) {
                    (Some(true), Some(Provider::Classic)) => "keep the three previous sources",
                    (Some(true), _) => "keep LRCLIB only",
                    _ => "use local files only",
                };
                let text = format!(
                    "Enable six lyrics sources?\n\n{NETWORK_INFO}\n\nChoose No to {keep}. You can change this in Lyrics sources."
                );
                let choice = MessageBoxW(
                    hwnd,
                    wide(&text).as_ptr(),
                    w!("LyricPane · Lyrics sources"),
                    MB_YESNOCANCEL | MB_TOPMOST | MB_ICONQUESTION,
                );
                if !matches!(choice, IDYES | IDNO) {
                    DestroyWindow(hwnd);
                    return;
                }
                if choice == IDYES {
                    c.online = Some(true);
                    c.provider = Some(Provider::Auto);
                }
            }
            c.online.get_or_insert(false);
            c.provider.get_or_insert(Provider::LrcLib);
            initial.save(hwnd);
        }
        STATE.with(|s| *s.borrow_mut() = Some(initial));
        state(|ui| {
            ui.tray_icon(hwnd, NIM_ADD);
            for (i, key) in [b'H', b'L', b'M'].into_iter().enumerate() {
                ui.keys[i] = RegisterHotKey(
                    hwnd,
                    i as i32 + 1,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    key.into(),
                ) != 0;
            }
            ui.layer(hwnd);
            ui.place(hwnd, false);
        });
        DragAcceptFiles(hwnd, 1);
        state(|ui| ui.show(hwnd));
        UpdateWindow(hwnd);
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        STATE.with(|s| s.borrow_mut().take());
    }
}
