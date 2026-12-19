//! Draw the LyricPane emblem at icon scale and compile the Windows resources.
use std::{env, fs, io, path::PathBuf, process::Command};

// A closing quote with a round head and a curved, diagonally cut tail.
// Draw the outline directly so its shape never depends on installed fonts.
fn quote(x: f32, y: f32) -> bool {
    if x * x + y * y <= 2.25 * 2.25 {
        return true;
    }
    let r2 = (x + 3.) * (x + 3.) + y * y;
    y >= 0. && x >= 0.5 * y - 3.8 && (3.75 * 3.75..=5.25 * 5.25).contains(&r2)
}

fn pixel(x: u32, y: u32, side: u32) -> [u8; 4] {
    // Supersample the two white marks and the violet disc on a 16-unit grid.
    // The icon DIB uses straight (unpremultiplied) BGRA.
    let mut covered = 0u32;
    let mut white = 0u32;
    let coord = |v, i| (v as f32 + (i as f32 + 0.5) / 8.) * 16. / side as f32;
    for j in 0..8 {
        let y = coord(y, j);
        for i in 0..8 {
            let x = coord(x, i);
            if (x - 8.) * (x - 8.) + (y - 8.) * (y - 8.) > 64. {
                continue;
            }
            covered += 1;
            if quote(x - 5.1, y - 6.95) || quote(x - 10.9, y - 6.95) {
                white += 1;
            }
        }
    }
    if covered == 0 {
        return [0; 4];
    }
    let channel =
        |base: u32| ((base * (covered - white) + 255 * white + covered / 2) / covered) as u8;
    [
        channel(0xe8),
        channel(0x44),
        channel(0x60),
        ((255 * covered + 32) / 64) as u8,
    ]
}

fn icon() -> Vec<u8> {
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut ico = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    let mut data = Vec::new();
    for n in sizes {
        let stride = n.div_ceil(32) * 4;
        let mut mask = vec![0u8; (stride * n) as usize];
        let start = data.len();
        // BITMAPINFOHEADER. The height includes both the color and AND bitmaps.
        for field in [40, n, n * 2, 1 | (32 << 16), 0, 4 * n * n, 0, 0, 0, 0] {
            data.extend(field.to_le_bytes());
        }
        for row in 0..n {
            for x in 0..n {
                let bgra = pixel(x, n - 1 - row, n);
                data.extend(bgra);
                if bgra[3] == 0 {
                    mask[(row * stride + x / 8) as usize] |= 0x80 >> (x % 8);
                }
            }
        }
        data.extend(mask);
        let offset = 6 + 16 * sizes.len() + start;
        ico.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend(((data.len() - start) as u32).to_le_bytes());
        ico.extend((offset as u32).to_le_bytes());
    }
    ico.extend(data);
    ico
}

fn resources() -> String {
    let part = |name| env::var(name).unwrap_or_else(|_| "0".into());
    let major = part("CARGO_PKG_VERSION_MAJOR");
    let minor = part("CARGO_PKG_VERSION_MINOR");
    let patch = part("CARGO_PKG_VERSION_PATCH");
    let version = format!("{major}.{minor}.{patch}");
    format!(
        r#"
101 ICON "lyricpane.ico"
1 VERSIONINFO
 FILEVERSION {major},{minor},{patch},0
 PRODUCTVERSION {major},{minor},{patch},0
 FILEOS 0x40004
 FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904B0"
  BEGIN
   VALUE "FileDescription", "LyricPane - Desktop lyrics\0"
   VALUE "FileVersion", "{version}\0"
   VALUE "OriginalFilename", "LyricPane.exe\0"
   VALUE "ProductName", "LyricPane\0"
   VALUE "ProductVersion", "{version}\0"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation", 0x409, 1200
 END
END
"#
    )
}

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("lyricpane.ico"), icon())?;
    fs::write(out.join("lyricpane.rc"), resources())?;

    let target = env::var("TARGET").unwrap();
    let msvc = target.ends_with("msvc");
    let (key, tool, file) = if msvc {
        ("RC", "rc.exe".to_owned(), "lyricpane.res")
    } else {
        let arch = target.split('-').next().unwrap();
        (
            "WINDRES",
            format!("{arch}-w64-mingw32-windres"),
            "lyricpane.o",
        )
    };
    println!("cargo:rerun-if-env-changed={key}");
    let compiler = env::var_os(key).unwrap_or_else(|| tool.into());
    let invoke = |name: &std::ffi::OsStr| {
        let mut cmd = Command::new(name);
        cmd.current_dir(&out);
        if msvc {
            cmd.args(["/nologo", "/fo", file, "lyricpane.rc"]);
        } else {
            cmd.args(["-O", "coff", "-i", "lyricpane.rc", "-o", file]);
        }
        cmd.status()
    };
    let mut status = invoke(&compiler);
    if !msvc
        && env::var_os(key).is_none()
        && matches!(&status, Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        status = invoke("windres".as_ref());
    }
    match status {
        Ok(code) if code.success() => println!("cargo:rustc-link-arg-bins={}", out.join(file).display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => println!("cargo:warning=Windows resource compiler missing. Set {key} to embed the app icon and version."),
        Err(e) => return Err(e),
        Ok(code) => return Err(io::Error::other(format!("Windows resource compiler failed with {code}"))),
    }
    Ok(())
}
