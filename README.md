# LyricPane

A lightweight Windows overlay for Spotify desktop. It shows the song title, artist and two synced lyric lines. Right-click the overlay or tray icon to change the font, colors, alignment or lyric source.

## Build and run

Use 64-bit Windows 10 (1809 or later) or Windows 11, [Rust](https://rustup.rs/) 1.85 or newer with the x64 MSVC toolchain, and Visual Studio Build Tools with **Desktop development with C++** and the Windows SDK.

Open Developer PowerShell in the repository root and run

```powershell
cargo test --locked
cargo build --release --locked
.\target\release\lyricpane.exe
```

Play a track in Spotify, or run the executable with `--demo` for a silent preview. Online lookup sends track metadata to the selected services. For offline lyrics, choose **Local files only** and drop a timed UTF-8 `.lrc` file onto the overlay.
