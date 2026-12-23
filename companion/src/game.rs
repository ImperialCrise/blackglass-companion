//! Guesses whether a game fills the screen, so that the Mac switches mouse mode by itself.
//! Only the foreground window and the cursor are looked at: the game itself is never touched.

use crate::Hub;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

const STEP: Duration = Duration::from_millis(250);
/// The cursor also disappears for a moment when typing
const HIDDEN_FOR: Duration = Duration::from_millis(1000);
const LEFT_FOR: Duration = Duration::from_millis(500);

/// In full screen they also hide the cursor, but they are not games
const NOT_GAMES: [&str; 24] = [
    "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "zen", "vlc", "mpv", "mpc-hc", "mpc-hc64", "mpc-be64", "potplayermini64",
    "wmplayer", "microsoft.media.player", "video.ui", "applicationframehost", "powerpnt", "kodi", "plex", "stremio", "windowsterminal", "code",
];

#[derive(Default)]
struct Watch {
    playing: bool,
    since: Option<Instant>,
}

impl Watch {
    /// `full`: a window covers the screen. `sign`: it behaves like a game.
    fn step(&mut self, now: Instant, full: bool, sign: bool) -> bool {
        // A game menu shows the cursor again: only leaving full screen counts for stopping
        let (change, delay) = if self.playing { (!full, LEFT_FOR) } else { (full && sign, HIDDEN_FOR) };
        if !change {
            self.since = None;
        } else if now.duration_since(*self.since.get_or_insert(now)) >= delay {
            self.playing = !self.playing;
            self.since = None;
        }
        self.playing
    }
}

fn covers(window: RECT, screen: RECT) -> bool {
    window.left <= screen.left && window.top <= screen.top && window.right >= screen.right && window.bottom >= screen.bottom
}

fn is_full_screen(window: HWND) -> bool {
    unsafe {
        let mut class = [0u16; 64];
        let length = GetClassNameW(window, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..length]);
        if window.is_invalid() || ["Progman", "WorkerW", "Shell_TrayWnd", "XamlExplorerHostIslandWindow", "Windows.UI.Core.CoreWindow"].contains(&class.as_str()) {
            return false;
        }
        let mut place = RECT::default();
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetWindowRect(window, &mut place).is_ok()
            && GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool()
            && covers(place, monitor.rcMonitor)
            // A maximized window also overflows the screen a little, but keeps its title bar
            && GetWindowLongW(window, GWL_STYLE) as u32 & WS_CAPTION.0 != WS_CAPTION.0
    }
}

/// Whether a program of this name runs, in any session
pub fn is_running(name: &str) -> bool {
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let (mut found, mut more) = (false, Process32FirstW(list, &mut entry).is_ok());
        while more && !found {
            let length = entry.szExeFile.iter().position(|letter| *letter == 0).unwrap_or(entry.szExeFile.len());
            found = String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case(name);
            more = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
        found
    }
}

/// Program name, read from the public Windows list without opening the program
pub fn program_name(id: u32) -> Option<String> {
    unsafe {
        let list = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        let mut more = Process32FirstW(list, &mut entry).is_ok();
        while more && found.is_none() {
            if entry.th32ProcessID == id {
                let end = entry.szExeFile.iter().position(|unit| *unit == 0).unwrap_or(entry.szExeFile.len());
                found = Some(String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase());
            }
            more = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
        found.map(|name| name.trim_end_matches(".exe").to_string())
    }
}

fn is_cursor_hidden() -> bool {
    let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    unsafe { GetCursorInfo(&mut info) }.is_ok() && info.flags != CURSOR_SHOWING
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let mut watch = Watch::default();
        let mut known = (0, false);
        loop {
            std::thread::sleep(STEP);
            if hub.connected.load(Ordering::Acquire) == 0 {
                watch = Watch::default();
                hub.playing.store(false, Ordering::Release);
                continue;
            }
            let window = unsafe { GetForegroundWindow() };
            let full = is_full_screen(window);
            let sign = full && {
                let mut id = 0;
                unsafe { GetWindowThreadProcessId(window, Some(&mut id)) };
                if known.0 != id {
                    known = (id, program_name(id).is_some_and(|name| !NOT_GAMES.contains(&name.as_str())));
                }
                known.1 && (is_cursor_hidden() || unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN))
            };
            hub.playing.store(watch.step(Instant::now(), full, sign), Ordering::Release);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_mode_waits_and_survives_menus() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut watch = Watch::default();
        for (ms, full, sign, expected) in [
            (0, false, false, false),
            (100, true, true, false),
            (600, true, false, false), // cursor is back: it was not a game
            (700, true, true, false),
            (1600, true, true, false),
            (1700, true, true, true),
            (1800, true, false, true), // game menu
            (9000, true, false, true),
            (9100, false, false, true), // glance at another window
            (9300, true, false, true),
            (9400, false, false, true),
            (9900, false, false, false),
        ] {
            assert_eq!(watch.step(at(ms), full, sign), expected, "{ms} ms");
        }
    }

    #[test]
    fn only_a_whole_screen_counts() {
        let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
        let screen = rect(0, 0, 3440, 1440);
        assert!(covers(screen, screen));
        assert!(covers(rect(-1, -1, 3441, 1441), screen));
        assert!(!covers(rect(0, 0, 3440, 1392), screen));
    }

    #[test]
    fn program_names_are_read_from_the_public_list() {
        assert!(program_name(std::process::id()).unwrap().starts_with("blackglasscompanion"));
        assert_eq!(program_name(u32::MAX), None);
    }
}
