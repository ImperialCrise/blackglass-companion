//! "It's done": a download, a game being installed, or a program that worked hard for a while.
//! Only file names, loads and program names are looked at.

use crate::graphics::Graphics;
use crate::news::Wish;
use crate::{log, Hub};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

const STEP: Duration = Duration::from_secs(3);
/// Shorter, one was still looking at it
const WORTH_TELLING: Duration = Duration::from_secs(10);

const UNFINISHED: [&str; 5] = ["crdownload", "part", "partial", "opdownload", "download"];

/// The folder where browsers write, looked at from time to time
#[derive(Default)]
struct Downloads {
    started: HashMap<String, Instant>,
    complete: HashMap<String, u64>,
}

impl Downloads {
    /// Names of what has just been completed
    fn step(&mut self, now: Instant, files: &[(String, u64)]) -> Vec<String> {
        let unfinished = |name: &str| name.rsplit_once('.').is_some_and(|(_, end)| UNFINISHED.contains(&end.to_lowercase().as_str()));
        let (partial, complete): (Vec<_>, Vec<_>) = files.iter().cloned().partition(|(name, _)| unfinished(name));
        let mut long = false;
        self.started.retain(|name, started| {
            let there = partial.iter().any(|(other, _)| other == name);
            long |= !there && now.duration_since(*started) >= WORTH_TELLING;
            there
        });
        for (name, _) in partial {
            self.started.entry(name).or_insert(now);
        }
        // Firefox first creates an empty file under the final name
        let fresh = complete.iter().filter(|(name, size)| *size > 0 && self.complete.get(name).is_none_or(|before| *before == 0));
        let done = if long { fresh.map(|(name, _)| name.clone()).collect() } else { Vec::new() };
        self.complete = complete.into_iter().collect();
        done
    }
}

fn list(folder: &Path) -> Vec<(String, u64)> {
    std::fs::read_dir(folder).map_or(Vec::new(), |entries| {
        entries.flatten().filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.metadata().ok().filter(|about| about.is_file())?.len()))).collect()
    })
}

fn downloads_folder() -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        text.ok().map(PathBuf::from)
    }
}

/// Value of `"key"  "value"` in the text files of Steam
fn steam_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = String> + 'a {
    text.lines().filter_map(move |line| {
        let mut parts = line.split('"').skip(1).step_by(2);
        (parts.next()?.eq_ignore_ascii_case(key)).then(|| parts.next().map(|value| value.replace(r"\\", r"\"))).flatten()
    })
}

fn steam_folders() -> Vec<PathBuf> {
    let mut text = [0u16; 512];
    let mut size = size_of_val(&text) as u32;
    let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Valve\Steam"), w!("SteamPath"), RRF_RT_REG_SZ, None, Some(text.as_mut_ptr().cast()), Some(&mut size)) };
    if read.is_err() {
        return Vec::new();
    }
    let end = text.iter().position(|unit| *unit == 0).unwrap_or(0);
    let steam = PathBuf::from(String::from_utf16_lossy(&text[..end]));
    let libraries = std::fs::read_to_string(steam.join(r"steamapps\libraryfolders.vdf")).unwrap_or_default();
    steam_values(&libraries, "path").map(|path| PathBuf::from(path).join("steamapps")).collect()
}

const STEAM_READY: u32 = 4;
/// Game not complete yet: being downloaded, or waiting to be
#[derive(Default)]
struct Steam(HashMap<PathBuf, Instant>);

impl Steam {
    fn step(&mut self, now: Instant, games: &[(PathBuf, String)]) -> Vec<String> {
        let mut done = Vec::new();
        for (file, text) in games {
            let state = steam_values(text, "StateFlags").next().and_then(|flags| flags.parse::<u32>().ok()).unwrap_or(STEAM_READY);
            if state != STEAM_READY {
                self.0.entry(file.clone()).or_insert(now);
            } else if self.0.remove(file).is_some_and(|started| now.duration_since(started) >= WORTH_TELLING) {
                done.extend(steam_values(text, "name").next());
            }
        }
        done
    }
}

fn steam_games(folders: &[PathBuf]) -> Vec<(PathBuf, String)> {
    folders.iter().filter_map(|folder| std::fs::read_dir(folder).ok()).flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|end| end == "acf"))
        .filter_map(|path| std::fs::read_to_string(&path).ok().map(|text| (path, text))).collect()
}

/// Shares of the whole processor or card that mean real work
const BUSY_PROCESSOR: f64 = 20.0;
const BUSY_CARD: u32 = 40;
const LONG_WORK: Duration = Duration::from_secs(120);
const REST: Duration = Duration::from_secs(15);

/// They work hard too, but nobody waits for them to finish
const NEVER: [&str; 30] = [
    "sunshine", "dwm", "system", "idle", "csrss", "explorer", "svchost", "searchindexer", "msmpeng", "tiworker", "trustedinstaller", "audiodg",
    "chrome", "msedge", "msedgewebview2", "firefox", "brave", "opera", "vivaldi", "arc", "discord", "spotify", "steam", "steamwebhelper", "vlc", "obs64",
    "blackglasscompanion", "nvcontainer", "memcompression", "vmmemwsl",
];

struct Work {
    name: String,
    since: Instant,
    last: Instant,
}

#[derive(Default)]
struct Works(HashMap<u32, Work>);

impl Works {
    /// `busy`: programs working hard right now
    fn step(&mut self, now: Instant, busy: Vec<(u32, String)>) -> Vec<String> {
        for (id, name) in busy {
            self.0.entry(id).and_modify(|work| work.last = now).or_insert(Work { name, since: now, last: now });
        }
        let mut done = Vec::new();
        self.0.retain(|_, work| {
            let resting = now.duration_since(work.last) >= REST;
            if resting && work.last.duration_since(work.since) >= LONG_WORK {
                done.push(work.name.clone());
            }
            !resting
        });
        done
    }
}

struct Loads {
    before: HashMap<u32, u64>,
    when: Instant,
    cores: f64,
    card: Option<Graphics>,
    card_since: u64,
    games: HashSet<u32>,
}

impl Loads {
    fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |count| count.get()) as f64;
        Self { before: HashMap::new(), when: Instant::now(), cores, card: Graphics::open(), card_since: 0, games: HashSet::new() }
    }

    fn busy(&mut self, playing: bool) -> Vec<(u32, String)> {
        if playing {
            let mut id = 0;
            unsafe { GetWindowThreadProcessId(front(), Some(&mut id)) };
            self.games.insert(id);
        }
        let ticks = self.when.elapsed().as_secs_f64() * 1e7 * self.cores;
        self.when = Instant::now();
        let card: HashMap<u32, u32> = self.card.as_ref().map(|card| card.programs(&mut self.card_since)).unwrap_or_default().into_iter().collect();
        let mut now = HashMap::new();
        let mut busy = Vec::new();
        for (id, name) in programs() {
            if NEVER.contains(&name.as_str()) || self.games.contains(&id) {
                continue;
            }
            let Some(spent) = time_spent(id) else { continue };
            now.insert(id, spent);
            let share = self.before.get(&id).map_or(0.0, |before| spent.saturating_sub(*before) as f64 * 100.0 / ticks);
            if (share >= BUSY_PROCESSOR || card.get(&id).is_some_and(|percent| *percent >= BUSY_CARD)) && !is_game(id, &name) {
                busy.push((id, crate::mic::display_name(&name)));
            }
        }
        self.games.retain(|id| *id != 0 && time_spent(*id).is_some());
        self.before = now;
        busy
    }
}

fn front() -> HWND {
    unsafe { GetForegroundWindow() }
}

fn programs() -> Vec<(u32, String)> {
    let mut found = Vec::new();
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return found };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(list, &mut entry).is_ok();
        while more {
            let end = entry.szExeFile.iter().position(|unit| *unit == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
            found.push((entry.th32ProcessID, name.trim_end_matches(".exe").to_string()));
            more = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
    }
    found
}

/// Processor time used since the program started, in 100 ns. None for what belongs to Windows.
fn time_spent(id: u32) -> Option<u64> {
    unsafe {
        let program = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let [mut created, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
        let read = GetProcessTimes(program, &mut created, &mut ended, &mut kernel, &mut user);
        let _ = CloseHandle(program);
        let ticks = |time: FILETIME| (time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64;
        read.ok().filter(|_| ticks(ended) == 0).map(|_| ticks(kernel) + ticks(user))
    }
}

/// Leaving a game is not a job that ends
fn is_game(id: u32, name: &str) -> bool {
    let mut text = [0u16; 512];
    let mut length = text.len() as u32;
    let path = unsafe {
        let Ok(program) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) else { return false };
        let read = QueryFullProcessImageNameW(program, PROCESS_NAME_WIN32, PWSTR(text.as_mut_ptr()), &mut length);
        let _ = CloseHandle(program);
        if read.is_err() { return false }
        String::from_utf16_lossy(&text[..length as usize]).to_lowercase()
    };
    is_game_path(&path, name)
}

fn is_game_path(path: &str, name: &str) -> bool {
    // Sold on Steam, but made for working
    let tool = ["blender", "aseprite", "resolve", "substance", "wallpaper"].iter().any(|tool| name.contains(tool));
    !tool && [r"\steamapps\common\", r"\games\", r"\epic games\", r"\riot games\", r"\xboxgames\", r"\ubisoft\", r"\ea games\", r"\roblox\"].iter().any(|place| path.contains(place))
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let folder = downloads_folder();
        let (mut downloads, mut steam, mut works) = (Downloads::default(), Steam::default(), Works::default());
        let mut loads = Loads::new();
        let mut folders = steam_folders();
        let mut round = 0u32;
        loop {
            std::thread::sleep(STEP);
            // Followed all the time: what started before the Mac came may end while it is there
            let now = Instant::now();
            let mut news: Vec<(&str, String)> = Vec::new();
            if let Some(folder) = &folder {
                news.extend(downloads.step(now, &list(folder)).into_iter().map(|name| ("download", name)));
            }
            if round % 2 == 0 {
                news.extend(steam.step(now, &steam_games(&folders)).into_iter().map(|name| ("game", name)));
            }
            news.extend(works.step(now, loads.busy(hub.playing.load(Ordering::Acquire))).into_iter().map(|name| ("work", name)));
            round = round.wrapping_add(1);
            if round % 200 == 0 {
                folders = steam_folders(); // a disk may have been added
            }
            if hub.connected.load(Ordering::Acquire) > 0 && hub.news.wants(Wish::Finished) {
                for (what, name) in news {
                    log::write(&format!("Finished: {what}"));
                    hub.news.event(json!({ "kind": "finished", "what": what, "name": name.chars().take(80).collect::<String>() }));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(names: &[(&str, u64)]) -> Vec<(String, u64)> {
        names.iter().map(|(name, size)| (name.to_string(), *size)).collect()
    }

    #[test]
    fn a_finished_download_is_told_once() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut chrome = Downloads::default();
        assert!(chrome.step(at(0), &files(&[("old.zip", 5)])).is_empty());
        assert!(chrome.step(at(3), &files(&[("old.zip", 5), ("Unconfirmed 1.crdownload", 9)])).is_empty());
        assert_eq!(chrome.step(at(30), &files(&[("old.zip", 5), ("film.mkv", 90)])), ["film.mkv"]);
        assert!(chrome.step(at(33), &files(&[("old.zip", 5), ("film.mkv", 90)])).is_empty());

        let mut firefox = Downloads::default();
        firefox.step(at(0), &files(&[("a.iso", 0), ("x.a.iso.part", 9)]));
        assert_eq!(firefox.step(at(60), &files(&[("a.iso", 99)])), ["a.iso"]);

        let mut cancelled = Downloads::default();
        cancelled.step(at(0), &files(&[("b.crdownload", 9)]));
        assert!(cancelled.step(at(60), &files(&[])).is_empty());
        cancelled.step(at(60), &files(&[("c.crdownload", 9)]));
        assert!(cancelled.step(at(63), &files(&[("c.txt", 9)])).is_empty(), "too quick to be told");
    }

    #[test]
    fn a_steam_game_is_told_when_complete() {
        let start = Instant::now();
        let game = |flags: u32| vec![(PathBuf::from("appmanifest_1.acf"), format!("\"AppState\"\n{{\n\t\"name\"\t\t\"My Game\"\n\t\"StateFlags\"\t\t\"{flags}\"\n}}"))];
        let mut steam = Steam::default();
        assert!(steam.step(start, &game(4)).is_empty());
        assert!(steam.step(start, &game(1026)).is_empty());
        assert_eq!(steam.step(start + Duration::from_secs(60), &game(4)), ["My Game"]);
        assert_eq!(steam_values("\t\"path\"\t\t\"D:\\\\Steam\"", "path").next().unwrap(), r"D:\Steam");
    }

    #[test]
    fn only_long_work_that_really_stops_is_told() {
        let start = Instant::now();
        let mut works = Works::default();
        let mut told = Vec::new();
        for second in (0..400).step_by(3) {
            let busy = second < 200 && !(90..100).contains(&second);
            told.extend(works.step(start + Duration::from_secs(second), if busy { vec![(7, "Blender".into())] } else { vec![] }).into_iter().map(|name| (second, name)));
        }
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].0 > 210 && told[0].0 < 225);
        let mut short = Works::default();
        short.step(start, vec![(7, "Zip".into())]);
        short.step(start + Duration::from_secs(60), vec![(7, "Zip".into())]);
        assert!(short.step(start + Duration::from_secs(90), vec![]).is_empty());
    }

    #[test]
    fn games_are_not_work() {
        assert!(is_game_path(r"d:\steam\steamapps\common\hades\hades.exe", "hades"));
        assert!(!is_game_path(r"d:\steam\steamapps\common\blender\blender.exe", "blender"));
        assert!(!is_game_path(r"c:\program files\blender foundation\blender.exe", "blender"));
    }

    /// cargo test what_works_now -- --ignored --nocapture
    #[test]
    #[ignore]
    fn what_works_now() {
        println!("{} Steam folders, {} games", steam_folders().len(), steam_games(&steam_folders()).len());
        let mut loads = Loads::new();
        for _ in 0..3 {
            println!("{:?}, card {:?}", loads.busy(false), loads.card.as_ref().map(|card| card.programs(&mut 0).len()));
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}
