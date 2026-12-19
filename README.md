# LyricPane

A lightweight Windows overlay for Spotify desktop. It shows the song title, artist and two synced lyric lines. Right-click the overlay or tray icon to change the font, colors, alignment or lyric source.

## Build and run

For Windows 10 (1809 or later) or Windows 11, download the [latest release](https://github.com/medwiki/spotify-lyrics/releases/latest) for x64, x86 or ARM64. Run the EXE directly.

To build from source, install [Rust](https://rustup.rs/) 1.85 or newer with the MSVC toolchain and Visual Studio Build Tools with **Desktop development with C++** and the Windows SDK.

Open Developer PowerShell in the repository root and run

```powershell
cargo test --locked
cargo build --release --locked
.\target\release\lyricpane.exe
```

To cross-compile, install the matching Visual Studio C++ tools and use `rustup target add <target>` followed by `cargo build --release --locked --target <target>`. The targets are `x86_64-pc-windows-msvc`, `i686-pc-windows-msvc` and `aarch64-pc-windows-msvc`.

Play a track in Spotify, or run the executable with `--demo` for a silent preview. Online lookup sends track metadata to the selected services. For offline lyrics, choose **Local files only** and drop a timed UTF-8 `.lrc` file onto the overlay.
