//! Clipboard shared with the Mac: text and images, both ways.
//! What a password manager marks as secret never leaves the PC.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};

type Error = Box<dyn std::error::Error>;

pub const MAX_CLIP: usize = 20 * 1024 * 1024;
/// A Windows bitmap is not compressed: it can be far bigger than the PNG sent
const MAX_BITMAP: usize = 256 * 1024 * 1024;
const TEXT: u8 = 0;
const PICTURE: u8 = 1;
const PNG_START: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Number of the content the relay put there itself: not to be sent back to the Mac
static OURS: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Debug, PartialEq)]
pub enum Clip {
    Text(String),
    /// In PNG format
    Picture(Vec<u8>),
}

impl Clip {
    pub fn from_bytes(kind: u8, bytes: Vec<u8>) -> Result<Self, Error> {
        match kind {
            TEXT => Ok(Clip::Text(String::from_utf8(bytes)?)),
            PICTURE if bytes.starts_with(PNG_START) => Ok(Clip::Picture(bytes)),
            _ => Err("unknown clipboard content".into()),
        }
    }

    pub fn into_bytes(self) -> (u8, Vec<u8>) {
        match self {
            Clip::Text(text) => (TEXT, text.into_bytes()),
            Clip::Picture(png) => (PICTURE, png),
        }
    }
}

/// Changes on each copy, without having to open the clipboard
pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn is_ours(sequence: u32) -> bool {
    OURS.load(Ordering::Acquire) == sequence
}

struct Opened;
impl Opened {
    fn new() -> Result<Self, Error> {
        // Another application may hold it for a short moment
        for _ in 0..20 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe { OpenClipboard(None)? };
        Ok(Self)
    }
}
impl Drop for Opened {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Replaces the whole content, and remembers it was us
pub fn replace(formats: &[(u32, &[u8])]) -> Result<(), Error> {
    let result = {
        let _opened = Opened::new()?;
        unsafe { EmptyClipboard()? };
        formats.iter().try_for_each(|(format, bytes)| put(*format, bytes))
    };
    OURS.store(sequence(), Ordering::Release);
    result
}

fn put(format: u32, bytes: &[u8]) -> Result<(), Error> {
    unsafe {
        let memory: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let target = GlobalLock(memory);
        if target.is_null() {
            return Err("clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast(), bytes.len());
        let _ = GlobalUnlock(memory);
        // Windows takes ownership of this memory
        SetClipboardData(format, Some(HANDLE(memory.0)))?;
    }
    Ok(())
}

fn get(format: u32, limit: usize) -> Option<Vec<u8>> {
    unsafe {
        let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
        let size = GlobalSize(memory);
        if size > limit {
            return None;
        }
        let source = GlobalLock(memory) as *const u8;
        if source.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(source, size).to_vec();
        let _ = GlobalUnlock(memory);
        Some(bytes)
    }
}

fn has(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

pub fn png_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

fn is_secret() -> bool {
    let named = |name: PCWSTR| unsafe { RegisterClipboardFormatW(name) };
    has(named(w!("ExcludeClipboardContentFromMonitorProcessing")))
        || [w!("CanIncludeInClipboardHistory"), w!("CanUploadToCloudClipboard")]
            .into_iter()
            .any(|name| has(named(name)) && get(named(name), 64).is_some_and(|value| value.iter().take(4).all(|byte| *byte == 0)))
}

/// None if there is nothing to share
pub fn read() -> Result<Option<Clip>, Error> {
    let bitmap = {
        let _opened = Opened::new()?;
        if is_secret() || has(CF_HDROP.0 as u32) {
            return Ok(None);
        }
        // A spreadsheet offers both the text and its picture: the text is more useful
        if has(CF_UNICODETEXT.0 as u32) {
            let Some(bytes) = get(CF_UNICODETEXT.0 as u32, MAX_CLIP) else { return Ok(None) };
            let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).take_while(|unit| *unit != 0).collect();
            let text = String::from_utf16_lossy(&units).replace("\r\n", "\n");
            return Ok((!text.is_empty() && text.len() <= MAX_CLIP).then_some(Clip::Text(text)));
        }
        if let Some(png) = has(png_format()).then(|| get(png_format(), MAX_CLIP)).flatten().filter(|png| png.starts_with(PNG_START)) {
            return Ok(Some(Clip::Picture(png)));
        }
        if !has(CF_DIB.0 as u32) {
            return Ok(None);
        }
        get(CF_DIB.0 as u32, MAX_BITMAP)
    };
    // Compressed once the clipboard is back in other applications' hands
    Ok(bitmap.and_then(|bitmap| from_bitmap(&bitmap)).filter(|png| png.len() <= MAX_CLIP).map(Clip::Picture))
}

pub fn write(clip: &Clip) -> Result<(), Error> {
    // Already there: don't replace formatted text with the same text without its formatting
    if read().is_ok_and(|current| current.as_ref() == Some(clip)) {
        return Ok(());
    }
    match clip {
        Clip::Text(text) => replace(&[(CF_UNICODETEXT.0 as u32, &wide_text(text))]),
        Clip::Picture(png) => replace(&[(png_format(), png), (CF_DIB.0 as u32, &to_bitmap(png)?)]),
    }
}

/// Marked so that neither the Mac nor the clipboard history keeps it
pub fn write_secret(text: &str) -> Result<(), Error> {
    let private = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    replace(&[(CF_UNICODETEXT.0 as u32, &wide_text(text)), (private, &[1])])
}

fn wide_text(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// PNG to 32-bit Windows bitmap, bottom up
pub fn to_bitmap(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let size = reader.output_buffer_size().filter(|size| *size <= MAX_BITMAP).ok_or("image too large")?;
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels)?;
    let (width, height) = (info.width as usize, info.height as usize);
    let channels = info.color_type.samples();

    let mut bitmap = Vec::with_capacity(40 + width * height * 4);
    bitmap.extend(40u32.to_le_bytes());
    bitmap.extend((width as i32).to_le_bytes());
    bitmap.extend((height as i32).to_le_bytes());
    bitmap.extend(1u16.to_le_bytes());
    bitmap.extend(32u16.to_le_bytes());
    bitmap.extend([0u8; 24]);
    for row in pixels[..info.buffer_size()].chunks_exact(info.line_size).rev() {
        for pixel in row[..width * channels].chunks_exact(channels) {
            let [red, green, blue] = if channels >= 3 { [pixel[0], pixel[1], pixel[2]] } else { [pixel[0]; 3] };
            bitmap.extend([blue, green, red, 255]);
        }
    }
    Ok(bitmap)
}

/// 24 or 32-bit Windows bitmap to PNG. Others are too rare to bother with.
fn from_bitmap(bitmap: &[u8]) -> Option<Vec<u8>> {
    let number = |at: usize| Some(u32::from_le_bytes(bitmap.get(at..at + 4)?.try_into().ok()?));
    let header = number(0)? as usize;
    let (width, height) = (number(4)? as i32, number(8)? as i32);
    let bits = number(12)? >> 16;
    let compression = number(16)?;
    // 3: three color masks follow a short header. Only the usual order is accepted.
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let usual = compression == 0 || compression == 3 && number(40)? == 0xff0000 && number(44)? == 0xff00 && number(48)? == 0xff;
    if header < 40 || width <= 0 || height == 0 || !matches!(bits, 24 | 32) || !usual {
        return None;
    }
    let (columns, rows, size) = (width as usize, height.unsigned_abs() as usize, bits as usize / 8);
    let line = (columns.checked_mul(size)? + 3) & !3;
    let start = header.checked_add(masks)?;
    let pixels = bitmap.get(start..start.checked_add(line.checked_mul(rows)?)?)?;

    let mut colors = Vec::with_capacity(columns * rows * 3);
    for row in 0..rows {
        let row = if height > 0 { rows - 1 - row } else { row };
        for pixel in pixels[row * line..][..columns * size].chunks_exact(size) {
            colors.extend([pixel[2], pixel[1], pixel[0]]);
        }
    }
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, columns as u32, rows as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header().ok()?.write_image_data(&colors).ok()?;
    Some(data)
}

/// Trials: "echo" copies content back as a Windows application would
#[cfg(feature = "trial")]
pub fn echo(clip: &Clip) {
    let Clip::Text(text) = clip else { return };
    if let Some(answer) = text.strip_prefix("echo ") {
        let _ = replace(&[(CF_UNICODETEXT.0 as u32, &wide_text(answer))]);
    } else if text == "image" {
        let mut bitmap = Vec::new();
        for value in [40u32, 2, 2, 1 | 24 << 16, 0, 0, 0, 0, 0, 0] {
            bitmap.extend(value.to_le_bytes());
        }
        bitmap.extend([255, 0, 0, 7, 8, 9, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0]);
        let _ = replace(&[(CF_DIB.0 as u32, &bitmap)]);
    } else if text == "secret" {
        let mark = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
        let _ = replace(&[(CF_UNICODETEXT.0 as u32, &wide_text("password")), (mark, &[0; 4])]);
    } else {
        return;
    }
    OURS.store(0, Ordering::Release);
}

/// A separate clipboard, so that trials never touch the real one
#[cfg(any(test, feature = "trial"))]
pub fn use_private_clipboard() {
    use windows::Win32::System::StationsAndDesktops::*;
    unsafe {
        let station = CreateWindowStationW(None, 0, 0x37f, None).unwrap();
        SetProcessWindowStation(station).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> Vec<u8> {
        let mut data = Vec::new();
        let mut encoder = png::Encoder::new(&mut data, 2, 2);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 8, 7]).unwrap();
        data
    }

    #[test]
    fn pictures_survive_the_round_trip() {
        let bitmap = to_bitmap(&picture()).unwrap();
        // Bottom row first, in blue-green-red
        assert_eq!(&bitmap[40..56], &[255, 0, 0, 255, 7, 8, 9, 255, 0, 0, 255, 255, 0, 255, 0, 255]);
        assert_eq!(to_bitmap(&from_bitmap(&bitmap).unwrap()).unwrap(), bitmap);
    }

    #[test]
    fn broken_pictures_are_refused() {
        let bitmap = to_bitmap(&picture()).unwrap();
        for size in 0..bitmap.len() {
            assert!(from_bitmap(&bitmap[..size]).is_none(), "{size}");
        }
        let mut huge = bitmap.clone();
        huge[4..12].copy_from_slice(&[0xff, 0xff, 0xff, 0x7f, 0xff, 0xff, 0xff, 0x7f]);
        assert!(from_bitmap(&huge).is_none());
        assert!(Clip::from_bytes(PICTURE, b"MZ".to_vec()).is_err());
        assert!(Clip::from_bytes(TEXT, vec![0xff, 0xfe]).is_err());
    }

    /// Changes the window station of the whole program: run it alone
    #[test]
    #[ignore]
    fn clipboard_is_shared_without_echo_or_secrets() {
        use_private_clipboard();
        let text = Clip::Text("Été\n2 lignes 👍".into());
        write(&text).unwrap();
        assert!(is_ours(sequence()));
        assert_eq!(read().unwrap(), Some(text.clone()));
        let before = sequence();
        write(&text).unwrap();
        assert_eq!(sequence(), before, "same content: nothing must change");

        let png = Clip::Picture(picture());
        write(&png).unwrap();
        assert_eq!(read().unwrap(), Some(png));

        let mark = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
        replace(&[(CF_UNICODETEXT.0 as u32, &wide_text("password")), (mark, &[0; 4])]).unwrap();
        assert_eq!(read().unwrap(), None);
    }
}
