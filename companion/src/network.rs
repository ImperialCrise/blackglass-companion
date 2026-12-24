use crate::protocol::*;
use crate::clipboard::{self, Clip};
use crate::music::Order;
use crate::news::{Told, Wish};
use crate::{files, leaving, log, outbox, Hub};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, ServerConnection, SignatureScheme};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, POLLWRNORM, SOCKET, WSAPOLLFD};

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
const SILENCE_LIMIT: Duration = Duration::from_secs(6);
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const STEP_MS: i32 = 8;
const MAX_WAITING: usize = 4;

static WAITING: AtomicUsize = AtomicUsize::new(0);

pub fn identity_folder() -> PathBuf {
    #[cfg(feature = "trial")]
    return std::env::var_os("BLACKGLASS_COMPANION_TEST").expect("BLACKGLASS_COMPANION_TEST").into();
    #[cfg(not(feature = "trial"))]
    return std::env::var_os("ProgramData").map_or("C:\\ProgramData".into(), PathBuf::from).join("Blackglass Companion");
}

pub fn paired_devices_file() -> PathBuf {
    #[cfg(feature = "trial")]
    return identity_folder().join("sunshine_state.json");
    #[cfg(not(feature = "trial"))]
    return crate::install::sunshine_folder().join("config").join("sunshine_state.json");
}

/// Certificates of the devices paired and enabled in Sunshine
fn paired_certificates(state: &str) -> Vec<CertificateDer<'static>> {
    let Ok(state) = serde_json::from_str::<serde_json::Value>(state) else {
        return Vec::new();
    };
    let devices = state["root"]["named_devices"].as_array().cloned().unwrap_or_default();
    devices
        .iter()
        .filter(|device| device["enabled"].as_bool() == Some(true) || device["enabled"].as_str() == Some("true"))
        .filter_map(|device| CertificateDer::from_pem_slice(device["cert"].as_str()?.as_bytes()).ok())
        .collect()
}

/// Only accepts paired devices. The list is reread on each connection:
/// removing a device in Sunshine also closes the relay to it.
#[derive(Debug)]
struct PairedOnly {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for PairedOnly {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(&self, certificate: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: UnixTime) -> Result<ClientCertVerified, Error> {
        let state = std::fs::read_to_string(paired_devices_file()).unwrap_or_default();
        if paired_certificates(&state).iter().any(|known| known == certificate) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn tls_config() -> Result<Arc<ServerConfig>, Box<dyn std::error::Error>> {
    let folder = identity_folder();
    let certificate = CertificateDer::from_pem_file(folder.join("companion.crt"))?;
    let key = PrivateKeyDer::from_pem_file(folder.join("companion.key"))?;
    #[allow(deprecated)] // no post-quantum exchange: this is a local network, and the other engine requires more tools
    let provider = Arc::new(ring::default_provider());
    let verifier = PairedOnly { algorithms: provider.signature_verification_algorithms };
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(vec![certificate], key)?;
    // Without session resumption, every connection goes through full verification again
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Home network or WireGuard tunnel, never the Internet directly
fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_private(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.segments()[0] & 0xffc0 == 0xfe80 || v6.segments()[0] & 0xfe00 == 0xfc00,
        },
    }
}

pub fn serve(hub: Arc<Hub>, video: SyncSender<Vec<u8>>) -> Result<(), Box<dyn std::error::Error>> {
    let config = tls_config()?;
    let address = if cfg!(feature = "trial") { [127, 0, 0, 1] } else { [0, 0, 0, 0] };
    let listener = TcpListener::bind(SocketAddr::from((address, PORT)))?;
    log::write("Relay ready");

    for socket in listener.incoming() {
        let Ok(socket) = socket else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let Ok(peer) = socket.peer_addr() else { continue };
        if !is_private(peer.ip()) || WAITING.load(Ordering::Acquire) >= MAX_WAITING {
            continue;
        }
        WAITING.fetch_add(1, Ordering::AcqRel);
        let (hub, video, config) = (hub.clone(), video.clone(), config.clone());
        std::thread::spawn(move || {
            if let Err(error) = converse(socket, config, &hub, &video, Waiting) {
                log::write(&format!("Connection from {} closed: {error}", peer.ip()));
            }
        });
    }
    Ok(())
}

/// Slot taken until the device has proven its identity
struct Waiting;
impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Waits for the socket to have news, at most `milliseconds`. With a timeout set on the socket
/// itself (SO_RCVTIMEO), Windows sometimes answers "error 997" instead of "nothing received".
/// False if the time ran out with nothing.
pub fn wait_for(socket: &TcpStream, writing: bool, milliseconds: i32) -> bool {
    let events = if writing { POLLRDNORM | POLLWRNORM } else { POLLRDNORM };
    let mut state = WSAPOLLFD { fd: SOCKET(socket.as_raw_socket() as usize), events, revents: Default::default() };
    // An error here shows up right away in the read that follows
    let count = unsafe { WSAPoll(&mut state, 1, milliseconds) };
    if count < 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    count != 0
}

/// Encrypted connection, read in small steps so that it can also write
struct Link {
    socket: TcpStream,
    tls: ServerConnection,
    parser: Parser,
    started: Instant,
    heard: Instant,
    written: Instant,
}

impl Link {
    fn new(socket: TcpStream, config: Arc<ServerConfig>) -> Result<Self, Failure> {
        socket.set_nodelay(true)?;
        socket.set_nonblocking(true)?;
        let now = Instant::now();
        Ok(Self { socket, tls: ServerConnection::new(config)?, parser: Parser::default(), started: now, heard: now, written: now })
    }

    /// Messages received since last time; None once the Mac has hung up
    fn poll(&mut self) -> Result<Option<Vec<Message>>, Failure> {
        if !self.tls.wants_write() {
            self.written = Instant::now();
        }
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.socket) {
                Ok(_) => self.written = Instant::now(),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        if self.written.elapsed() > WRITE_LIMIT {
            return Err("the Mac stopped reading".into());
        }
        wait_for(&self.socket, self.tls.wants_write(), STEP_MS);
        match self.tls.read_tls(&mut self.socket) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                if let Err(error) = self.tls.process_new_packets() {
                    let _ = self.tls.write_tls(&mut self.socket); // tells the Mac why it is refused
                    return Err(error.into());
                }
                self.heard = Instant::now();
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if self.heard.elapsed() > SILENCE_LIMIT {
            return Err("no more news from the Mac".into());
        }

        let mut messages = Vec::new();
        let mut bytes = [0u8; 16 * 1024];
        while !self.tls.is_handshaking() {
            match self.tls.reader().read(&mut bytes) {
                Ok(0) => return Ok(None),
                Ok(count) => self.parser.push(&bytes[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        while let Some(message) = self.parser.next()? {
            messages.push(message);
        }
        Ok(Some(messages))
    }

    fn send(&mut self, kind: u8, content: &[u8]) -> Result<(), Failure> {
        Ok(self.tls.writer().write_all(&encode(kind, content))?)
    }
}

type Failure = Box<dyn std::error::Error>;

fn converse(socket: TcpStream, config: Arc<ServerConfig>, hub: &Arc<Hub>, video: &SyncSender<Vec<u8>>, waiting: Waiting) -> Result<(), Failure> {
    let mut link = Link::new(socket, config)?;
    loop {
        let Some(messages) = link.poll()? else { return Ok(()) };
        let mut messages = messages.into_iter();
        if let Some(hello) = messages.next() {
            if hello.kind != HELLO || hello.content.first() != Some(&VERSION) {
                return Err("version mismatch between the Mac and the PC".into());
            }
            drop(waiting);
            let rest = messages.collect();
            return match hello.content.get(1) {
                Some(&ROLE_LIVE) => live(link, rest, hub, video),
                Some(&ROLE_FILES) => receive_files(link, rest),
                Some(&ROLE_MOUSE) => receive_mouse(link, rest, hub),
                Some(&ROLE_CLIPBOARD) => share_clipboard(link, rest, hub),
                Some(&ROLE_OUTBOX) => send_files(link, rest, hub),
                _ => Err("unknown role".into()),
            };
        }
        if link.started.elapsed() > HANDSHAKE_LIMIT {
            return Err("no hello".into());
        }
    }
}

fn receive_files(mut link: Link, mut messages: Vec<Message>) -> Result<(), Failure> {
    let mut receiver = files::Receiver::new()?;
    loop {
        for message in &messages {
            match receiver.handle(message) {
                Ok(true) => link.send(FILE_RESULT, &[1])?,
                Ok(false) => {}
                Err(error) => {
                    link.send(FILE_RESULT, &[0])?;
                    link.poll()?;
                    return Err(error);
                }
            }
        }
        match link.poll()? {
            Some(next) => messages = next,
            None => return Ok(()),
        }
    }
}

const FILE_CHUNK: usize = 60 * 1024;
/// The Mac closes the file, then answers
const FILE_ANSWER: Duration = Duration::from_secs(30);

/// One after the other, until nothing is left
fn send_files(mut link: Link, mut messages: Vec<Message>, hub: &Hub) -> Result<(), Failure> {
    link.tls.set_buffer_limit(Some(1024 * 1024));
    while let Some(path) = hub.outbox.next() {
        let Ok(mut file) = outbox::open(&path) else {
            hub.outbox.refuse(&path);
            continue;
        };
        let size = file.metadata()?.len();
        let mut head = size.to_le_bytes().to_vec();
        head.push(0);
        head.extend(path.file_name().unwrap_or_default().to_string_lossy().as_bytes());
        link.send(FILE_BEGIN, &head)?;

        let (mut left, mut ended, mut bytes) = (size, None::<Instant>, vec![0; FILE_CHUNK]);
        let received = 'file: loop {
            for message in messages.drain(..) {
                if message.kind == FILE_RESULT {
                    break 'file message.content == [1];
                }
            }
            if ended.is_some_and(|when| when.elapsed() > FILE_ANSWER) {
                return Err("the Mac did not confirm the file".into());
            }
            // The Mac says nothing while it receives: WRITE_LIMIT and FILE_ANSWER watch it instead
            link.heard = Instant::now();
            for _ in 0..8 {
                if ended.is_some() {
                    break;
                }
                if left == 0 {
                    link.send(FILE_END, &[])?;
                    ended = Some(Instant::now());
                    break;
                }
                let count = file.read(&mut bytes[..FILE_CHUNK.min(left as usize)])?;
                if count == 0 {
                    return Err("the file became shorter".into());
                }
                left -= count as u64;
                link.send(FILE_DATA, &bytes[..count])?;
            }
            // Everything must leave before reading more of the file
            loop {
                match link.poll()? {
                    Some(next) => messages.extend(next),
                    None => return Err("the Mac hung up".into()),
                }
                if !link.tls.wants_write() {
                    break;
                }
            }
        };
        drop(file);
        if received {
            if let Err(error) = hub.outbox.sent(&path) {
                log::write(&format!("To Mac, putting away: {error}"));
            }
        } else {
            hub.outbox.refuse(&path);
        }
    }
    Ok(())
}

const CLIP_CHUNK: usize = 60 * 1024;
/// Lets an application that fills the clipboard in several steps finish
const CLIP_SETTLE: Duration = Duration::from_millis(40);

fn share_clipboard(mut link: Link, mut messages: Vec<Message>, hub: &Hub) -> Result<(), Failure> {
    let session = hub.clipboard_session.fetch_add(1, Ordering::AcqRel) + 1;
    link.tls.set_buffer_limit(Some(1024 * 1024));
    // What was copied before the connection stays on the PC
    let mut seen = clipboard::sequence();
    let mut changed: Option<Instant> = None;
    let mut incoming: Option<(u8, usize, Vec<u8>)> = None;
    let mut outgoing: std::collections::VecDeque<Vec<u8>> = Default::default();
    loop {
        if hub.clipboard_session.load(Ordering::Acquire) != session {
            return Ok(());
        }
        for message in messages.drain(..) {
            match message.kind {
                CLIP_BEGIN if message.content.len() == 5 => {
                    let size = u32::from_le_bytes(message.content[1..].try_into()?) as usize;
                    if size > clipboard::MAX_CLIP {
                        return Err("clipboard too big".into());
                    }
                    incoming = Some((message.content[0], size, Vec::new()));
                }
                CLIP_DATA => {
                    let (kind, size, mut bytes) = incoming.take().ok_or("stray clipboard chunk")?;
                    bytes.extend(message.content);
                    if bytes.len() < size {
                        incoming = Some((kind, size, bytes));
                    } else if bytes.len() > size {
                        return Err("clipboard bigger than announced".into());
                    } else {
                        let clip = Clip::from_bytes(kind, bytes)?;
                        if let Err(error) = clipboard::write(&clip) {
                            log::write(&format!("Clipboard: {error}"));
                        }
                        #[cfg(feature = "trial")]
                        clipboard::echo(&clip);
                    }
                }
                _ => {}
            }
        }

        let now = clipboard::sequence();
        if now != seen {
            seen = now;
            changed = (!clipboard::is_ours(now)).then(Instant::now);
        }
        if changed.is_some_and(|when| when.elapsed() >= CLIP_SETTLE) {
            changed = None;
            // Held by another application: the next copy will get through
            if let Ok(Some(clip)) = clipboard::read() {
                // A send that has started must finish, or the Mac would mix the two up
                let (kind, bytes) = clip.into_bytes();
                let mut head = vec![kind];
                head.extend((bytes.len() as u32).to_le_bytes());
                outgoing.push_back(encode(CLIP_BEGIN, &head));
                outgoing.extend(bytes.chunks(CLIP_CHUNK).map(|chunk| encode(CLIP_DATA, chunk)));
            }
        }
        if !link.tls.wants_write() {
            for bytes in outgoing.drain(..outgoing.len().min(8)) {
                link.tls.writer().write_all(&bytes)?;
            }
        }

        match link.poll()? {
            Some(next) => messages = next,
            None => return Ok(()),
        }
    }
}

fn receive_mouse(mut link: Link, mut messages: Vec<Message>, hub: &Hub) -> Result<(), Failure> {
    let session = hub.mouse_session.fetch_add(1, Ordering::AcqRel) + 1;
    let result = loop {
        if hub.mouse_session.load(Ordering::Acquire) != session {
            return Ok(()); // a newer connection holds the mouse
        }
        for message in messages.iter().filter(|message| message.kind == MOUSE) {
            hub.mouse.push(&message.content);
        }
        match link.poll() {
            Ok(Some(next)) => messages = next,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    hub.mouse.release();
    result
}

fn live(mut link: Link, mut messages: Vec<Message>, hub: &Arc<Hub>, video: &SyncSender<Vec<u8>>) -> Result<(), Failure> {
    let session = hub.session.fetch_add(1, Ordering::AcqRel) + 1;
    hub.sound.lock().unwrap().clear();
    hub.cursor_on_mac.store(false, Ordering::Release);
    hub.news.reset();
    let name = link.tls.peer_certificates().and_then(|chain| crate::sunshine::mac_name(chain.first()?.as_ref()));
    *hub.mac_name.lock().unwrap() = name.unwrap_or("Mac".into());
    log::write("Mac connected");
    hub.connected.fetch_add(1, Ordering::AcqRel);
    let mut goodbye = false;
    let result = exchange(&mut link, &mut messages, hub, video, session, &mut goodbye);
    hub.connected.fetch_sub(1, Ordering::AcqRel);
    if hub.session.load(Ordering::Acquire) == session {
        if hub.news.wants(Wish::Lock) {
            leaving::lock_soon(hub.clone(), goodbye);
        }
        hub.news.reset();
        // Nobody took over: the cursor comes back into the picture
        hub.cursor_on_mac.store(false, Ordering::Release);
    }
    log::write("Mac disconnected");
    result
}

fn exchange(link: &mut Link, messages: &mut Vec<Message>, hub: &Hub, video: &SyncSender<Vec<u8>>, session: u64, goodbye: &mut bool) -> Result<(), Failure> {
    let mut told: Option<(u8, bool, u8, Instant)> = None;
    let mut shape = None;
    let mut news = Told::default();
    link.tls.set_buffer_limit(Some(1024 * 1024));
    loop {
        for message in messages.drain(..) {
            match message.kind {
                SOUND if hub.mic_wanted.load(Ordering::Acquire) => hub.sound.lock().unwrap().push(&message.content),
                VIDEO if hub.camera_wanted.load(Ordering::Acquire) => {
                    if video.try_send(message.content).is_err() {
                        // Decoder lagging: start again from a full frame
                        hub.keyframe_wanted.store(true, Ordering::Release);
                    }
                }
                CURSOR_MODE => {
                    shape = None;
                    hub.cursor_on_mac.store(message.content == [1], Ordering::Release);
                }
                ASK => {
                    let asked: serde_json::Value = serde_json::from_slice(&message.content).unwrap_or_default();
                    if asked["wishes"].is_object() {
                        hub.news.set_wishes(&asked["wishes"]);
                    }
                    if let Some(order) = asked["music"].as_str().and_then(Order::from_name) {
                        hub.orders.give(order);
                    }
                    *goodbye |= asked["goodbye"] == true;
                }
                USB_MOUSE_WANTED => hub.mouse.set_wanted(message.content == [1]),
                _ => {}
            }
        }
        if hub.session.load(Ordering::Acquire) != session {
            return Err("replaced by a newer connection".into());
        }

        let wanted = hub.mic_wanted.load(Ordering::Acquire) as u8 * WANTS_MIC + hub.camera_wanted.load(Ordering::Acquire) as u8 * WANTS_CAMERA;
        let mouse = hub.mouse.is_ready();
        let state = HAS_CLIPBOARD | if hub.playing.load(Ordering::Acquire) { IN_GAME } else { 0 } | if hub.make_room.load(Ordering::Acquire) { MAKE_ROOM } else { 0 };
        if told.is_none_or(|(last, last_mouse, last_state, when)| {
            (last, last_mouse, last_state) != (wanted, mouse, state) || when.elapsed() > Duration::from_secs(1)
        }) {
            link.send(MIC_APP, hub.mic_app.lock().unwrap().as_bytes())?;
            link.send(WANTED, &[wanted])?;
            link.send(USB_MOUSE, &[mouse as u8])?;
            link.send(PC_STATE, &[state])?;
            told = Some((wanted, mouse, state, Instant::now()));
        }
        for text in hub.news.take(&mut news) {
            link.send(NEWS, text.as_bytes())?;
        }
        if hub.keyframe_wanted.swap(false, Ordering::AcqRel) {
            link.send(KEYFRAME, &[])?;
        }
        if hub.cursor_on_mac.load(Ordering::Acquire) {
            let current = hub.cursor_shape.load(Ordering::Acquire);
            if shape.replace(current) != Some(current) {
                link.send(CURSOR, &[current])?;
            }
        }

        match link.poll()? {
            Some(next) => *messages = next,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_enabled_devices_are_trusted() {
        let pem = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let device = |enabled: serde_json::Value| serde_json::json!({ "cert": pem, "enabled": enabled });
        let state = |devices: Vec<serde_json::Value>| serde_json::json!({ "root": { "named_devices": devices } }).to_string();
        assert_eq!(paired_certificates(&state(vec![device(true.into())])).len(), 1);
        assert_eq!(paired_certificates(&state(vec![device("true".into())])).len(), 1);
        assert_eq!(paired_certificates(&state(vec![device(false.into()), device("false".into()), device(serde_json::Value::Null)])).len(), 0);
        assert_eq!(paired_certificates("").len(), 0);
    }

    /// Sixteen links in parallel, with sends that often land right at the end of the wait
    fn soak(prepare: fn(&TcpStream), read: fn(&mut TcpStream, &mut [u8]) -> std::io::Result<usize>) -> (u64, u64, Vec<String>) {
        let results: Vec<_> = (0..16u64)
            .map(|index| {
                std::thread::spawn(move || {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                    sender.set_nodelay(true).unwrap();
                    let (mut receiver, _) = listener.accept().unwrap();
                    prepare(&receiver);
                    let writer = std::thread::spawn(move || {
                        let (start, mut sent) = (Instant::now(), 0u64);
                        while start.elapsed() < Duration::from_secs(20) {
                            let pause = Instant::now();
                            let target = Duration::from_micros(7000 + (sent * 7919 + index * 613) % 9500);
                            while pause.elapsed() < target {
                                std::thread::sleep(Duration::from_micros(300));
                            }
                            sender.write_all(&[sent as u8]).unwrap();
                            sent += 1;
                        }
                        sent
                    });
                    let (mut received, mut errors, mut bytes) = (0u64, Vec::new(), [0u8; 64]);
                    loop {
                        match read(&mut receiver, &mut bytes) {
                            Ok(0) => break,
                            Ok(count) => {
                                for byte in &bytes[..count] {
                                    if *byte != received as u8 {
                                        errors.push(format!("byte {received} lost or damaged"));
                                        received = *byte as u64;
                                    }
                                    received += 1;
                                }
                            }
                            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                            Err(error) => errors.push(error.to_string()),
                        }
                    }
                    (writer.join().unwrap(), received, errors)
                })
            })
            .collect();
        results.into_iter().map(|thread| thread.join().unwrap()).fold((0, 0, Vec::new()), |mut total, (sent, received, errors)| {
            total.2.extend(errors);
            (total.0 + sent, total.1 + received, total.2)
        })
    }

    #[test]
    fn waiting_never_breaks_the_link() {
        let (sent, received, errors) = soak(
            |socket| socket.set_nonblocking(true).unwrap(),
            |socket, bytes| {
                wait_for(socket, false, STEP_MS);
                socket.read(bytes)
            },
        );
        println!("{received} messages out of {sent}, {} errors", errors.len());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(sent, received);
    }

    /// The old method, to see error 997: cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn socket_timeout_comparison() {
        let (sent, received, errors) = soak(|socket| socket.set_read_timeout(Some(Duration::from_millis(8))).unwrap(), |socket, bytes| socket.read(bytes));
        println!("old method: {received} messages out of {sent}, {} errors, {:?}", errors.len(), errors.first());
    }

    #[test]
    fn internet_is_refused() {
        for (address, expected) in [("192.168.1.30", true), ("192.168.27.10", true), ("127.0.0.1", true), ("8.8.8.8", false), ("::ffff:8.8.8.8", false), ("2606:4700::1", false), ("fe80::1", true)] {
            assert_eq!(is_private(address.parse().unwrap()), expected, "{address}");
        }
    }
}
