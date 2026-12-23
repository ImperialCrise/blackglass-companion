//! Files for the Mac: whatever is dropped in "To Mac" on the desktop goes there, then waits in "Sent".
//! Nothing is ever deleted. "Send to > Mac" in Explorer copies into the same folder.

#[cfg(not(feature = "trial"))]
use crate::files::desktop;
use crate::files::free_path;
use crate::language::in_french_or;
use crate::news::Wish;
use crate::{log, Hub};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::{create_dir_all, rename, File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use windows::core::{Interface, HSTRING};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_SHARE_READ};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

type Error = Box<dyn std::error::Error>;

const STEP: Duration = Duration::from_millis(800);
/// The Mac may have missed it, or lost the link in the middle
const REMIND: Duration = Duration::from_secs(5);
const UNFINISHED: [&str; 6] = ["partial", "part", "crdownload", "opdownload", "tmp", "download"];

type Stamp = (u64, Option<SystemTime>);

#[derive(Default)]
pub struct Outbox {
    ready: Mutex<Vec<PathBuf>>,
    /// Not tried again as long as they do not change
    refused: Mutex<HashMap<PathBuf, Stamp>>,
}

impl Outbox {
    pub fn next(&self) -> Option<PathBuf> {
        self.ready.lock().unwrap().first().cloned()
    }

    fn forget(&self, path: &Path) {
        self.ready.lock().unwrap().retain(|other| other != path);
    }

    /// The Mac has it: put away, never deleted
    pub fn sent(&self, path: &Path) -> Result<(), Error> {
        self.forget(path);
        let folder = path.parent().ok_or("no folder")?.join(in_french_or("Envoyés", "Sent"));
        create_dir_all(&folder)?;
        let name = path.file_name().and_then(|name| name.to_str()).ok_or("no name")?;
        let result = rename(path, free_path(&folder, name));
        if result.is_err() {
            self.refuse(path); // still there: sending it again and again would be worse
        }
        Ok(result?)
    }

    pub fn refuse(&self, path: &Path) {
        self.forget(path);
        if let Some(stamp) = stamp(path) {
            self.refused.lock().unwrap().insert(path.into(), stamp);
        }
    }
}

fn stamp(path: &Path) -> Option<Stamp> {
    let about = path.metadata().ok()?;
    Some((about.len(), about.modified().ok()))
}

/// Refused while another program is still writing it
pub fn open(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(path)
}

#[derive(Default)]
struct Look {
    files: HashMap<PathBuf, Stamp>,
    folders: HashSet<PathBuf>,
}

fn look(folder: &Path) -> Look {
    let mut found = Look::default();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let (Ok(about), path) = (entry.metadata(), entry.path()) else { continue };
        let hidden = about.file_attributes() & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0;
        let unfinished = path.extension().is_some_and(|end| UNFINISHED.contains(&end.to_string_lossy().to_lowercase().as_str()));
        if about.is_dir() && !hidden {
            found.folders.insert(path);
        } else if about.is_file() && !hidden && !unfinished {
            found.files.insert(path, (about.len(), about.modified().ok()));
        }
    }
    found
}

fn folder() -> Result<PathBuf, Error> {
    #[cfg(feature = "trial")]
    return Ok(crate::network::identity_folder().join("to-mac"));
    #[cfg(not(feature = "trial"))]
    Ok(desktop()?.join(in_french_or("Vers le Mac", "To Mac")))
}

fn prepare(folder: &Path) -> Result<(), Error> {
    create_dir_all(folder)?;
    if cfg!(feature = "trial") {
        return Ok(());
    }
    let shortcut = PathBuf::from(std::env::var_os("APPDATA").ok_or("no APPDATA")?).join(r"Microsoft\Windows\SendTo\Mac.lnk");
    if !shortcut.exists() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(folder.as_os_str()))?;
            link.SetIconLocation(&HSTRING::from(std::env::current_exe()?.as_os_str()), 0)?;
            link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut.as_os_str()), true)?;
        }
    }
    Ok(())
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let folder = match folder() {
            Ok(folder) => folder,
            Err(error) => return log::write(&format!("To Mac: {error}")),
        };
        let mut prepared = false;
        let mut before = Look::default();
        let mut reminded: Option<Instant> = None;
        loop {
            std::thread::sleep(STEP);
            if hub.connected.load(Ordering::Acquire) == 0 || !hub.news.wants(Wish::Files) {
                before = Look::default();
                continue;
            }
            if !std::mem::replace(&mut prepared, true) {
                if let Err(error) = prepare(&folder) {
                    log::write(&format!("To Mac: {error}"));
                }
            }
            let now = look(&folder);
            let mut ready: Vec<PathBuf> = {
                let mut refused = hub.outbox.refused.lock().unwrap();
                refused.retain(|path, stamp| now.files.get(path) == Some(stamp));
                now.files.iter()
                    .filter(|(path, stamp)| before.files.get(*path) == Some(stamp) && !refused.contains_key(*path) && open(path).is_ok())
                    .map(|(path, _)| path.clone()).collect()
            };
            ready.sort();
            let sent = folder.join(in_french_or("Envoyés", "Sent"));
            if now.folders.iter().any(|path| *path != sent && !before.folders.contains(path)) {
                hub.news.event(json!({ "kind": "folder" }));
            }
            before = now;
            let count = ready.len();
            let changed = std::mem::replace(&mut *hub.outbox.ready.lock().unwrap(), ready.clone()) != ready;
            if count > 0 && (changed || reminded.is_none_or(|when| when.elapsed() >= REMIND)) {
                reminded = Some(Instant::now());
                hub.news.files(count);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_files_are_put_away_and_refused_ones_stay() {
        let folder = std::env::temp_dir().join(format!("outbox-trial-{}", std::process::id()));
        create_dir_all(folder.join("sub")).unwrap();
        for name in ["a.txt", "b.txt", "c.crdownload"] {
            std::fs::write(folder.join(name), name).unwrap();
        }
        let found = look(&folder);
        assert_eq!((found.files.len(), found.folders.len()), (2, 1));

        let outbox = Outbox::default();
        *outbox.ready.lock().unwrap() = vec![folder.join("a.txt"), folder.join("b.txt")];
        let first = outbox.next().unwrap();
        outbox.sent(&first).unwrap();
        assert!(!first.exists());
        outbox.refuse(&folder.join("b.txt"));
        assert!(outbox.next().is_none() && folder.join("b.txt").exists());

        let writer = OpenOptions::new().append(true).open(folder.join("b.txt")).unwrap();
        assert!(open(&folder.join("b.txt")).is_err(), "still being written");
        drop(writer);
        assert!(open(&folder.join("b.txt")).is_ok());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
