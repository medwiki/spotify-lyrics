//! Optional real-window check. Run in an interactive Windows session.
#![cfg(windows)]
use std::{
    process::{Child, Command},
    ptr::null,
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    core::w,
    Win32::{Foundation::*, UI::WindowsAndMessaging::*},
};

struct Preview(Child);
impl Drop for Preview {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn wait(label: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(8);
    while !f() {
        assert!(Instant::now() < until, "Timed out waiting for {label}");
        thread::sleep(Duration::from_millis(60));
    }
}

#[test]
#[ignore = "Requires an interactive Windows desktop"]
fn preview_overlay() {
    // Only send messages to the child process started by this test.
    let class = w!("LyricPane.Preview.15");
    unsafe {
        assert!(
            FindWindowW(class, null()).is_null(),
            "Close any open LyricPane preview first"
        );
        let mut child = Preview(
            Command::new(env!("CARGO_BIN_EXE_lyricpane"))
                .arg("--demo")
                .spawn()
                .unwrap(),
        );
        let mut window = std::ptr::null_mut();
        wait("preview", || {
            window = FindWindowW(class, null());
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            pid == child.0.id() && IsWindowVisible(window) != 0
        });
        let style = || GetWindowLongW(window, GWL_EXSTYLE) as u32;
        assert_ne!(style() & WS_EX_TOPMOST, 0);
        assert_ne!(style() & WS_EX_LAYERED, 0);
        let mut bounds = RECT::default();
        assert_ne!(GetWindowRect(window, &mut bounds), 0);
        assert!(bounds.right > bounds.left && bounds.bottom > bounds.top);
        // Exercise an actual resize and the composited transparency path.
        assert_ne!(PostMessageW(window, WM_HOTKEY, 3, 0), 0);
        assert_ne!(PostMessageW(window, WM_COMMAND, 5, 0), 0);
        let first = bounds.right - bounds.left;
        wait("smaller window", || {
            let mut next = RECT::default();
            GetWindowRect(window, &mut next);
            next.right - next.left < first
        });
        assert_ne!(PostMessageW(window, WM_HOTKEY, 3, 0), 0);
        assert_ne!(PostMessageW(window, WM_COMMAND, 6, 0), 0);
        wait("restored window", || {
            let mut next = RECT::default();
            GetWindowRect(window, &mut next);
            next.right - next.left == first
        });
        assert_ne!(PostMessageW(window, WM_CLOSE, 0, 0), 0);
        wait("normal exit", || child.0.try_wait().unwrap().is_some());
        assert!(child.0.wait().unwrap().success());
    }
}
