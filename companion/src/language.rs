//! The few words Windows shows: French on a French Windows, English everywhere else.

use windows::Win32::Globalization::GetUserDefaultUILanguage;

const FRENCH: u16 = 0x0c;

pub fn in_french_or(french: &'static str, english: &'static str) -> &'static str {
    let primary = unsafe { GetUserDefaultUILanguage() } & 0x3ff;
    if primary == FRENCH { french } else { english }
}
