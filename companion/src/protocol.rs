//! Messages: one type byte, the size on four bytes (little-endian), then the content.

pub const PORT: u16 = if cfg!(feature = "trial") { 48120 } else { 48020 };
pub const VERSION: u8 = 1;

/// Content: version, then the connection's role
pub const HELLO: u8 = 0x01;
pub const ROLE_LIVE: u8 = 0;
pub const ROLE_FILES: u8 = 1;
/// Separate, so that the camera never delays the mouse
pub const ROLE_MOUSE: u8 = 2;
/// Separate too: a big image delays nothing else
pub const ROLE_CLIPBOARD: u8 = 3;

/// Files dropped on the PC for the Mac
pub const ROLE_OUTBOX: u8 = 4;

// Mac to PC, live
pub const SOUND: u8 = 0x02;
pub const VIDEO: u8 = 0x03;
/// 1: the Mac draws the cursor itself
pub const CURSOR_MODE: u8 = 0x05;

/// 1: the Mac wants a USB mouse plugged into the PC. Without this message, nothing is plugged in.
pub const USB_MOUSE_WANTED: u8 = 0x0a;

// Mac to PC, mouse
/// Buttons, then X, Y, wheel and horizontal scroll (i16, wheel in 1/120 notches)
pub const MOUSE: u8 = 0x09;

// Mac to PC, files
/// Size (u64), 1 for a screenshot, then the name in UTF-8
pub const FILE_BEGIN: u8 = 0x06;
pub const FILE_DATA: u8 = 0x07;
pub const FILE_END: u8 = 0x08;

// Clipboard, both ways
/// 0 for text, 1 for a PNG image, then the size (u32)
pub const CLIP_BEGIN: u8 = 0x0b;
pub const CLIP_DATA: u8 = 0x0c;

/// JSON, live: {"wishes": {"music": true, ...}}, {"music": "toggle"}, {"goodbye": true}
pub const ASK: u8 = 0x0d;

// PC to Mac
pub const WANTED: u8 = 0x81;
pub const KEYFRAME: u8 = 0x82;
pub const CURSOR: u8 = 0x83;
/// 1: file saved successfully
pub const FILE_RESULT: u8 = 0x84;
/// 1: a USB mouse is plugged into the PC for the Mac
pub const USB_MOUSE: u8 = 0x85;
/// What this relay can do and what is happening on screen
pub const PC_STATE: u8 = 0x86;
pub const HAS_CLIPBOARD: u8 = 1;
pub const IN_GAME: u8 = 2;
/// Something useful is at the top middle of the screen, where the Mac has its notch
pub const MAKE_ROOM: u8 = 4;

/// Name of the application listening to the microphone, in UTF-8, sent before WANTED
pub const MIC_APP: u8 = 0x87;

/// JSON, only what the Mac asked for: see news.rs
pub const NEWS: u8 = 0x88;

pub const WANTS_MIC: u8 = 1;
pub const WANTS_CAMERA: u8 = 2;
const HEADER: usize = 5;
const MAX_CONTENT: usize = 2 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub struct Message {
    pub kind: u8,
    pub content: Vec<u8>,
}

#[derive(Default)]
pub struct Parser {
    pending: Vec<u8>,
}

impl Parser {
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// Error if the other side announces an absurd size
    pub fn next(&mut self) -> Result<Option<Message>, String> {
        if self.pending.len() < HEADER {
            return Ok(None);
        }
        let size = u32::from_le_bytes(self.pending[1..HEADER].try_into().unwrap()) as usize;
        if size > MAX_CONTENT {
            return Err(format!("message too large: {size}"));
        }
        if self.pending.len() < HEADER + size {
            return Ok(None);
        }
        let kind = self.pending[0];
        let content = self.pending[HEADER..HEADER + size].to_vec();
        self.pending.drain(..HEADER + size);
        Ok(Some(Message { kind, content }))
    }
}

pub fn encode(kind: u8, content: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend_from_slice(&(content.len() as u32).to_le_bytes());
    bytes.extend_from_slice(content);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_any_split() {
        let mut stream = encode(SOUND, &[1, 2, 3]);
        stream.extend(encode(FILE_END, &[]));
        for cut in 0..stream.len() {
            let mut parser = Parser::default();
            let mut found = Vec::new();
            for part in [&stream[..cut], &stream[cut..]] {
                parser.push(part);
                while let Some(message) = parser.next().unwrap() {
                    found.push(message);
                }
            }
            assert_eq!(found.len(), 2);
            assert_eq!(found[0], Message { kind: SOUND, content: vec![1, 2, 3] });
            assert_eq!(found[1], Message { kind: FILE_END, content: vec![] });
        }
    }

    #[test]
    fn absurd_size_is_refused() {
        let mut parser = Parser::default();
        parser.push(&[VIDEO, 0xff, 0xff, 0xff, 0xff]);
        assert!(parser.next().is_err());
    }
}
