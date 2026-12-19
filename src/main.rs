#![cfg_attr(windows, windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]
mod aliases;
mod app;
#[cfg(windows)]
mod desktop;
mod layout;
mod lookup;
mod lrc;
mod media;
#[cfg(windows)]
mod net;
mod netease;
#[cfg(windows)]
mod paint;
mod pixels;
mod providers;
mod ttml;

#[cfg(windows)]
fn main() {
    desktop::run(std::env::args_os().any(|a| a == "--demo"));
}
#[cfg(not(windows))]
fn main() {
    eprintln!(
        "LyricPane uses the Windows desktop media API. Build for Windows 10 (1809+) or Windows 11."
    );
    std::process::exit(1);
}
