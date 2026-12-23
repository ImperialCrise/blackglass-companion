//! Files sent by the Mac: they arrive in "From Mac" on the desktop.
//! Screenshots also go to the clipboard. Nothing is ever opened or replaced.

use crate::clipboard;
use crate::protocol::*;
use std::fs::{create_dir_all, remove_file, rename, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP};
use windows::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath, DROPFILES, KNOWN_FOLDER_FLAG};

type Error = Box<dyn std::error::Error>;

const MAX_FILE: u64 = 20 * 1024 * 1024 * 1024;
const MAX_NAME: usize = 120;

pub struct Receiver {
    folder: PathBuf,
    current: Option<Incoming>,
}

struct Incoming {
    file: File,
    partial: PathBuf,
    name: String,
    expected: u64,
    received: u64,
    screenshot: bool,
}

impl Receiver {
    pub fn new() -> Result<Self, Error> {
        #[cfg(feature = "trial")]
        return Ok(Self::at(crate::network::identity_folder().join("desktop")));
        #[cfg(not(feature = "trial"))]
        Self::on_desktop()
    }

    #[cfg_attr(feature = "trial", allow(dead_code))]
    fn on_desktop() -> Result<Self, Error> {
        let desktop = unsafe {
            let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KNOWN_FOLDER_FLAG(0), None)?;
            let text = path.to_string();
            CoTaskMemFree(Some(path.0.cast()));
            PathBuf::from(text?)
        };
        Ok(Self::at(desktop.join(crate::language::in_french_or("Depuis le Mac", "From Mac"))))
    }

    fn at(folder: PathBuf) -> Self {
        Self { folder, current: None }
    }

    /// True when a file has just been saved
    pub fn handle(&mut self, message: &Message) -> Result<bool, Error> {
        match message.kind {
            FILE_BEGIN => {
                self.abandon();
                if message.content.len() < 9 {
                    return Err("incomplete file announcement".into());
                }
                let expected = u64::from_le_bytes(message.content[..8].try_into()?);
                if expected > MAX_FILE {
                    return Err("file too big".into());
                }
                let name = safe_name(&String::from_utf8_lossy(&message.content[9..]));
                create_dir_all(&self.folder)?;
                let partial = free_path(&self.folder, &format!("{name}.partial"));
                let file = OpenOptions::new().write(true).create_new(true).open(&partial)?;
                self.current = Some(Incoming { file, partial, name, expected, received: 0, screenshot: message.content[8] == 1 });
                Ok(false)
            }
            FILE_DATA => {
                let current = self.current.as_mut().ok_or("chunk without a file")?;
                current.received += message.content.len() as u64;
                if current.received > current.expected {
                    return Err("file bigger than announced".into());
                }
                current.file.write_all(&message.content)?;
                Ok(false)
            }
            FILE_END => {
                let current = self.current.as_ref().ok_or("end without a file")?;
                if current.received != current.expected {
                    return Err("incomplete file".into());
                }
                let Incoming { file, partial, name, screenshot, .. } = self.current.take().unwrap();
                drop(file);
                let path = free_path(&self.folder, &name);
                rename(&partial, &path)?;
                if screenshot {
                    if let Err(error) = copy_picture(&path) {
                        crate::log::write(&format!("Clipboard: {error}"));
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn abandon(&mut self) {
        if let Some(Incoming { file, partial, .. }) = self.current.take() {
            drop(file);
            let _ = remove_file(partial);
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.abandon();
    }
}

/// Keeps a plain name: no folder, hidden stream (:) or name reserved by Windows
fn safe_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '-' } else { c })
        .filter(|c| !('\u{202a}'..='\u{202e}').contains(c) && !('\u{2066}'..='\u{2069}').contains(c))
        .collect();
    let (stem, extension) = match clean.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && extension.chars().count() <= 12 => (stem, format!(".{extension}")),
        _ => (clean.as_str(), String::new()),
    };
    let stem: String = stem.chars().take(MAX_NAME).collect();
    let full = format!("{}{extension}", stem.trim());
    let full = full.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let base = full.split('.').next().unwrap_or("").trim().to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&base.as_str())
        || (base.chars().count() == 4 && (base.starts_with("COM") || base.starts_with("LPT")));
    if full.is_empty() || reserved { format!("File {full}").trim().to_string() } else { full.to_string() }
}

fn free_path(folder: &Path, name: &str) -> PathBuf {
    let path = folder.join(name);
    if !path.exists() {
        return path;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) => (stem, format!(".{extension}")),
        None => (name, String::new()),
    };
    (2..).map(|number| folder.join(format!("{stem} ({number}){extension}"))).find(|path| !path.exists()).unwrap()
}

/// Bitmap for drawing software, PNG for messaging apps, file for Explorer
fn copy_picture(path: &Path) -> Result<(), Error> {
    let png = std::fs::read(path)?;
    let bitmap = clipboard::to_bitmap(&png)?;

    let mut files = vec![0u8; size_of::<DROPFILES>()];
    let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    unsafe { std::ptr::write_unaligned(files.as_mut_ptr().cast(), header) };
    let wide = path.to_string_lossy().encode_utf16().chain([0, 0]).flat_map(u16::to_le_bytes).collect::<Vec<_>>();
    files.extend(wide);

    clipboard::replace(&[(clipboard::png_format(), &png), (CF_DIB.0 as u32, &bitmap), (CF_HDROP.0 as u32, &files)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_folder() {
        for (given, expected) in [
            ("Capture d’écran 2026-12-22 à 16.40.12.png", "Capture d’écran 2026-12-22 à 16.40.12.png"),
            ("..\\..\\Windows\\x.exe", "-..-Windows-x.exe"),
            ("../../etc/passwd", "-..-etc-passwd"),
            ("photo.png:hidden.exe", "photo.png-hidden.exe"),
            ("CON.txt", "File CON.txt"),
            ("lpt1", "File lpt1"),
            ("  .  ", "File"),
            ("end. . ", "end"),
            ("invoice\u{202e}gpj.exe", "invoicegpj.exe"),
        ] {
            assert_eq!(safe_name(given), expected, "{given}");
        }
        assert!(safe_name(&format!("{}.png", "é".repeat(500))).ends_with(".png"));
    }

    /// In a separate window station, so as not to touch the real clipboard
    #[test]
    #[ignore]
    fn screenshot_reaches_the_clipboard() {
        use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
        let path = std::env::temp_dir().join(format!("relay-capture-{}.png", std::process::id()));
        {
            let mut encoder = png::Encoder::new(File::create(&path).unwrap(), 2, 2);
            encoder.set_color(png::ColorType::Rgb);
            encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 8, 7]).unwrap();
        }
        clipboard::use_private_clipboard();
        copy_picture(&path).unwrap();
        for format in [CF_DIB.0 as u32, CF_HDROP.0 as u32, clipboard::png_format()] {
            assert!(unsafe { IsClipboardFormatAvailable(format) }.is_ok(), "{format}");
        }
        remove_file(path).unwrap();
    }

    fn begin(size: u64, name: &str) -> Message {
        let mut content = size.to_le_bytes().to_vec();
        content.push(0);
        content.extend(name.as_bytes());
        Message { kind: FILE_BEGIN, content }
    }

    #[test]
    fn files_are_saved_and_never_replaced() {
        let folder = std::env::temp_dir().join(format!("relay-trial-{}", std::process::id()));
        let mut receiver = Receiver::at(folder.clone());
        for _ in 0..2 {
            assert!(!receiver.handle(&begin(5, "note.txt")).unwrap());
            assert!(!receiver.handle(&Message { kind: FILE_DATA, content: b"hello".to_vec() }).unwrap());
            assert!(receiver.handle(&Message { kind: FILE_END, content: vec![] }).unwrap());
        }
        assert!(receiver.handle(&Message { kind: FILE_DATA, content: vec![1] }).is_err());
        receiver.handle(&begin(2, "big.bin")).unwrap();
        assert!(receiver.handle(&Message { kind: FILE_DATA, content: vec![0; 3] }).is_err());
        drop(receiver);
        let mut names: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["note (2).txt", "note.txt"]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
