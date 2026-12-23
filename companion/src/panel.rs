//! The icon near the clock and its panel. The panel is a small page (ui/panel.html) shown by the
//! web view of Windows: it only exists while it is open, and it never goes on the network.

use crate::sunshine::{self, Access, Answer, Request};
use crate::{clipboard, log, Hub};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{take_pwstr, CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, WebMessageReceivedEventHandler};
use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("BlackglassCompanionPanel");
const WIDTH: i32 = 400;
const HEIGHT: i32 = 690;
const GAP: i32 = 12;
const PAGE: &str = include_str!("../ui/panel.html");
/// Exit code that tells the supervisor not to start again
pub const LEAVE: i32 = 77;

const FROM_ICON: u32 = WM_APP + 1;
const ASKED: u32 = WM_APP + 2;
/// The icon chosen from the keyboard, missing from the Windows bindings
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const REFRESH: usize = 1;
const LET_GO: usize = 2;
const WATCH: Duration = Duration::from_secs(2);

/// What the page shows and the background work changes
#[derive(Default)]
struct Shared {
    engine: &'static str,
    access: Option<Access>,
    access_known: bool,
    refused: bool,
    pending: Option<Request>,
    ignored: String,
    pairing: &'static str,
    removing: Option<String>,
}

struct Page {
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
    ready: bool,
    told: String,
}

struct Panel {
    hub: Arc<Hub>,
    shared: Arc<Mutex<Shared>>,
    page: Option<Page>,
    opening: bool,
    hidden_at: Option<Instant>,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static TASKBAR: AtomicU32 = AtomicU32::new(0);

/// Started a second time, from the Start menu: shows the panel of the one already there
pub fn open_the_running_one() {
    unsafe {
        if let Ok(window) = FindWindowW(CLASS, None) {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = PostMessageW(Some(window), ASKED, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn start(hub: Arc<Hub>, visible: bool) {
    let shared = Arc::new(Mutex::new(Shared { engine: "running", pairing: "idle", access: sunshine::saved_access(), ..Default::default() }));
    let watched = shared.clone();
    std::thread::spawn(move || watch(&watched));
    std::thread::spawn(move || {
        if let Err(error) = run(hub, shared, visible) {
            log::write(&format!("Panel: {error}"));
        }
    });
}

/// Follows Sunshine: whether it runs, and whether a Mac is asking
fn watch(shared: &Mutex<Shared>) {
    let mut last_error = String::new();
    loop {
        let engine = if !sunshine::is_installed() { "missing" } else if cfg!(feature = "trial") || crate::game::is_running("sunshine.exe") { "running" } else { "stopped" };
        let access = {
            let mut shared = shared.lock().unwrap();
            shared.engine = engine;
            shared.access.clone()
        };
        if engine == "running" {
            let result = match access {
                Some(access) => sunshine::request(&access).map(|answer| {
                    let mut shared = shared.lock().unwrap();
                    shared.access_known = true;
                    match answer {
                        Answer::Refused if shared.access.as_ref() == Some(&access) => {
                            // Changed in its page since then
                            shared.access = None;
                            shared.pending = None;
                        }
                        Answer::Refused => {}
                        Answer::Ok(asking) => {
                            let asking = asking.filter(|asking| asking.id != shared.ignored);
                            if asking.is_some() && shared.pending.is_none() {
                                shared.pairing = "idle";
                                post(ASKED);
                            }
                            // The digits may still be on their way: the request goes away before the answer comes
                            if asking.is_some() || shared.pairing != "busy" {
                                shared.pending = asking;
                            }
                        }
                    }
                }),
                None if shared.lock().unwrap().access_known => Ok(()),
                None => sunshine::take_charge().map(|access| {
                    let mut shared = shared.lock().unwrap();
                    shared.access_known = true;
                    if access.is_some() {
                        shared.access = access;
                    }
                }),
            };
            let text = result.err().map(|error| error.to_string()).unwrap_or_default();
            if text != last_error && !text.is_empty() {
                log::write(&format!("Sunshine: {text}"));
            }
            last_error = text;
        } else {
            shared.lock().unwrap().pending = None;
        }
        std::thread::sleep(WATCH);
    }
}

fn window() -> HWND {
    HWND(WINDOW.load(Ordering::Acquire) as *mut _)
}

fn post(message: u32) {
    let _ = unsafe { PostMessageW(Some(window()), message, WPARAM(0), LPARAM(0)) };
}

fn run(hub: Arc<Hub>, shared: Arc<Mutex<Shared>>, visible: bool) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        TASKBAR.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Release);
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: GetModuleHandleW(None)?.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: CreateSolidBrush(COLORREF(0x0a0805)),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, class.lpszClassName, w!("Blackglass Companion"), WS_POPUP | WS_CLIPCHILDREN,
            0, 0, WIDTH, HEIGHT, None, None, Some(class.hInstance), None)?;
        WINDOW.store(window.0 as isize, Ordering::Release);
        let corners = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const corners).cast(), size_of_val(&corners) as u32);
        let border = COLORREF(0x3e3228);
        let _ = DwmSetWindowAttribute(window, DWMWA_BORDER_COLOR, (&raw const border).cast(), size_of_val(&border) as u32);
        PANEL.set(Some(Panel { hub, shared, page: None, opening: false, hidden_at: None }));
        if cfg!(feature = "trial") {
            // A trial has no icon: it shows its panel far from the screen, for a picture
            if std::env::var_os("BLACKGLASS_COMPANION_TEST_PANEL").is_some() {
                open();
            }
        } else {
            show_icon();
            if visible {
                open();
            }
        }

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

fn icon() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: window(), uID: 1, ..Default::default() }
}

fn show_icon() {
    let mut data = icon();
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = FROM_ICON;
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    for (place, letter) in data.szTip.iter_mut().zip("Blackglass Companion".encode_utf16()) {
        *place = letter;
    }
    unsafe {
        let size = GetSystemMetricsForDpiOr(SM_CXSMICON);
        // Number given in build.rs
        data.hIcon = LoadImageW(GetModuleHandleW(None).ok().map(Into::into), PCWSTR(2 as *const u16), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|image| HICON(image.0)).unwrap_or_default();
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        // Too early after the session opens, the taskbar is not there: it calls back when it is
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
    }
}

fn hide_icon() {
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &icon()) };
}

#[allow(non_snake_case)]
fn GetSystemMetricsForDpiOr(metric: SYSTEM_METRICS_INDEX) -> i32 {
    unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(metric, windows::Win32::UI::HiDpi::GetDpiForSystem()) }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        FROM_ICON => match lparam.0 as u32 & 0xffff {
            NIN_SELECT | NIN_KEYSELECT => {
                // The click already closed it, by taking the focus away
                let just_closed = with(|panel| panel.hidden_at.is_some_and(|when| when.elapsed() < Duration::from_millis(250))).unwrap_or(false);
                if !just_closed {
                    open();
                }
            }
            WM_CONTEXTMENU => menu(window),
            _ => {}
        },
        ASKED if IsWindowVisible(window).as_bool() => refresh(),
        ASKED => open(),
        WM_ACTIVATE if wparam.0 as u32 & 0xffff == WA_INACTIVE => {
            // Digits or a password being typed: a look elsewhere must not close it
            let busy = with(|panel| { let shared = panel.shared.lock().unwrap(); shared.pending.is_some() || shared.pairing != "idle" || panel.opening }).unwrap_or(false);
            if !busy && !cfg!(feature = "trial") {
                close();
            }
        }
        WM_SETFOCUS => {
            with(|panel| panel.page.as_ref().map(|page| page.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)));
        }
        WM_TIMER if wparam.0 == REFRESH => refresh(),
        WM_TIMER if wparam.0 == LET_GO => {
            let _ = KillTimer(Some(window), LET_GO);
            if !IsWindowVisible(window).as_bool() {
                if let Some(page) = with(|panel| panel.page.take()).flatten() {
                    let _ = page.controller.Close();
                }
            }
        }
        WM_CLOSE => close(),
        _ if message != 0 && message == TASKBAR.load(Ordering::Acquire) => show_icon(),
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    LRESULT(0)
}

/// None when a window message arrives while the panel is already being used
fn with<T>(action: impl FnOnce(&mut Panel) -> T) -> Option<T> {
    PANEL.with(|panel| panel.try_borrow_mut().ok()?.as_mut().map(action))
}

fn menu(window: HWND) {
    let french = |french, english| crate::language::in_french_or(french, english);
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, 1, &HSTRING::from(french("Ouvrir", "Open")));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 2, &HSTRING::from(french("Quitter jusqu'au prochain démarrage", "Quit until the next start")));
        let _ = SetMenuDefaultItem(menu, 1, 0);
        let mut place = POINT::default();
        let _ = GetCursorPos(&mut place);
        // Otherwise the menu stays when clicking elsewhere
        let _ = SetForegroundWindow(window);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, place.x, place.y, None, window, None);
        let _ = DestroyMenu(menu);
        match choice.0 {
            1 => open(),
            2 => {
                hide_icon();
                std::process::exit(LEAVE);
            }
            _ => {}
        }
    }
}

fn open() {
    let window = window();
    unsafe {
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY), &mut monitor);
        let area = monitor.rcWork;
        // First on that screen, so that Windows gives its scale
        let _ = SetWindowPos(window, None, area.left, area.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let scale = |length: i32| length * GetDpiForWindow(window).max(96) as i32 / 96;
        let (width, height, gap) = (scale(WIDTH), scale(HEIGHT).min(area.bottom - area.top - 2 * scale(GAP)), scale(GAP));
        let (x, y) = if cfg!(feature = "trial") { (-9000, 0) } else { (area.right - width - gap, area.bottom - height - gap) };
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE);
        let _ = KillTimer(Some(window), LET_GO);
        if with(|panel| panel.page.is_none() && !std::mem::replace(&mut panel.opening, true)).unwrap_or(false) {
            let result = create_page(window);
            with(|panel| panel.opening = false);
            if let Err(error) = result {
                log::write(&format!("Panel: {error}"));
                MessageBoxW(None, &HSTRING::from(crate::language::in_french_or(
                    "Ce panneau a besoin de WebView2, un composant gratuit de Microsoft (il est déjà là sur Windows 11).",
                    "This panel needs WebView2, a free Microsoft component (already there on Windows 11).",
                )), w!("Blackglass Companion"), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
                return;
            }
        }
        with(|panel| {
            panel.hidden_at = None;
            if let Some(page) = &mut panel.page {
                page.told.clear();
                let _ = page.controller.SetBounds(RECT { left: 0, top: 0, right: width, bottom: height });
                let _ = page.controller.SetIsVisible(true);
            }
        });
        let _ = ShowWindow(window, if cfg!(feature = "trial") { SW_SHOWNOACTIVATE } else { SW_SHOW });
        if !cfg!(feature = "trial") {
            let _ = SetForegroundWindow(window);
        }
        SetTimer(Some(window), REFRESH, 400, None);
    }
    refresh();
}

fn close() {
    unsafe {
        let _ = ShowWindow(window(), SW_HIDE);
        let _ = KillTimer(Some(window()), REFRESH);
        // Kept a moment in case it is opened again, then its memory goes back to the PC
        SetTimer(Some(window()), LET_GO, 60_000, None);
    }
    with(|panel| {
        panel.hidden_at = Some(Instant::now());
        panel.shared.lock().unwrap().removing = None;
        if let Some(page) = &panel.page {
            let _ = unsafe { page.controller.SetIsVisible(false) };
        }
    });
}

fn create_page(window: HWND) -> Result<(), Box<dyn std::error::Error>> {
    let folder = std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Blackglass Companion").join("Panel")).ok_or("no user folder")?;
    let folder = HSTRING::from(folder.as_os_str());
    let (send, receive) = std::sync::mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(None, &folder, None, &handler).map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |status, environment| {
            status?;
            let _ = send.send(environment);
            Ok(())
        }),
    )?;
    let environment: ICoreWebView2Environment = receive.recv()?.ok_or("no web view")?;
    let (send, receive) = std::sync::mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe { environment.CreateCoreWebView2Controller(window, &handler).map_err(webview2_com::Error::WindowsError) }),
        Box::new(move |status, controller| {
            status?;
            let _ = send.send(controller);
            Ok(())
        }),
    )?;
    let controller: ICoreWebView2Controller = receive.recv()?.ok_or("no web view")?;
    unsafe {
        let view = controller.CoreWebView2()?;
        if let Ok(controller) = controller.cast::<ICoreWebView2Controller2>() {
            controller.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 5, G: 8, B: 10 })?;
        }
        let settings = view.Settings()?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetIsZoomControlEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        if let Ok(settings) = settings.cast::<ICoreWebView2Settings3>() {
            settings.SetAreBrowserAcceleratorKeysEnabled(false)?;
        }
        if let Ok(settings) = settings.cast::<ICoreWebView2Settings4>() {
            settings.SetIsGeneralAutofillEnabled(false)?;
            settings.SetIsPasswordAutosaveEnabled(false)?;
        }
        let mut token = 0;
        view.add_WebMessageReceived(&WebMessageReceivedEventHandler::create(Box::new(|_, message| {
            let mut text = PWSTR::null();
            if let Some(message) = message {
                message.WebMessageAsJson(&mut text)?;
                if let Ok(request) = serde_json::from_str(&take_pwstr(text)) {
                    handle(&request);
                }
            }
            Ok(())
        })), &mut token)?;
        // Our page, and nothing else
        view.add_NavigationStarting(&NavigationStartingEventHandler::create(Box::new(|_, event| {
            if let Some(event) = event {
                let mut address = PWSTR::null();
                event.Uri(&mut address)?;
                let address = take_pwstr(address);
                event.SetCancel(!address.starts_with("data:") && address != "about:blank")?;
            }
            Ok(())
        })), &mut token)?;
        view.add_NewWindowRequested(&NewWindowRequestedEventHandler::create(Box::new(|_, event| {
            event.map_or(Ok(()), |event| event.SetHandled(true))
        })), &mut token)?;
        view.NavigateToString(*CoTaskMemPWSTR::from(PAGE).as_ref().as_pcwstr())?;
        with(|panel| panel.page = Some(Page { controller, view, ready: false, told: String::new() }));
    }
    Ok(())
}

/// Address to type on the Mac when it does not find the PC by itself. Nothing is sent.
fn address() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| socket.connect("192.0.2.1:9").and_then(|_| socket.local_addr()))
        .map(|address| address.ip().to_string())
        .unwrap_or_default()
}

fn describe(hub: &Hub, shared: &Shared) -> Value {
    let connected = hub.connected.load(Ordering::Acquire) > 0;
    json!({
        "language": crate::language::in_french_or("fr", "en"),
        "pc": std::env::var("COMPUTERNAME").unwrap_or("PC".into()),
        "engine": shared.engine,
        "mac": connected.then(|| hub.mac_name.lock().unwrap().clone()),
        "mic": connected && hub.mic_wanted.load(Ordering::Acquire),
        "micApp": *hub.mic_app.lock().unwrap(),
        "cable": hub.has_cable.load(Ordering::Acquire),
        "camera": connected && hub.camera_wanted.load(Ordering::Acquire),
        "game": hub.playing.load(Ordering::Acquire),
        "address": address(),
        "macs": sunshine::allowed_macs().into_iter().map(|mac| json!({ "id": mac.id, "name": mac.name })).collect::<Vec<_>>(),
        "access": if shared.access.is_some() || !shared.access_known { "ok" } else { "needed" },
        "accessRefused": shared.refused,
        "managed": shared.access.as_ref().is_some_and(|access| access.managed),
        "removing": shared.removing.is_some(),
        "pending": shared.pending.as_ref().map(|asking| &asking.name),
        "pairing": shared.pairing,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn refresh() {
    with(|panel| {
        let text = describe(&panel.hub, &panel.shared.lock().unwrap()).to_string();
        if let Some(page) = panel.page.as_mut().filter(|page| page.ready && page.told != text) {
            let _ = unsafe { page.view.PostWebMessageAsJson(*CoTaskMemPWSTR::from(text.as_str()).as_ref().as_pcwstr()) };
            page.told = text;
        }
    });
}

/// What the user does in the page. Anything slow goes to the background.
fn handle(request: &Value) {
    let Some(shared) = with(|panel| panel.shared.clone()) else { return };
    let text = |name: &str| request[name].as_str().unwrap_or_default().to_string();
    match request["do"].as_str().unwrap_or_default() {
        "ready" => {
            with(|panel| panel.page.as_mut().map(|page| page.ready = true));
        }
        "close" => close(),
        "copy" => {
            let _ = clipboard::write(&clipboard::Clip::Text(address()));
        }
        "pair" => {
            let pin = text("pin");
            let mut now = shared.lock().unwrap();
            let Some(access) = now.access.clone().filter(|_| pin.len() == 4 && pin.bytes().all(|digit| digit.is_ascii_digit()) && now.pairing != "busy") else { return };
            now.pairing = "busy";
            let pending = now.pending.clone();
            drop(now);
            std::thread::spawn(move || {
                let result = sunshine::allow(&access, pending.as_ref(), &pin);
                let mut now = shared.lock().unwrap();
                now.pairing = if matches!(result, Ok(Answer::Ok(true))) { "done" } else { "failed" };
                now.pending = None;
                log::write(&format!("A Mac was {}", if now.pairing == "done" { "allowed" } else { "not allowed" }));
            });
        }
        "access" => {
            let access = Access { user: text("user").trim().into(), password: text("password"), managed: false };
            std::thread::spawn(move || {
                let right = sunshine::check(&access);
                let mut now = shared.lock().unwrap();
                now.refused = !matches!(right, Ok(true));
                match right {
                    Ok(true) => {
                        if let Err(error) = sunshine::save_access(&access) {
                            log::write(&format!("Access: {error}"));
                        }
                        now.access = Some(access.clone());
                        if let Some(id) = now.removing.take() {
                            drop(now);
                            let _ = sunshine::forget(&access, &id);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => log::write(&format!("Access: {error}")),
                }
            });
        }
        "remove" => {
            let mut now = shared.lock().unwrap();
            match now.access.clone() {
                Some(access) => {
                    drop(now);
                    let id = text("id");
                    std::thread::spawn(move || {
                        if let Err(error) = sunshine::forget(&access, &id) {
                            log::write(&format!("Removal: {error}"));
                        }
                    });
                }
                None => now.removing = Some(text("id")),
            }
        }
        "cancel" => {
            let mut now = shared.lock().unwrap();
            (now.refused, now.removing) = (false, None);
            now.pairing = "idle";
            if let (Some(asking), Some(access)) = (now.pending.take(), now.access.clone()) {
                now.ignored = asking.id.clone();
                std::thread::spawn(move || sunshine::refuse(&access, &asking));
            }
        }
        "forget" => shared.lock().unwrap().pairing = "idle",
        "restart" => {
            let now = shared.lock().unwrap();
            let access = now.access.clone().filter(|_| now.engine == "running");
            drop(now);
            std::thread::spawn(move || match access {
                Some(access) => drop(sunshine::restart(&access)),
                // Stopped, or no access: Windows asks for an approval
                None => crate::install::restart_engine(),
            });
        }
        "advanced" => {
            if let Some(access) = shared.lock().unwrap().access.clone().filter(|access| access.managed) {
                let _ = clipboard::write_secret(&access.password);
            }
            unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(sunshine::page_address()), None, None, SW_SHOWNORMAL) };
        }
        _ => {}
    }
    refresh();
}
