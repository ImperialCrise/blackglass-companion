//! What is playing on the PC, whichever the application: Windows itself keeps track of it.

use crate::news::Wish;
use crate::picture::{self, Format};
use crate::Hub;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Playback,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;

const STEP: Duration = Duration::from_millis(600);
const COVER: u32 = 160;
/// Players often give the cover a little after the title
const COVER_WAIT: Duration = Duration::from_secs(6);
/// The Mac counts the seconds itself: only a real jump is told
const JUMP: f64 = 2.0;
const SECOND: f64 = 1e7; // Windows counts in 100 ns

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Order {
    Toggle,
    Next,
    Previous,
}

impl Order {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "toggle" => Some(Self::Toggle),
            "next" => Some(Self::Next),
            "previous" => Some(Self::Previous),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct Orders(Mutex<Option<Sender<Order>>>);

impl Orders {
    pub fn give(&self, order: Order) {
        if let Some(orders) = self.0.lock().unwrap().as_ref() {
            let _ = orders.send(order);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Track {
    app: String,
    title: String,
    artist: String,
    playing: bool,
    next: bool,
    previous: bool,
    position: f64,
    duration: f64,
}

impl Track {
    fn is_same(&self, other: &Self) -> bool {
        (&self.app, &self.title, &self.artist) == (&other.app, &other.title, &other.artist)
    }

    /// Whether the Mac, which counts by itself, would now show something else
    fn needs_telling(&self, told: &Self, elapsed: f64) -> bool {
        let expected = told.position + if told.playing { elapsed } else { 0.0 };
        !self.is_same(told)
            || (self.playing, self.next, self.previous) != (told.playing, told.next, told.previous)
            || (self.duration - told.duration).abs() > 1.0
            || (self.duration > 0.0 && (self.position - expected).abs() > JUMP)
    }

    fn describe(&self, cover: Option<&String>) -> Value {
        let mut value = json!({
            "kind": "music", "app": self.app, "title": self.title, "artist": self.artist, "playing": self.playing,
            "next": self.next, "previous": self.previous, "position": self.position, "duration": self.duration,
        });
        if let Some(cover) = cover {
            value["cover"] = json!(cover);
        }
        value
    }
}

/// "Spotify.exe" or "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"
fn app_name(id: &str) -> String {
    let id = id.split('!').next_back().unwrap_or(id);
    let id = id.rsplit(['\\', '/']).next().unwrap_or(id);
    let id = id.strip_suffix(".exe").unwrap_or(id);
    let name = id.rsplit('.').next().unwrap_or(id);
    match name {
        "ZuneMusic" => "Media Player".into(),
        "308046B0AF4A39CB" => "Firefox".into(),
        _ => crate::mic::display_name(name),
    }
}

fn now() -> i64 {
    let time = unsafe { GetSystemTimeAsFileTime() };
    (time.dwHighDateTime as i64) << 32 | time.dwLowDateTime as i64
}

fn is_playing(session: &Session) -> bool {
    session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).is_ok_and(|status| status == Playback::Playing)
}

/// The one that plays; otherwise the one Windows would control with the keyboard
fn choose(manager: &Manager) -> Option<Session> {
    manager.GetSessions().ok()?.into_iter().find(is_playing).or_else(|| manager.GetCurrentSession().ok())
}

fn look(session: &Session) -> Result<(Track, bool)> {
    let about = session.TryGetMediaPropertiesAsync()?.get()?;
    let info = session.GetPlaybackInfo()?;
    let controls = info.Controls()?;
    let playing = info.PlaybackStatus()? == Playback::Playing;
    let mut track = Track {
        app: app_name(&session.SourceAppUserModelId()?.to_string()),
        title: short(about.Title()?.to_string()),
        artist: short(about.Artist().map(|artist| artist.to_string()).unwrap_or_default()),
        playing,
        next: controls.IsNextEnabled().unwrap_or(false),
        previous: controls.IsPreviousEnabled().unwrap_or(false),
        ..Default::default()
    };
    if let Ok(time) = session.GetTimelineProperties() {
        track.duration = (time.EndTime()?.Duration - time.StartTime()?.Duration) as f64 / SECOND;
        track.position = (time.Position()?.Duration - time.StartTime()?.Duration) as f64 / SECOND;
        let updated = time.LastUpdatedTime()?.UniversalTime;
        if playing && updated > 0 {
            track.position += ((now() - updated) as f64 / SECOND).clamp(0.0, 24.0 * 3600.0);
        }
        track.duration = track.duration.clamp(0.0, 1e6);
        track.position = track.position.clamp(0.0, track.duration);
    }
    Ok((track, about.Thumbnail().is_ok()))
}

fn short(text: String) -> String {
    text.chars().filter(|letter| !letter.is_control()).take(120).collect::<String>().trim().to_string()
}

fn cover(session: &Session) -> Option<String> {
    let thumbnail = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?.Thumbnail().ok()?;
    picture::small(&thumbnail, COVER, Format::Jpeg)
}

fn follow(hub: &Hub, orders: &Receiver<Order>) -> Result<()> {
    let manager = Manager::RequestAsync()?.get()?;
    let mut told: Option<(Track, Instant)> = None;
    let mut picture: Option<String> = None;
    let mut since = Instant::now();
    let mut session_seen = 0;
    loop {
        let order = orders.recv_timeout(STEP).ok();
        if hub.connected.load(Ordering::Acquire) == 0 || !hub.news.wants(Wish::Music) {
            told = None;
            continue;
        }
        let connection = hub.session.load(Ordering::Acquire);
        if connection != session_seen {
            session_seen = connection;
            told = None;
        }
        let session = choose(&manager);
        if let (Some(session), Some(order)) = (&session, order) {
            let _ = match order {
                Order::Toggle => session.TryTogglePlayPauseAsync(),
                Order::Next => session.TrySkipNextAsync(),
                Order::Previous => session.TrySkipPreviousAsync(),
            }
            .and_then(|answer| answer.get());
            std::thread::sleep(Duration::from_millis(120));
        }

        let found = session.as_ref().and_then(|session| look(session).ok()).filter(|(track, ..)| !track.title.is_empty());
        let (Some(session), Some((track, has_cover))) = (session, found) else {
            if told.take().is_some() {
                hub.news.music(json!({ "kind": "music" }));
            }
            continue;
        };
        let same = told.as_ref().is_some_and(|(last, _)| last.is_same(&track));
        if !same {
            since = Instant::now();
            picture = None;
        }
        let mut changed = told.as_ref().is_none_or(|(last, when)| track.needs_telling(last, when.elapsed().as_secs_f64()));
        if picture.is_none() && has_cover && since.elapsed() < COVER_WAIT {
            picture = cover(&session);
            changed |= picture.is_some();
        }
        if changed {
            hub.news.music(track.describe(picture.as_ref()));
            told = Some((track, Instant::now()));
        }
    }
}

pub fn start(hub: Arc<Hub>) {
    let (sender, orders) = channel();
    *hub.orders.0.lock().unwrap() = Some(sender);
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut last = String::new();
        loop {
            if let Err(error) = follow(&hub, &orders) {
                let text = error.to_string();
                if text != last {
                    crate::log::write(&format!("Music: {text}"));
                    last = text;
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_mac_cannot_guess_is_told() {
        let told = Track { title: "A".into(), playing: true, position: 10.0, duration: 200.0, ..Default::default() };
        let at = |position| Track { position, ..told.clone() };
        assert!(!at(15.2).needs_telling(&told, 5.0));
        assert!(at(60.0).needs_telling(&told, 5.0), "moved by hand");
        assert!(Track { playing: false, ..at(15.0) }.needs_telling(&told, 5.0));
        assert!(Track { title: "B".into(), ..at(15.0) }.needs_telling(&told, 5.0));
        let paused = Track { playing: false, ..told.clone() };
        assert!(!paused.needs_telling(&paused, 500.0));
    }

    #[test]
    fn applications_have_readable_names() {
        for (id, name) in [("Spotify.exe", "Spotify"), ("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic", "Media Player"), ("chrome", "Chrome")] {
            assert_eq!(app_name(id), name, "{id}");
        }
    }

    /// Says whether Windows gives access, never what is playing: cargo test music_is_reachable -- --ignored --nocapture
    #[test]
    #[ignore]
    fn music_is_reachable() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).unwrap() };
        let manager = Manager::RequestAsync().unwrap().get().unwrap();
        println!("{} players", manager.GetSessions().unwrap().Size().unwrap());
        if let Some(session) = choose(&manager) {
            let (track, has_cover) = look(&session).unwrap();
            println!("{}: playing {}, {:.0} s, cover {has_cover} ({} bytes)", track.app, track.playing, track.duration, cover(&session).unwrap_or_default().len());
        }
    }
}
