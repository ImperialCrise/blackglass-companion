//! Blackglass Companion: receives the Mac's microphone and camera and presents them to Windows.
//! Only a device already paired with Sunshine can connect to it.

#![windows_subsystem = "windows"]

mod awake;
mod camera;
mod clipboard;
mod cursor;
mod files;
mod finished;
mod game;
mod graphics;
mod health;
mod install;
mod language;
mod leaving;
mod log;
mod mic;
mod mouse;
mod music;
mod network;
mod news;
mod notes;
mod outbox;
mod overhead;
mod panel;
mod picture;
mod protocol;
mod sunshine;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8};
use std::sync::{Arc, Mutex};
use std::os::windows::io::AsRawHandle;
use std::process::Command;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::CreateMutexW;

/// What the network, microphone and camera share
#[derive(Default)]
pub struct Hub {
    pub mic_wanted: AtomicBool,
    /// Who is listening, to say it on the Mac
    pub mic_app: Mutex<String>,
    pub camera_wanted: AtomicBool,
    pub keyframe_wanted: AtomicBool,
    pub cursor_on_mac: AtomicBool,
    pub cursor_shape: AtomicU8,
    /// Macs connected right now: the PC must not fall asleep
    pub connected: AtomicU32,
    /// The last one to connect, to say it in the panel
    pub mac_name: Mutex<String>,
    /// VB-CABLE is there: the mic of the Mac can be lent
    pub has_cable: AtomicBool,
    /// Changes on each new connection: the old one stops
    pub session: AtomicU64,
    pub sound: Mutex<mic::SoundBuffer>,
    pub mouse: mouse::Mouse,
    pub mouse_session: AtomicU64,
    pub clipboard_session: AtomicU64,
    /// A game fills the screen
    pub playing: AtomicBool,
    /// The Mac should slide the picture below its notch
    pub make_room: AtomicBool,
    pub news: news::News,
    pub orders: music::Orders,
    pub outbox: outbox::Outbox,
}

fn main() {
    let argument = std::env::args().nth(1).unwrap_or_default();
    let result = match argument.as_str() {
        "--install" => install::install(std::env::args().nth(2).and_then(|id| id.parse().ok())),
        "--uninstall" => install::uninstall(),
        "--restart-engine" => install::restart_service(),
        "--work" => work(),
        "" | "--open" if install::is_installed_copy() => supervise(argument == "--open"),
        "" => install::install_on_double_click(),
        _ => Err(format!("unknown option: {argument}").into()),
    };
    if let Err(error) = result {
        log::write(&format!("Stopped: {error}"));
        std::process::exit(1);
    }
}

/// Restarts the relay if it stops, and always gives Windows its cursors back
fn supervise(open: bool) -> Result<(), Box<dyn std::error::Error>> {
    // Only one relay per Windows session; Windows releases the lock when the program ends
    let _lock = unsafe { CreateMutexW(None, true, w!("Local\\BlackglassCompanion"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if open {
            panel::open_the_running_one();
        }
        return Ok(());
    }

    // If the supervisor is stopped, Windows stops the relay too
    let job = unsafe {
        let job = CreateJobObjectW(None, None)?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32)?;
        job
    };

    cursor::restore();
    let mut arguments = if open { vec!["--work", "--open"] } else { vec!["--work"] };
    loop {
        let started = Instant::now();
        let mut child = Command::new(std::env::current_exe()?).args(&arguments).spawn()?;
        arguments.truncate(1);
        unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()))? };
        let status = child.wait()?;
        cursor::restore();
        if status.code() == Some(panel::LEAVE) {
            return Ok(());
        }
        log::write(&format!("Relay stopped ({status}), restarting"));
        std::thread::sleep(if started.elapsed() > Duration::from_secs(60) { Duration::from_secs(1) } else { Duration::from_secs(15) });
    }
}

fn work() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "trial")]
    clipboard::use_private_clipboard();
    let hub = Arc::new(Hub::default());
    let video = if cfg!(feature = "trial") {
        // Only when asked: it plays silence into the real cable
        if std::env::var_os("BLACKGLASS_COMPANION_TEST_MIC").is_some() {
            mic::start(hub.clone());
        }
        std::sync::mpsc::sync_channel(1).0
    } else {
        awake::start(hub.clone());
        mic::start(hub.clone());
        camera::start(hub.clone())
    };
    game::start(hub.clone());
    music::start(hub.clone());
    notes::start(hub.clone());
    health::start(hub.clone());
    finished::start(hub.clone());
    outbox::start(hub.clone());
    overhead::start(hub.clone());
    cursor::start(hub.clone());
    mouse::start(hub.clone());
    panel::start(hub.clone(), std::env::args().any(|argument| argument == "--open"));
    network::serve(hub, video)
}
