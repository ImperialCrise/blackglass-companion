//! What the PC tells the Mac besides the picture: music, notifications, health, finished work.
//! In JSON, so that each side ignores what it does not know yet.
//! Nothing is even looked at before a Mac asks for it.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

/// The Mac refuses messages above 64 KB
pub const MAX_NEWS: usize = 60 * 1024;
const MAX_WAITING: usize = 6;

/// What the connected Mac wants to hear about
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum Wish {
    Music = 1,
    Notifications = 2,
    Health = 4,
    Finished = 8,
    Files = 16,
    /// Lock Windows once the Mac is gone
    Lock = 32,
}

const WISHES: [(&str, Wish); 6] = [
    ("music", Wish::Music),
    ("notifications", Wish::Notifications),
    ("health", Wish::Health),
    ("finished", Wish::Finished),
    ("files", Wish::Files),
    ("lock", Wish::Lock),
];

/// The latest value only: a new one replaces the one not sent yet
#[derive(Default)]
struct Latest {
    text: Mutex<String>,
    version: AtomicU64,
}

impl Latest {
    fn set(&self, text: String) {
        *self.text.lock().unwrap() = text;
        self.version.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub struct News {
    wishes: AtomicU8,
    music: Latest,
    health: Latest,
    files: Latest,
    events: Mutex<VecDeque<String>>,
}

/// What a connection has already sent
#[derive(Default)]
pub struct Told([u64; 3]);

impl News {
    pub fn wants(&self, wish: Wish) -> bool {
        self.wishes.load(Ordering::Acquire) & wish as u8 != 0
    }

    /// A new Mac starts from nothing: it says itself what it wants
    pub fn reset(&self) {
        self.wishes.store(0, Ordering::Release);
        self.events.lock().unwrap().clear();
        for latest in [&self.music, &self.health, &self.files] {
            latest.text.lock().unwrap().clear();
        }
    }

    pub fn set_wishes(&self, wanted: &Value) {
        let wishes = WISHES.iter().filter(|(name, _)| wanted[*name] == true).fold(0, |all, (_, wish)| all | *wish as u8);
        self.wishes.store(wishes, Ordering::Release);
    }

    pub fn music(&self, value: Value) {
        self.music.set(value.to_string());
    }

    pub fn health(&self, value: Value) {
        self.health.set(value.to_string());
    }

    pub fn files(&self, count: usize) {
        self.files.set(json!({ "kind": "files", "count": count }).to_string());
    }

    pub fn event(&self, value: Value) {
        let mut events = self.events.lock().unwrap();
        if events.len() == MAX_WAITING {
            events.pop_front();
        }
        events.push_back(value.to_string());
    }

    /// What is new for this connection
    pub fn take(&self, told: &mut Told) -> Vec<String> {
        let mut fresh = Vec::new();
        for (latest, known) in [&self.music, &self.health, &self.files].into_iter().zip(&mut told.0) {
            let version = latest.version.load(Ordering::Acquire);
            if version != *known {
                *known = version;
                fresh.push(latest.text.lock().unwrap().clone());
            }
        }
        fresh.extend(self.events.lock().unwrap().drain(..));
        fresh.retain(|text| !text.is_empty() && text.len() <= MAX_NEWS);
        fresh
    }
}

/// A picture inside a JSON message
pub fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len() * 4 / 3 + 4);
    for group in bytes.chunks(3) {
        let value = group.iter().fold(0u32, |all, byte| all << 8 | *byte as u32) << (8 * (3 - group.len()));
        for place in 0..4 {
            text.push(if place <= group.len() { LETTERS[(value >> (18 - 6 * place) & 63) as usize] as char } else { '=' });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_state_is_told_but_every_event() {
        let news = News::default();
        let mut told = Told::default();
        news.set_wishes(&json!({ "music": true, "lock": true, "other": true }));
        assert!(news.wants(Wish::Music) && news.wants(Wish::Lock) && !news.wants(Wish::Notifications));
        news.music(json!(1));
        news.music(json!(2));
        news.event(json!("a"));
        news.event(json!("b"));
        assert_eq!(news.take(&mut told), ["2", "\"a\"", "\"b\""]);
        assert!(news.take(&mut told).is_empty());
        news.event(json!("x".repeat(MAX_NEWS)));
        assert!(news.take(&mut told).is_empty(), "too big for the Mac");
        news.event(json!("late"));
        news.reset();
        assert!(news.take(&mut told).is_empty() && !news.wants(Wish::Music));
    }

    #[test]
    fn pictures_become_text() {
        for (bytes, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(bytes.as_bytes()), text);
        }
    }
}
