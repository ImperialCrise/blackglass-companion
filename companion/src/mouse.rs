//! USB mouse plugged into the PC over the network (USB/IP). The usbip-win2 driver fetches it here,
//! and Windows sees it like any USB mouse. It shows up under its real name.

use crate::network::wait_for;
use crate::{log, Hub};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PORT: u16 = crate::protocol::PORT + 1;
const BUS: &str = "1-1";
const DEVICE: u32 = 1 << 16 | 1;
const HIGH_SPEED: u32 = 3;
const RETRY: Duration = Duration::from_secs(15);
/// A network drop does not unplug the mouse, a real departure does
const GONE: Duration = Duration::from_secs(30);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const VERSION: u16 = 0x0111;
const LIST: u16 = 0x8005;
const IMPORT: u16 = 0x8003;
const BUSY: u32 = 2;
const NO_DEVICE: u32 = 4;
const SUBMIT: u32 = 1;
const UNLINK: u32 = 2;
const SUBMIT_REPLY: u32 = 3;
const UNLINK_REPLY: u32 = 4;
const REFUSED: i32 = -32;
const CANCELLED: i32 = -104;
const MAX_TRANSFER: usize = 64 * 1024;

/// Number reserved for testing by pid.codes: it imitates no brand
const VENDOR: u16 = 0x1209;
const PRODUCT: u16 = 0x0001;
const NAMES: [&str; 2] = ["Blackglass", "Mac mouse"];

/// Buttons (1 byte), then X, Y, wheel and horizontal scroll (2 bytes each)
pub const REPORT: usize = 9;
const NOTCH: i32 = 120;

#[rustfmt::skip]
const HID_REPORT: [u8; 121] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, // mouse, pointer
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x05, 0x81, 0x02, // five buttons
    0x75, 0x03, 0x95, 0x01, 0x81, 0x03,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x06, // relative X and Y
    0xa1, 0x02, // wheel, in 1/120 notches if Windows enables it
    0x09, 0x48, 0x15, 0x00, 0x25, 0x01, 0x35, 0x01, 0x45, 0x78, 0x75, 0x02, 0x95, 0x01, 0xb1, 0x02,
    0x09, 0x38, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x35, 0x00, 0x45, 0x00, 0x75, 0x10, 0x81, 0x06,
    0xc0, 0xa1, 0x02, // the same, horizontally
    0x09, 0x48, 0x15, 0x00, 0x25, 0x01, 0x35, 0x01, 0x45, 0x78, 0x75, 0x02, 0xb1, 0x02,
    0x35, 0x00, 0x45, 0x00, 0x05, 0x0c, 0x0a, 0x38, 0x02, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x81, 0x06,
    0xc0,
];
/// Pads the wheel setting byte, then closes both collections
const HID_END: [u8; 8] = [0x75, 0x04, 0x95, 0x01, 0xb1, 0x03, 0xc0, 0xc0];

fn hid_report() -> Vec<u8> {
    [&HID_REPORT[..], &HID_END[..]].concat()
}

fn hid_descriptor() -> Vec<u8> {
    let size = hid_report().len() as u16;
    vec![9, 0x21, 0x11, 0x01, 0, 1, 0x22, size as u8, (size >> 8) as u8]
}

fn device_descriptor() -> Vec<u8> {
    let (vendor, product) = (VENDOR.to_le_bytes(), PRODUCT.to_le_bytes());
    vec![18, 1, 0x00, 0x02, 0, 0, 0, 64, vendor[0], vendor[1], product[0], product[1], 0x00, 0x01, 1, 2, 0, 1]
}

fn configuration_descriptor() -> Vec<u8> {
    let mut bytes = vec![9, 2, 34, 0, 1, 1, 0, 0xa0, 50]; // remote wakeup allowed, 100 mA
    bytes.extend([9, 4, 0, 0, 1, 3, 0, 0, 0]);
    bytes.extend(hid_descriptor());
    bytes.extend([7, 5, 0x81, 3, 16, 0, 4]); // one read per millisecond
    bytes
}

fn string_descriptor(index: u8) -> Option<Vec<u8>> {
    let content: Vec<u8> = match index {
        0 => vec![0x0c, 0x04],
        _ => NAMES.get(index as usize - 1)?.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    };
    Some([vec![content.len() as u8 + 2, 3], content].concat())
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Step {
    buttons: u8,
    /// X, Y, wheel, horizontal scroll
    moves: [i32; 4],
    /// Press or release: must not slide onto the next movement
    click: bool,
}

/// Movements not yet read by Windows
#[derive(Default)]
struct Queue {
    steps: VecDeque<Step>,
    buttons: u8,
    fine_wheel: [bool; 2],
    wheel_rest: [i32; 2],
}

impl Queue {
    fn push(&mut self, buttons: u8, moves: [i32; 4]) {
        let click = buttons != self.buttons;
        self.buttons = buttons;
        match self.steps.back_mut() {
            Some(last) if !click && !last.click => {
                for (total, more) in last.moves.iter_mut().zip(moves) {
                    *total = total.saturating_add(more);
                }
            }
            _ if click || moves != [0; 4] => self.steps.push_back(Step { buttons, moves, click }),
            _ => {}
        }
    }

    fn next(&mut self) -> Option<[u8; REPORT]> {
        loop {
            let step = self.steps.front_mut()?;
            // A very large movement goes out in several parts
            let mut sent = step.moves.map(|value| value.clamp(-32767, 32767));
            for (rest, part) in step.moves.iter_mut().zip(sent) {
                *rest -= part;
            }
            let (buttons, click) = (step.buttons, std::mem::take(&mut step.click));
            if step.moves == [0; 4] {
                self.steps.pop_front();
            }
            for axis in 0..2 {
                if !self.fine_wheel[axis] {
                    self.wheel_rest[axis] += sent[2 + axis];
                    sent[2 + axis] = self.wheel_rest[axis] / NOTCH;
                    self.wheel_rest[axis] %= NOTCH;
                }
            }
            if click || sent != [0; 4] {
                return Some(report(buttons, sent));
            }
        }
    }
}

fn report(buttons: u8, moves: [i32; 4]) -> [u8; REPORT] {
    let mut bytes = [0; REPORT];
    bytes[0] = buttons;
    for (target, value) in bytes[1..].chunks_exact_mut(2).zip(moves) {
        target.copy_from_slice(&(value as i16).to_le_bytes());
    }
    bytes
}

#[derive(Default)]
struct State {
    queue: Queue,
    /// Present when the driver has plugged in the mouse
    cable: Option<TcpStream>,
    /// Reads waiting for a movement
    reads: VecDeque<(u32, usize)>,
    /// Windows has finished recognizing the mouse
    ready: bool,
}

impl State {
    fn deliver(&mut self) {
        while !self.reads.is_empty() {
            let Some(bytes) = self.queue.next() else { return };
            let (request, room) = self.reads.pop_front().unwrap();
            self.reply(request, 0, &bytes[..room.min(REPORT)]);
        }
    }

    fn reply(&mut self, request: u32, status: i32, content: &[u8]) {
        self.send(SUBMIT_REPLY, request, status, content.len(), content);
    }

    fn send(&mut self, kind: u32, request: u32, status: i32, length: usize, content: &[u8]) {
        let mut bytes = Vec::with_capacity(48 + content.len());
        for value in [kind, request, 0, 0, 0, status as u32, length as u32] {
            bytes.extend(value.to_be_bytes());
        }
        bytes.resize(48, 0);
        bytes.extend(content);
        // An error shows up right away in the read, which unplugs
        if let Some(cable) = &mut self.cable {
            if cable.write_all(&bytes).is_err() {
                let _ = cable.shutdown(Shutdown::Both);
            }
        }
    }

    fn unplug(&mut self) {
        *self = Self::default();
    }
}

#[derive(Default)]
pub struct Mouse {
    /// Choice made in the Mac settings; without it, Windows sees no mouse
    wanted: AtomicBool,
    state: Mutex<State>,
}

impl Mouse {
    /// Content sent by the Mac: same as the USB report, wheel in 1/120 notches
    pub fn push(&self, content: &[u8]) {
        let Ok(content) = <&[u8; REPORT]>::try_from(content) else { return };
        let mut state = self.state.lock().unwrap();
        if state.ready {
            let part = |index: usize| i16::from_le_bytes([content[1 + index * 2], content[2 + index * 2]]) as i32;
            state.queue.push(content[0] & 0x1f, [part(0), part(1), part(2), part(3)]);
            state.deliver();
        }
    }

    /// The Mac is leaving: no button must stay pressed
    pub fn release(&self) {
        self.push(&[0; REPORT]);
    }

    pub fn is_ready(&self) -> bool {
        self.state.lock().unwrap().ready
    }

    pub fn set_wanted(&self, wanted: bool) {
        let state = self.state.lock().unwrap();
        self.wanted.store(wanted, Ordering::Release);
        if let (false, Some(cable)) = (wanted, &state.cable) {
            // The driver sees the cable go and removes the mouse from Windows
            let _ = cable.shutdown(Shutdown::Both);
        }
    }

    fn is_plugged(&self) -> bool {
        self.state.lock().unwrap().cable.is_some()
    }

    fn serve(&self, mut socket: TcpStream) -> std::io::Result<()> {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut head = [0; 8];
        socket.read_exact(&mut head)?;
        match u16::from_be_bytes([head[2], head[3]]) {
            LIST => {
                let mut answer = answer_head(LIST, 0);
                answer.extend(1u32.to_be_bytes());
                answer.extend(identity());
                answer.extend([3, 0, 0, 0]);
                socket.write_all(&answer)
            }
            IMPORT => {
                let mut bus = [0; 32];
                socket.read_exact(&mut bus)?;
                if bus.split(|byte| *byte == 0).next() != Some(BUS.as_bytes()) {
                    return socket.write_all(&answer_head(IMPORT, NO_DEVICE));
                }
                {
                    let mut state = self.state.lock().unwrap();
                    if !self.wanted.load(Ordering::Acquire) {
                        return socket.write_all(&answer_head(IMPORT, NO_DEVICE));
                    }
                    if state.cable.is_some() {
                        return socket.write_all(&answer_head(IMPORT, BUSY));
                    }
                    socket.write_all(&[answer_head(IMPORT, 0), identity()].concat())?;
                    socket.set_read_timeout(None)?;
                    // A driver that stops reading must not block the relay
                    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
                    state.cable = Some(socket.try_clone()?);
                }
                let result = self.answer_windows(&mut socket);
                self.state.lock().unwrap().unplug();
                log::write("USB mouse: unplugged");
                result
            }
            _ => Ok(()),
        }
    }

    fn answer_windows(&self, socket: &mut TcpStream) -> std::io::Result<()> {
        loop {
            // Turned off on the Mac: stop even if the driver does not hang up by itself
            loop {
                let news = wait_for(socket, false, 100);
                if !self.wanted.load(Ordering::Acquire) {
                    return Ok(());
                }
                if news {
                    break;
                }
            }
            let mut head = [0; 48];
            socket.read_exact(&mut head)?;
            let word = |index: usize| u32::from_be_bytes(head[index * 4..index * 4 + 4].try_into().unwrap());
            let (kind, request, to_pc, endpoint, length) = (word(0), word(1), word(3) == 1, word(4), word(6) as usize);
            match kind {
                SUBMIT => {
                    if length > MAX_TRANSFER {
                        return Err(std::io::ErrorKind::InvalidData.into());
                    }
                    let mut received = vec![0; if to_pc { 0 } else { length }];
                    socket.read_exact(&mut received)?;
                    let mut state = self.state.lock().unwrap();
                    if endpoint == 0 {
                        let setup: [u8; 8] = head[40..48].try_into().unwrap();
                        match control(&setup, &received, &mut state.queue) {
                            Some(content) if to_pc => state.reply(request, 0, &content[..content.len().min(length)]),
                            Some(_) => state.send(SUBMIT_REPLY, request, 0, length, &[]),
                            None => state.reply(request, REFUSED, &[]),
                        }
                    } else if endpoint == 1 && to_pc {
                        if !std::mem::replace(&mut state.ready, true) {
                            log::write("USB mouse: plugged in");
                        }
                        state.reads.push_back((request, length));
                        state.deliver();
                    } else {
                        state.reply(request, REFUSED, &[]);
                    }
                }
                UNLINK => {
                    let mut state = self.state.lock().unwrap();
                    let waiting = state.reads.len();
                    let cancelled = word(5);
                    state.reads.retain(|(read, _)| *read != cancelled);
                    let status = if state.reads.len() < waiting { CANCELLED } else { 0 };
                    state.send(UNLINK_REPLY, request, status, 0, &[]);
                }
                _ => return Err(std::io::ErrorKind::InvalidData.into()),
            }
        }
    }
}

fn answer_head(request: u16, status: u32) -> Vec<u8> {
    [&VERSION.to_be_bytes()[..], &(request & 0xff).to_be_bytes(), &status.to_be_bytes()].concat()
}

fn identity() -> Vec<u8> {
    let mut bytes = vec![0; 256 + 32];
    let path = b"/blackglass/mouse";
    bytes[..path.len()].copy_from_slice(path);
    bytes[256..256 + BUS.len()].copy_from_slice(BUS.as_bytes());
    for value in [DEVICE >> 16, DEVICE & 0xffff, HIGH_SPEED] {
        bytes.extend(value.to_be_bytes());
    }
    for value in [VENDOR, PRODUCT, 0x0100] {
        bytes.extend(value.to_be_bytes());
    }
    bytes.extend([0, 0, 0, 1, 1, 1]);
    bytes
}

/// Windows' questions to the mouse; None to say it does not exist
fn control(setup: &[u8; 8], received: &[u8], queue: &mut Queue) -> Option<Vec<u8>> {
    let [kind, request, index, value, ..] = *setup;
    match (kind, request) {
        (0x80, 6) => match value {
            1 => Some(device_descriptor()),
            2 => Some(configuration_descriptor()),
            3 => string_descriptor(index),
            _ => None,
        },
        (0x81, 6) => match value {
            0x21 => Some(hid_descriptor()),
            0x22 => Some(hid_report()),
            _ => None,
        },
        (0x80 | 0x81 | 0x82, 0) => Some(vec![0, 0]),
        (0x80, 8) => Some(vec![1]),
        (0x81, 10) => Some(vec![0]),
        (0x00, 1 | 3 | 5 | 9) | (0x01, 1 | 3 | 11) | (0x02, 1 | 3) => Some(vec![]),
        // Wheel setting
        (0xa1, 1) if value == 3 => Some(vec![queue.fine_wheel[0] as u8 | (queue.fine_wheel[1] as u8) << 2]),
        (0xa1, 1) if value == 1 => Some(report(queue.buttons, [0; 4]).to_vec()),
        (0x21, 9) if value == 3 => {
            let choice = *received.first()?;
            queue.fine_wheel = [choice & 3 == 1, choice >> 2 & 3 == 1];
            queue.wheel_rest = [0; 2];
            Some(vec![])
        }
        (0xa1, 2 | 3) => Some(vec![0]),
        (0x21, 10 | 11) => Some(vec![]),
        _ => None,
    }
}

fn driver() -> PathBuf {
    std::env::var_os("ProgramFiles").map_or("C:\\Program Files".into(), PathBuf::from).join("USBip").join("usbip.exe")
}

/// Asks the driver to plug in the mouse, with no window and no special rights
fn plug_in() {
    let port = PORT.to_string();
    let result = Command::new(driver())
        .args(["--tcp-port", &port, "attach", "--remote", "127.0.0.1", "--bus-id", BUS, "--once"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match result {
        Ok(output) if output.status.success() => {}
        Ok(output) => log::write(&format!("USB mouse: refused by the driver ({}) {}", output.status, String::from_utf8_lossy(&output.stderr).trim())),
        Err(error) => log::write(&format!("USB mouse: cannot run the driver ({error})")),
    }
}

pub fn start(hub: Arc<Hub>) {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, PORT)) {
        Ok(listener) => listener,
        Err(error) => return log::write(&format!("USB mouse unavailable: {error}")),
    };
    let server = hub.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let hub = server.clone();
            std::thread::spawn(move || hub.mouse.serve(socket));
        }
    });

    // Plugged in if the Mac asks for it, unplugged once it is really gone
    std::thread::spawn(move || {
        let mut tried: Option<Instant> = None;
        let mut seen = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if hub.connected.load(Ordering::Acquire) > 0 {
                seen = Instant::now();
            } else if seen.elapsed() > GONE && hub.mouse.wanted.load(Ordering::Acquire) {
                hub.mouse.set_wanted(false);
            }
            let missing = hub.mouse.wanted.load(Ordering::Acquire) && !hub.mouse.is_plugged();
            if missing && tried.is_none_or(|when| when.elapsed() > RETRY) && !cfg!(feature = "trial") && driver().exists() {
                plug_in();
                tried = Some(Instant::now());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(buttons: u8, moves: [i16; 4]) -> Vec<u8> {
        report(buttons, moves.map(i32::from)).to_vec()
    }

    #[test]
    fn report_matches_its_description() {
        let (bytes, mut at, mut size, mut count, mut input, mut feature, mut depth) = (hid_report(), 0, 0u32, 0u32, 0, 0, 0);
        while at < bytes.len() {
            let head = bytes[at];
            let length = [0, 1, 2, 4][(head & 3) as usize];
            let value = bytes[at + 1..at + 1 + length].first().copied().unwrap_or(0) as u32;
            match head & 0xfc {
                0x74 => size = value,
                0x94 => count = value,
                0x80 => input += size * count,
                0xb0 => feature += size * count,
                0xa0 => depth += 1,
                0xc0 => depth -= 1,
                _ => {}
            }
            at += 1 + length;
        }
        assert_eq!((at, input, feature, depth), (bytes.len(), REPORT as u32 * 8, 8, 0));
        assert_eq!(configuration_descriptor().len(), configuration_descriptor()[2] as usize);
        assert_eq!(identity().len(), 312);
    }

    #[test]
    fn clicks_keep_their_place() {
        let mut queue = Queue::default();
        queue.push(0, [5, 0, 0, 0]);
        queue.push(0, [5, 1, 0, 0]);
        queue.push(1, [0; 4]);
        queue.push(1, [3, 0, 0, 0]);
        queue.push(1, [4, 0, 0, 0]);
        queue.push(0, [0; 4]);
        queue.push(0, [0; 4]);
        let sent: Vec<_> = std::iter::from_fn(|| queue.next()).collect();
        assert_eq!(sent, [report(0, [10, 1, 0, 0]), report(1, [0; 4]), report(1, [7, 0, 0, 0]), report(0, [0; 4])]);
    }

    #[test]
    fn nothing_is_lost_in_big_moves_or_small_scrolls() {
        let mut queue = Queue::default();
        for _ in 0..3 {
            queue.push(0, [30000, -30000, 50, 0]);
        }
        let sent: Vec<_> = std::iter::from_fn(|| queue.next()).collect();
        let sum = |axis: usize| sent.iter().map(|bytes| i16::from_le_bytes([bytes[1 + axis * 2], bytes[2 + axis * 2]]) as i32).sum::<i32>();
        assert_eq!((sum(0), sum(1), sum(2)), (90000, -90000, 1));
        queue.fine_wheel = [true; 2];
        queue.push(0, [0, 0, -7, 0]);
        assert_eq!(queue.next(), Some(report(0, [0, 0, -7, 0])));
    }

    /// Plays the driver's part, from discovering the mouse to unplugging it
    #[test]
    fn windows_side_conversation() {
        let hub = Arc::new(Hub::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = hub.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let hub = server.clone();
                std::thread::spawn(move || hub.mouse.serve(socket));
            }
        });
        let import = || {
            let mut socket = TcpStream::connect(address).unwrap();
            socket.set_nodelay(true).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut ask = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
            ask.extend(b"1-1");
            ask.resize(40, 0);
            socket.write_all(&ask).unwrap();
            let mut head = [0; 8];
            socket.read_exact(&mut head).unwrap();
            (socket, head)
        };
        assert_eq!(import().1[7], NO_DEVICE as u8, "nothing to plug in until the Mac has asked");
        hub.mouse.set_wanted(true);
        let (mut socket, head) = import();
        assert_eq!(head, [0x01, 0x11, 0, 3, 0, 0, 0, 0]);
        socket.read_exact(&mut [0; 312]).unwrap();
        assert_eq!(import().1[7], BUSY as u8);

        fn ask(socket: &mut TcpStream, words: [u32; 10], setup: [u8; 8], data: &[u8]) {
            let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
            bytes.extend(setup);
            bytes.extend(data);
            socket.write_all(&bytes).unwrap();
        }
        fn hear(socket: &mut TcpStream) -> (u32, u32, i32, Vec<u8>) {
            let mut head = [0; 48];
            socket.read_exact(&mut head).unwrap();
            let word = |index: usize| u32::from_be_bytes(head[index * 4..index * 4 + 4].try_into().unwrap());
            let mut content = vec![0; if word(0) == SUBMIT_REPLY { word(6) as usize } else { 0 }];
            socket.read_exact(&mut content).unwrap();
            (word(0), word(1), word(5) as i32, content)
        }
        let submit = |request, to_pc, endpoint, length| [SUBMIT, request, DEVICE, to_pc, endpoint, 0, length, 0, 0, 0];

        ask(&mut socket, submit(1, 1, 0, 18), [0x80, 6, 0, 1, 0, 0, 18, 0], &[]);
        assert_eq!(hear(&mut socket), (SUBMIT_REPLY, 1, 0, device_descriptor()));
        ask(&mut socket, submit(2, 1, 0, 9), [0x80, 6, 0, 2, 0, 0, 9, 0], &[]);
        assert_eq!(hear(&mut socket).3, configuration_descriptor()[..9]);
        ask(&mut socket, submit(3, 1, 0, 500), [0x81, 6, 0, 0x22, 0, 0, 0xf4, 1], &[]);
        assert_eq!(hear(&mut socket).3, hid_report());
        ask(&mut socket, submit(4, 1, 0, 10), [0x80, 6, 0, 6, 0, 0, 10, 0], &[]);
        assert_eq!(hear(&mut socket).2, REFUSED);
        assert!(!hub.mouse.is_ready());

        for request in 5..8 {
            ask(&mut socket, submit(request, 1, 1, 16), [0; 8], &[]);
        }
        ask(&mut socket, [UNLINK, 8, DEVICE, 0, 0, 5, 0, 0, 0, 0], [0; 8], &[]);
        assert_eq!(hear(&mut socket), (UNLINK_REPLY, 8, CANCELLED, vec![]));
        assert!(hub.mouse.is_ready());
        hub.mouse.push(&message(0, [12, -3, 0, 0]));
        assert_eq!(hear(&mut socket), (SUBMIT_REPLY, 6, 0, message(0, [12, -3, 0, 0])));
        hub.mouse.push(&message(1, [0; 4]));
        assert_eq!(hear(&mut socket), (SUBMIT_REPLY, 7, 0, message(1, [0; 4])));

        // Fine wheel requested by Windows (the reply has no content), then the Mac leaves
        ask(&mut socket, [SUBMIT, 9, DEVICE, 0, 0, 0, 1, 0, 0, 0], [0x21, 9, 0, 3, 0, 0, 1, 0], &[5]);
        let mut head = [0; 48];
        socket.read_exact(&mut head).unwrap();
        assert_eq!(head[..8], [0, 0, 0, 3, 0, 0, 0, 9]);
        hub.mouse.push(&message(1, [0, 0, 7, 0]));
        hub.mouse.release();
        for (request, expected) in [(10, message(1, [0, 0, 7, 0])), (11, message(0, [0; 4]))] {
            ask(&mut socket, submit(request, 1, 1, 16), [0; 8], &[]);
            assert_eq!(hear(&mut socket).3, expected);
        }

        drop(socket);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!hub.mouse.is_ready() && !hub.mouse.is_plugged());
        let (mut socket, head) = import();
        assert_eq!(head[7], 0);
        socket.read_exact(&mut [0; 312]).unwrap();

        // Turned off in the settings: the cable is pulled right away
        hub.mouse.set_wanted(false);
        assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!hub.mouse.is_plugged());
        assert_eq!(import().1[7], NO_DEVICE as u8);
    }
}
