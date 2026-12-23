use std::fs::{create_dir_all, metadata, remove_file, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: u64 = 512 * 1024;

pub fn write(message: &str) {
    let _guard = LOCK.lock();
    let Some(folder) = std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Blackglass Companion")) else {
        return;
    };
    let path = folder.join("companion.log");
    if metadata(&path).is_ok_and(|file| file.len() > MAX_BYTES) {
        let _ = remove_file(&path);
    }
    let _ = create_dir_all(&folder);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let _ = writeln!(file, "{seconds} {message}");
    }
}
