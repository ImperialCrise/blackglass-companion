//! The Mac draws the cursor itself, without waiting for the video: here it is hidden from the picture
//! and the Mac is told which shape to give it.

use crate::Hub;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const HIDDEN: u8 = 0;
/// Application-specific cursor: it stays visible in the video
pub const IN_VIDEO: u8 = 1;
pub const ARROW: u8 = 2;

/// Windows cursors and their code for the Mac
const SHAPES: [(PCWSTR, SYSTEM_CURSOR_ID, u8); 13] = [
    (IDC_ARROW, OCR_NORMAL, ARROW),
    (IDC_IBEAM, OCR_IBEAM, 3),
    (IDC_WAIT, OCR_WAIT, 4),
    (IDC_CROSS, OCR_CROSS, 5),
    (IDC_SIZENWSE, OCR_SIZENWSE, 6),
    (IDC_SIZENESW, OCR_SIZENESW, 7),
    (IDC_SIZEWE, OCR_SIZEWE, 8),
    (IDC_SIZENS, OCR_SIZENS, 9),
    (IDC_SIZEALL, OCR_SIZEALL, 10),
    (IDC_NO, OCR_NO, 11),
    (IDC_HAND, OCR_HAND, 12),
    (IDC_APPSTARTING, OCR_APPSTARTING, ARROW),
    (IDC_UPARROW, OCR_UP, ARROW),
];

/// Reloads the cursors chosen in Windows settings
pub fn restore() {
    let _ = unsafe { SystemParametersInfoW(SPI_SETCURSORS, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
}

fn hide_all() {
    let (and, xor) = ([0xffu8; 128], [0u8; 128]);
    for (_, id, _) in SHAPES {
        unsafe {
            // SetSystemCursor keeps and will destroy the cursor it is given
            if let Ok(blank) = CreateCursor(None, 0, 0, 32, 32, and.as_ptr().cast(), xor.as_ptr().cast()) {
                let _ = SetSystemCursor(blank, id);
            }
        }
    }
}

fn current() -> u8 {
    unsafe {
        let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut info).is_err() {
            // Lock screen or administrator prompt: an arrow is better than nothing
            return ARROW;
        }
        if info.flags != CURSOR_SHOWING {
            return HIDDEN;
        }
        SHAPES
            .iter()
            .find(|(name, _, _)| LoadCursorW(None, *name).is_ok_and(|known| known == info.hCursor))
            .map_or(IN_VIDEO, |(_, _, code)| *code)
    }
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let mut hidden = false;
        loop {
            let wanted = hub.cursor_on_mac.load(Ordering::Acquire);
            if wanted != hidden {
                if wanted { hide_all() } else { restore() }
                hidden = wanted;
            }
            if hidden {
                hub.cursor_shape.store(current(), Ordering::Release);
            }
            std::thread::sleep(Duration::from_millis(if hidden { 8 } else { 100 }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Touches the real cursors for a moment: run it by hand
    #[test]
    #[ignore]
    fn shapes_are_still_recognised_once_hidden() {
        let before = current();
        hide_all();
        std::thread::sleep(Duration::from_millis(300));
        let after = current();
        let handles: Vec<_> = SHAPES.iter().map(|(name, _, _)| unsafe { LoadCursorW(None, *name) }.unwrap()).collect();
        restore();
        println!("before {before}, hidden {after}");
        assert_eq!(before, after);
        assert!(handles.windows(2).all(|pair| pair[0] != pair[1]));
    }
}
