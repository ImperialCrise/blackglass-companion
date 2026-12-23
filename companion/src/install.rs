//! Installation and removal, run with administrator rights.

use crate::language::in_french_or;
use crate::network::identity_folder;
use rcgen::{CertificateParams, DnType, Issuer, KeyPair};
use shared::CAMERA_CLSID;
use std::error::Error;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::UI::Shell::{IShellLinkW, IsUserAnAdmin, ShellLink, ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::*;

const APPS_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\BlackglassCompanion";
const RUN_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "Blackglass Companion";
const PROGRAM: &str = "BlackglassCompanion.exe";
const CAMERA: &str = "blackglass_camera.dll";
const IDENTITY: [&str; 2] = ["companion.crt", "companion.key"];
/// There when we are the ones who hid Sunshine's icon: uninstalling shows it again
const ICON_HIDDEN: &str = "sunshine-icon-hidden";

/// Name and files of the first versions, removed by the installer
const FORMER_NAME: &str = "Imperial Relais";
const FORMER_PROGRAM: &str = "ImperialRelais.exe";

type Outcome = Result<(), Box<dyn Error>>;

fn program_files() -> PathBuf {
    std::env::var_os("ProgramFiles").map_or("C:\\Program Files".into(), PathBuf::from)
}

pub fn sunshine_folder() -> PathBuf {
    program_files().join("Sunshine")
}

/// Writable only by an administrator: nobody else can replace the program
fn program_folder() -> PathBuf {
    program_files().join(NAME)
}

fn system(program: &str, arguments: &[&str]) -> Outcome {
    let folder = std::env::var_os("SystemRoot").map_or("C:\\Windows".into(), PathBuf::from).join("System32");
    let output = Command::new(folder.join(program)).args(arguments).creation_flags(CREATE_NO_WINDOW.0).output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!("{program} {}: {}{}", arguments.join(" "), String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)).into())
}

fn camera_key() -> String {
    format!(r"HKLM\SOFTWARE\Classes\CLSID\{{{CAMERA_CLSID:?}}}")
}

/// `window` is the installer the user opened: it has the same name, and starts the program at the end
fn stop_running(window: Option<u32>) {
    for program in [PROGRAM, FORMER_PROGRAM] {
        stop_program(program, &[std::process::id(), window.unwrap_or_default()]);
    }
    let _ = system("net.exe", &["stop", "FrameServer", "/y"]);
    // A relay stopped mid-connection would leave invisible cursors
    crate::cursor::restore();
}

fn stop_program(name: &str, spared: &[u32]) {
    let filters: Vec<String> = spared.iter().map(|id| format!("PID ne {id}")).collect();
    let mut arguments = vec!["/F", "/IM", name];
    for filter in &filters {
        arguments.extend(["/FI", filter]);
    }
    let _ = system("taskkill.exe", &arguments);
}

fn copy_program(source: &Path, target: &Path) -> Outcome {
    // A DLL still in use cannot be overwritten, but it can be renamed
    if target.exists() && std::fs::copy(source, target).is_err() {
        let old = target.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old)?;
    }
    std::fs::copy(source, target)?;
    Ok(())
}

pub fn install(window: Option<u32>) -> Outcome {
    let source = std::env::current_exe()?.parent().ok_or("unknown folder")?.to_path_buf();
    let folder = program_folder();
    stop_running(window);
    std::fs::create_dir_all(&folder)?;
    for file in [PROGRAM, CAMERA] {
        copy_program(&source.join(file), &folder.join(file))?;
    }

    create_identity()?;

    let key = camera_key();
    system("reg.exe", &["add", &key, "/ve", "/d", in_french_or("Caméra du Mac", "Mac Camera"), "/f"])?;
    let server = format!(r"{key}\InprocServer32");
    system("reg.exe", &["add", &server, "/ve", "/d", &folder.join(CAMERA).to_string_lossy(), "/f"])?;
    system("reg.exe", &["add", &server, "/v", "ThreadingModel", "/d", "Both", "/f"])?;

    let program = folder.join(PROGRAM).to_string_lossy().into_owned();
    let _ = system("netsh.exe", &["advfirewall", "firewall", "delete", "rule", &format!("name={NAME}")]);
    system(
        "netsh.exe",
        &[
            "advfirewall", "firewall", "add", "rule", &format!("name={NAME}"), "dir=in", "action=allow", "protocol=TCP",
            &format!("localport={}", crate::protocol::PORT), &format!("program={program}"),
            "remoteip=LocalSubnet,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12",
        ],
    )?;
    system("reg.exe", &["add", RUN_KEY, "/v", NAME, "/d", &format!("\"{program}\""), "/f"])?;
    register_in_apps(&folder, &program)?;
    remove_former();
    // Neither is worth undoing an installation that works
    for (what, result) in [("Start menu", add_to_start_menu(&program)), ("Sunshine's icon", hide_sunshine_icon())] {
        if let Err(error) = result {
            crate::log::write(&format!("{what}: {error}"));
        }
    }
    Ok(())
}

fn start_menu_shortcut() -> PathBuf {
    std::env::var_os("ProgramData").map_or("C:\\ProgramData".into(), PathBuf::from).join(r"Microsoft\Windows\Start Menu\Programs").join(format!("{NAME}.lnk"))
}

fn add_to_start_menu(program: &str) -> Outcome {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(program))?;
        link.SetArguments(w!("--open"))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(start_menu_shortcut().as_os_str()), true)?;
    }
    Ok(())
}

/// One icon near the clock is enough: ours. Sunshine only rereads its settings when it starts.
fn hide_sunshine_icon() -> Outcome {
    let path = sunshine_folder().join("config").join("sunshine.conf");
    // Unreadable is not empty: never write over settings we could not read
    let settings = if path.exists() { std::fs::read_to_string(&path)? } else { String::new() };
    if crate::sunshine::setting(&settings, "system_tray") == Some("disabled") {
        return Ok(());
    }
    if path.exists() {
        std::fs::copy(&path, path.with_extension("conf.before-blackglass"))?;
    }
    std::fs::write(&path, without_icon(&settings))?;
    std::fs::write(identity_folder().join(ICON_HIDDEN), "")?;
    restart_service()
}

fn show_sunshine_icon() {
    let mark = identity_folder().join(ICON_HIDDEN);
    let path = sunshine_folder().join("config").join("sunshine.conf");
    if mark.exists() {
        if let Ok(settings) = std::fs::read_to_string(&path) {
            if std::fs::write(&path, with_icon(&settings)).is_ok() {
                let _ = restart_service();
            }
        }
    }
}

fn with_icon(settings: &str) -> String {
    settings.lines().filter(|line| line.split('=').next().map(str::trim) != Some("system_tray")).map(|line| format!("{line}\n")).collect()
}

fn without_icon(settings: &str) -> String {
    with_icon(settings) + "system_tray = disabled\n"
}

/// With administrator rights
pub fn restart_service() -> Outcome {
    let _ = system("net.exe", &["stop", "SunshineService", "/y"]);
    // It may still be closing. Giving up here would lock out someone who is away from home.
    let mut result = system("net.exe", &["start", "SunshineService"]);
    for _ in 0..15 {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        result = system("net.exe", &["start", "SunshineService"]);
    }
    result
}

/// Without them: Windows asks first
pub fn restart_engine() {
    if let Err(error) = run_as_administrator("--restart-engine") {
        crate::log::write(&format!("Restart: {error}"));
    }
}

/// Entry in the installed apps of Windows, to uninstall from there
fn register_in_apps(folder: &Path, program: &str) -> Outcome {
    let command = format!("\"{program}\" --uninstall");
    let folder = folder.to_string_lossy();
    for (name, value) in [
        ("DisplayName", NAME), ("DisplayVersion", env!("CARGO_PKG_VERSION")), ("Publisher", "Blackglass"),
        ("DisplayIcon", program), ("InstallLocation", &*folder), ("UninstallString", &command),
    ] {
        system("reg.exe", &["add", APPS_KEY, "/v", name, "/d", value, "/f"])?;
    }
    for name in ["NoModify", "NoRepair"] {
        system("reg.exe", &["add", APPS_KEY, "/v", name, "/t", "REG_DWORD", "/d", "1", "/f"])?;
    }
    Ok(())
}

pub fn is_installed_copy() -> bool {
    std::env::current_exe().is_ok_and(|path| path.parent().is_some_and(|folder| folder.as_os_str().eq_ignore_ascii_case(program_folder())))
}

/// Double-click on the downloaded program: installs it with administrator rights, then starts it without them
pub fn install_on_double_click() -> Outcome {
    let question = in_french_or(
        "Installer Blackglass Companion sur ce PC ?\n\nWindows va demander ton accord. Son icône remplace celle de Sunshine en bas à droite. Si un Mac est connecté, l'image se coupe un instant.",
        "Install Blackglass Companion on this PC?\n\nWindows will ask for your approval. Its icon replaces the one of Sunshine near the clock. If a Mac is connected, the picture stops for a moment.",
    );
    if !ask(question, MB_OKCANCEL | MB_ICONINFORMATION) {
        return Ok(());
    }
    if !sunshine_folder().join("config").join("credentials").join("cacert.pem").exists() {
        ask(in_french_or(
            "Installe d'abord Sunshine, puis relance ce programme.",
            "Install Sunshine first, then run this program again.",
        ), MB_OK | MB_ICONWARNING);
        return Ok(());
    }
    match run_as_administrator(&format!("--install {}", std::process::id())) {
        Ok(0) => {
            // Its panel opens by itself: no need for another message
            Command::new(program_folder().join(PROGRAM)).arg("--open").spawn()?;
            Ok(())
        }
        result => {
            ask(in_french_or("L'installation n'a pas pu se faire. Rien n'a été lancé.", "The installation failed. Nothing was started."), MB_OK | MB_ICONWARNING);
            Err(format!("installation: {result:?}").into())
        }
    }
}

fn ask(text: &str, style: MESSAGEBOX_STYLE) -> bool {
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(NAME), style | MB_SETFOREGROUND) == IDOK }
}

fn run_as_administrator(argument: &str) -> Result<u32, Box<dyn Error>> {
    let argument = HSTRING::from(argument);
    let program = HSTRING::from(std::env::current_exe()?.as_os_str());
    let mut run = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(argument.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 1;
    unsafe {
        ShellExecuteExW(&mut run)?;
        WaitForSingleObject(run.hProcess, INFINITE);
        GetExitCodeProcess(run.hProcess, &mut code)?;
        let _ = CloseHandle(run.hProcess);
    }
    Ok(code)
}

/// The relay's own key, with a certificate signed by Sunshine's: the Mac recognizes it
/// thanks to the existing pairing, and Sunshine's key stays reserved to administrators.
fn create_identity() -> Outcome {
    let credentials = sunshine_folder().join("config").join("credentials");
    let authority = std::fs::read_to_string(credentials.join("cacert.pem"))?;
    let authority_key = std::fs::read_to_string(credentials.join("cakey.pem"))?;
    let (certificate, key) = sign_identity(&authority, &authority_key)?;

    let folder = identity_folder();
    std::fs::create_dir_all(&folder)?;
    let user = format!("{}\\{}", std::env::var("USERDOMAIN")?, std::env::var("USERNAME")?);
    system(
        "icacls.exe",
        &[&folder.to_string_lossy(), "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", &format!("{user}:(OI)(CI)R")],
    )?;
    std::fs::write(folder.join(IDENTITY[0]), certificate)?;
    std::fs::write(folder.join(IDENTITY[1]), key)?;
    // The public part only: to recognize Sunshine when talking to it
    std::fs::write(folder.join(crate::sunshine::CERTIFICATE), authority)?;
    Ok(())
}

fn sign_identity(authority: &str, authority_key: &str) -> Result<(String, String), Box<dyn Error>> {
    let issuer = Issuer::from_ca_cert_pem(authority, KeyPair::from_pem(authority_key)?)?;
    let key = KeyPair::generate()?;
    let mut request = CertificateParams::new(vec![])?;
    request.distinguished_name.push(DnType::CommonName, NAME);
    Ok((request.signed_by(&key, &issuer)?.pem(), key.serialize_pem()))
}

pub fn uninstall() -> Outcome {
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        // Started from the installed apps of Windows, without the rights yet
        return match run_as_administrator("--uninstall")? {
            0 => Ok(()),
            code => Err(format!("uninstall: {code}").into()),
        };
    }
    stop_running(None);
    let _ = system("reg.exe", &["delete", &camera_key(), "/f"]);
    let _ = system("reg.exe", &["delete", APPS_KEY, "/f"]);
    let _ = std::fs::remove_file(start_menu_shortcut());
    show_sunshine_icon();
    remove(NAME, &[PROGRAM, CAMERA], &[IDENTITY[0], IDENTITY[1], crate::sunshine::CERTIFICATE, ICON_HIDDEN]);
    remove_former();
    Ok(())
}

/// For a file still in use, such as this very program while it uninstalls itself.
/// Windows only deletes a folder this way if it is empty by then.
fn delete_at_restart(path: &Path) {
    let _ = unsafe { MoveFileExW(&HSTRING::from(path.as_os_str()), None, MOVEFILE_DELAY_UNTIL_REBOOT) };
}

fn remove_former() {
    remove(FORMER_NAME, &[FORMER_PROGRAM, "imperial_camera.dll", "imperial_camera.ancien", "ImperialRelais.ancien"], &["relais.crt", "relais.key"]);
}

/// Only deletes the files it knows: a folder that holds anything else stays
fn remove(name: &str, programs: &[&str], identity: &[&str]) {
    let _ = system("reg.exe", &["delete", RUN_KEY, "/v", name, "/f"]);
    let _ = system("netsh.exe", &["advfirewall", "firewall", "delete", "rule", &format!("name={name}")]);
    let data = std::env::var_os("ProgramData").map_or("C:\\ProgramData".into(), PathBuf::from);
    for (folder, files) in [(program_files().join(name), programs), (data.join(name), identity)] {
        for file in files {
            let path = folder.join(file);
            if std::fs::remove_file(&path).is_err() && path.exists() {
                delete_at_restart(&path);
            }
        }
        if std::fs::remove_dir(&folder).is_err() && folder.exists() {
            delete_at_restart(&folder);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_icon_of_sunshine_changes() {
        let before = "encoder = nvenc\nsystem_tray = enabled\nupnp = disabled";
        assert_eq!(super::without_icon(before), "encoder = nvenc\nupnp = disabled\nsystem_tray = disabled\n");
        assert_eq!(super::with_icon(&super::without_icon(before)), "encoder = nvenc\nupnp = disabled\n");
        assert_eq!(super::without_icon(""), "system_tray = disabled\n");
    }

    /// The window that installs has the name of the programs to stop: it must survive to start the new one
    #[test]
    fn the_installer_window_survives() {
        use std::os::windows::process::CommandExt;
        let name = format!("bg{}.exe", std::process::id());
        let copy = std::env::temp_dir().join(&name);
        std::fs::copy(r"C:\Windows\System32\PING.EXE", &copy).unwrap();
        let start = || std::process::Command::new(&copy).args(["-n", "30", "127.0.0.1"]).creation_flags(0x0800_0000).stdout(std::process::Stdio::null()).spawn().unwrap();
        let (mut window, mut old) = (start(), start());
        super::stop_program(&name, &[std::process::id(), window.id()]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (window_ended, old_ended) = (window.try_wait().unwrap().is_some(), old.try_wait().unwrap().is_some());
        let _ = (window.kill(), old.kill(), window.wait(), old.wait());
        let _ = std::fs::remove_file(&copy);
        assert!(!window_ended && old_ended, "window ended: {window_ended}, old one ended: {old_ended}");
    }

    /// Prepares the fake PC's identity for the full trial
    #[cfg(feature = "trial")]
    #[test]
    fn identity_is_signed_by_the_authority() {
        let folder = crate::network::identity_folder();
        let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap();
        let (certificate, key) = super::sign_identity(&read("cacert.pem"), &read("cakey.pem")).unwrap();
        std::fs::write(folder.join(super::IDENTITY[0]), certificate).unwrap();
        std::fs::write(folder.join(super::IDENTITY[1]), key).unwrap();
    }
}
