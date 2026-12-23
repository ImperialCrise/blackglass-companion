//! Notices what Windows shows at the top middle of the screen, where a MacBook has its notch.
//! The Mac then slides the picture down for as long as it is useful.
//! Only positions and program names are looked at, never what the windows contain.

use crate::{game::program_name, log, Hub};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::UI::WindowsAndMessaging::*;

const STEP: Duration = Duration::from_millis(120);
/// A bar that stays there is shown for a moment, then only when the cursor comes back to it
const GLANCE: Duration = Duration::from_secs(6);

/// They cover the whole screen, with their buttons at the top middle
const OVERLAYS: [&str; 6] = [
    "snippingtool", "screenclippinghost", "gamebar", "gamebarftserver", "powertoys.measuretoolui", "powertoys.powerocr",
];
/// Bubbles and menus: they follow the cursor and leave by themselves
const PASSING: [&str; 4] = ["tooltips_class32", "#32768", "Xaml_WindowedPopupClass", "SysShadow"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Everything waits for it: capture, Game Bar
    Overlay,
    /// Recording, screen sharing, remote desktop...
    Bar,
}

struct Seen {
    place: RECT,
    class: String,
    program: u32,
}

fn sort(seen: &Seen, screen: RECT, name: impl FnOnce(u32) -> String) -> Option<Kind> {
    let (width, height) = (screen.right - screen.left, screen.bottom - screen.top);
    let place = seen.place;
    let (wide, tall) = (place.right - place.left, place.bottom - place.top);
    if PASSING.contains(&seen.class.as_str()) {
        return None;
    }
    if wide >= width && tall >= height {
        return OVERLAYS.contains(&name(seen.program).as_str()).then_some(Kind::Overlay);
    }
    // The notch and what the Mac shows beside it: the middle third, over a twentieth of the height
    let under = place.left < screen.right - width / 3 && place.right > screen.left + width / 3 && place.top < screen.top + height / 25 && place.bottom > screen.top + 8;
    let bar = wide >= 120 && wide <= width * 3 / 4 && tall >= 16 && tall <= height / 5;
    (under && bar).then_some(Kind::Bar)
}

fn is_near(cursor: POINT, screen: RECT) -> bool {
    let (width, height) = (screen.right - screen.left, screen.bottom - screen.top);
    cursor.y < screen.top + height / 6 && cursor.x > screen.left + width / 5 && cursor.x < screen.right - width / 5
}

#[derive(Default)]
struct Room {
    bar_since: Option<Instant>,
    near_until: Option<Instant>,
}

impl Room {
    fn step(&mut self, now: Instant, kind: Option<Kind>, near: bool) -> bool {
        if kind != Some(Kind::Bar) {
            *self = Self::default();
            return kind.is_some();
        }
        let since = *self.bar_since.get_or_insert(now);
        if near {
            self.near_until = Some(now + Duration::from_secs(1));
        }
        now.duration_since(since) < GLANCE || self.near_until.is_some_and(|until| now < until)
    }
}

unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
    let list = &mut *(list.0 as *mut Vec<Seen>);
    let style = WINDOW_EX_STYLE(GetWindowLongW(window, GWL_EXSTYLE) as u32);
    let mut cloaked = 0u32;
    if IsWindowVisible(window).as_bool()
        && style.contains(WS_EX_TOPMOST)
        // Clicks pass through: a decoration, nothing to reach
        && !style.contains(WS_EX_TRANSPARENT)
        && !(DwmGetWindowAttribute(window, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4).is_ok() && cloaked != 0)
    {
        let mut class = [0u16; 64];
        let length = GetClassNameW(window, &mut class) as usize;
        let mut seen = Seen { place: RECT::default(), class: String::from_utf16_lossy(&class[..length]), program: 0 };
        GetWindowThreadProcessId(window, Some(&mut seen.program));
        if GetWindowRect(window, &mut seen.place).is_ok() {
            list.push(seen);
        }
    }
    BOOL(1)
}

fn look(names: &mut HashMap<u32, String>) -> Option<(Option<Kind>, bool)> {
    let mut windows: Vec<Seen> = Vec::new();
    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let mut cursor = POINT::default();
    unsafe {
        EnumWindows(Some(collect), LPARAM(&mut windows as *mut _ as isize)).ok()?;
        GetMonitorInfoW(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY), &mut monitor).ok().ok()?;
        let _ = GetCursorPos(&mut cursor);
    }
    let mut found = None;
    for window in &windows {
        let kind = sort(window, monitor.rcMonitor, |id| names.entry(id).or_insert_with(|| program_name(id).unwrap_or_default()).clone());
        if found != Some(Kind::Overlay) {
            found = kind.or(found);
        }
    }
    Some((found, is_near(cursor, monitor.rcMonitor)))
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let mut room = Room::default();
        let mut names = HashMap::new();
        loop {
            std::thread::sleep(STEP);
            if hub.connected.load(Ordering::Acquire) == 0 {
                room = Room::default();
                names.clear();
                hub.make_room.store(false, Ordering::Release);
                continue;
            }
            let Some((kind, near)) = look(&mut names) else { continue };
            if names.len() > 200 {
                names.clear(); // Windows reuses numbers
            }
            let wanted = room.step(Instant::now(), kind, near);
            if hub.make_room.swap(wanted, Ordering::AcqRel) != wanted {
                log::write(if wanted { "Top of the screen: making room" } else { "Top of the screen: back to normal" });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: RECT = RECT { left: 0, top: 0, right: 2560, bottom: 1664 };

    fn seen(left: i32, top: i32, wide: i32, tall: i32, class: &str) -> Seen {
        Seen { place: RECT { left, top, right: left + wide, bottom: top + tall }, class: class.into(), program: 1 }
    }

    #[test]
    fn only_what_the_notch_hides_counts() {
        let sorted = |window: Seen, name: &str| sort(&window, SCREEN, |_| name.to_string());
        assert_eq!(sorted(seen(0, 0, 2560, 1664, "x"), "snippingtool"), Some(Kind::Overlay));
        assert_eq!(sorted(seen(0, 0, 2560, 1664, "x"), "nvidia overlay"), None);
        assert_eq!(sorted(seen(0, 0, 2560, 1664, "x"), "somegame"), None);
        assert_eq!(sorted(seen(1000, 0, 560, 60, "BBarWindowClass"), "mstsc"), Some(Kind::Bar));
        assert_eq!(sorted(seen(1080, 20, 400, 96, "x"), "zoom"), Some(Kind::Bar));
        assert_eq!(sorted(seen(0, 1604, 2560, 60, "Shell_TrayWnd"), "explorer"), None);
        assert_eq!(sorted(seen(1080, 300, 400, 96, "x"), "zoom"), None, "lower: nothing hides it");
        assert_eq!(sorted(seen(2100, 0, 440, 90, "x"), "discord"), None, "in a corner");
        assert_eq!(sorted(seen(900, 0, 760, 430, "x"), "chrome"), None, "a small video left there");
        assert_eq!(sorted(seen(1200, 10, 200, 40, "tooltips_class32"), "chrome"), None);
    }

    #[test]
    fn a_bar_left_there_does_not_keep_the_picture_down() {
        let start = Instant::now();
        let mut room = Room::default();
        for (ms, kind, near, expected) in [
            (0, None, true, false),
            (100, Some(Kind::Bar), false, true),
            (5900, Some(Kind::Bar), false, true),
            (6200, Some(Kind::Bar), false, false),
            (7000, Some(Kind::Bar), true, true), // the cursor comes back to it
            (7900, Some(Kind::Bar), false, true),
            (8100, Some(Kind::Bar), false, false),
            (8200, None, false, false),
            (8300, Some(Kind::Overlay), false, true),
            (60000, Some(Kind::Overlay), false, true),
            (60100, None, false, false),
        ] {
            assert_eq!(room.step(start + Duration::from_millis(ms), kind, near), expected, "{ms} ms");
        }
    }

    /// Prints what is noticed for a few seconds: cargo test watch_the_top -- --ignored --nocapture
    #[test]
    #[ignore]
    fn watch_the_top() {
        let mut names = HashMap::new();
        let mut last = None;
        for _ in 0..80 {
            let now = look(&mut names).map(|(kind, _)| kind);
            if now != last {
                println!("{now:?} {names:?}");
                last = now;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
