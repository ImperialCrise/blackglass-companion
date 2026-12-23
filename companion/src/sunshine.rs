//! Talks to Sunshine through its own local page, so that nobody has to open that page.
//! The access is kept encrypted for this Windows account, and only ever sent to the Sunshine of this PC:
//! its certificate is compared with the one noted down during the installation.

use crate::install::sunshine_folder;
use crate::network::{identity_folder, paired_devices_file, wait_for};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde_json::{json, Value};
use std::io::{Error, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

type Failure = Box<dyn std::error::Error + Send + Sync>;

const CONNECT_LIMIT: Duration = Duration::from_secs(2);
const ANSWER_LIMIT_MS: i32 = 15_000;
const MAX_ANSWER: u64 = 1024 * 1024;
/// Copy of Sunshine's certificate, which only an administrator can change
pub const CERTIFICATE: &str = "sunshine.crt";

#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    pub user: String,
    pub password: String,
    /// Created by us: the user does not know it
    pub managed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mac {
    pub id: String,
    pub name: String,
}

/// A Mac waiting for its four digits. `id` is empty with the versions of Sunshine that do not name it.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub id: String,
    pub name: String,
}

#[derive(Debug, PartialEq)]
pub enum Answer<T> {
    Ok(T),
    /// The access is missing or no longer right
    Refused,
}

fn access_file() -> Option<PathBuf> {
    #[cfg(feature = "trial")]
    return Some(identity_folder().join("access"));
    #[cfg(not(feature = "trial"))]
    return std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Blackglass Companion").join("access"));
}

fn sealed(bytes: &[u8], open: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if open {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output).ok()?;
        } else {
            CryptProtectData(&input, w!("Blackglass Companion"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output).ok()?;
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Some(result)
    }
}

pub fn saved_access() -> Option<Access> {
    let value: Value = serde_json::from_slice(&sealed(&std::fs::read(access_file()?).ok()?, true)?).ok()?;
    Some(Access { user: value["user"].as_str()?.into(), password: value["password"].as_str()?.into(), managed: value["managed"] == true })
}

pub fn save_access(access: &Access) -> Result<(), Failure> {
    let text = json!({ "user": access.user, "password": access.password, "managed": access.managed }).to_string();
    let path = access_file().ok_or("no user folder")?;
    std::fs::create_dir_all(path.parent().ok_or("no user folder")?)?;
    Ok(std::fs::write(path, sealed(text.as_bytes(), false).ok_or("encryption")?)?)
}

fn state_file() -> Value {
    std::fs::read(paired_devices_file()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().chars().filter(|letter| !letter.is_control()).take(40).collect()
}

pub fn allowed_macs() -> Vec<Mac> {
    macs_in(&state_file())
}

fn macs_in(state: &Value) -> Vec<Mac> {
    let devices = state["root"]["named_devices"].as_array().cloned().unwrap_or_default();
    devices.iter().map(|device| Mac { id: text(&device["uuid"]), name: Some(text(&device["name"])).filter(|name| !name.is_empty()).unwrap_or("Mac".into()) }).collect()
}

/// Name given to the device that holds this certificate
pub fn mac_name(certificate: &[u8]) -> Option<String> {
    let state = state_file();
    let devices = state["root"]["named_devices"].as_array()?;
    let known = devices.iter().find(|device| {
        device["cert"].as_str().and_then(|pem| CertificateDer::from_pem_slice(pem.as_bytes()).ok()).is_some_and(|known| known.as_ref() == certificate)
    })?;
    Some(text(&known["name"])).filter(|name| !name.is_empty())
}

pub fn is_installed() -> bool {
    cfg!(feature = "trial") || sunshine_folder().join("sunshine.exe").exists()
}

/// The page listens one port above the main one
fn page_port() -> u16 {
    #[cfg(feature = "trial")]
    if let Some(port) = std::env::var("BLACKGLASS_COMPANION_TEST_PAGE").ok().and_then(|port| port.parse().ok()) {
        return port;
    }
    let settings = std::fs::read_to_string(sunshine_folder().join("config").join("sunshine.conf")).unwrap_or_default();
    setting(&settings, "port").and_then(|port| port.parse::<u16>().ok()).unwrap_or(47989).saturating_add(1)
}

pub fn setting<'a>(settings: &'a str, name: &str) -> Option<&'a str> {
    settings.lines().filter_map(|line| line.split_once('=')).find(|(key, _)| key.trim() == name).map(|(_, value)| value.trim())
}

pub fn page_address() -> String {
    format!("https://localhost:{}", page_port())
}

#[derive(Debug)]
struct OnlySunshine {
    known: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for OnlySunshine {
    fn verify_server_cert(&self, certificate: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        if *certificate == self.known {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], certificate: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A read that gives up: see wait_for() for why the socket has no timeout of its own
struct Patient(TcpStream);
impl Read for Patient {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if !wait_for(&self.0, false, ANSWER_LIMIT_MS) {
            return Err(Error::new(ErrorKind::TimedOut, "Sunshine does not answer"));
        }
        self.0.read(bytes)
    }
}
impl Write for Patient {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    for group in bytes.chunks(3) {
        let number = group.iter().enumerate().fold(0u32, |sum, (i, byte)| sum | (*byte as u32) << (16 - 8 * i));
        for i in 0..4 {
            result.push(if i <= group.len() { LETTERS[(number >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    result
}

fn call(method: &str, path: &str, body: Option<&Value>, access: Option<&Access>) -> Result<(u16, Value), Failure> {
    let known = CertificateDer::from_pem_file(identity_folder().join(CERTIFICATE)).map_err(|error| format!("Sunshine's certificate: {error}"))?;
    #[allow(deprecated)] // same choice as in network.rs, and this never leaves the PC
    let provider = Arc::new(ring::default_provider());
    let verifier = OnlySunshine { known, algorithms: provider.signature_verification_algorithms };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    let port = page_port();
    let socket = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), CONNECT_LIMIT)?;
    let mut tls = ClientConnection::new(Arc::new(config), "localhost".try_into()?)?;
    let mut socket = Patient(socket);
    let mut stream = rustls::Stream::new(&mut tls, &mut socket);

    let body = body.map(Value::to_string).unwrap_or_default();
    // Sunshine only accepts changes that come from its own page
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: https://localhost:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n", body.len());
    if let Some(access) = access {
        request += &format!("Authorization: Basic {}\r\n", base64(format!("{}:{}", access.user, access.password).as_bytes()));
    }
    request += "\r\n";
    request += &body;
    stream.write_all(request.as_bytes())?;

    let mut answer = Vec::new();
    match stream.take(MAX_ANSWER).read_to_end(&mut answer) {
        // Sunshine closes without saying goodbye
        Err(error) if error.kind() != ErrorKind::UnexpectedEof => return Err(error.into()),
        _ => {}
    }
    parse(&answer)
}

fn parse(answer: &[u8]) -> Result<(u16, Value), Failure> {
    let split = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").ok_or("incomplete answer from Sunshine")?;
    let head = String::from_utf8_lossy(&answer[..split]);
    let status = head.split(' ').nth(1).and_then(|code| code.parse().ok()).ok_or("unknown answer from Sunshine")?;
    let mut body = &answer[split + 4..];
    let mut whole = Vec::new();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        while let Some(end) = body.windows(2).position(|bytes| bytes == b"\r\n") {
            let size = usize::from_str_radix(std::str::from_utf8(&body[..end])?.trim(), 16)?;
            let chunk = body.get(end + 2..end + 2 + size).ok_or("incomplete answer from Sunshine")?;
            if size == 0 {
                break;
            }
            whole.extend(chunk);
            body = body.get(end + 4 + size..).unwrap_or_default();
        }
        body = &whole;
    }
    Ok((status, serde_json::from_slice(body).unwrap_or_default()))
}

/// True if Sunshine accepts this access
pub fn check(access: &Access) -> Result<bool, Failure> {
    Ok(call("GET", "/api/clients/list", None, Some(access))?.0 == 200)
}

/// A new Sunshine has no password yet: gives it one that nobody has to remember.
pub fn take_charge() -> Result<Option<Access>, Failure> {
    let state = state_file();
    if state["username"].as_str().is_some_and(|name| !name.is_empty()) || saved_access().is_some() {
        return Ok(None);
    }
    let access = Access { user: "blackglass".into(), password: rcgen::KeyPair::generate()?.serialize_der().rchunks(24).next().map(base64).ok_or("no key")?, managed: true };
    let (status, answer) = call("POST", "/api/password", Some(&json!({
        "currentUsername": "", "currentPassword": "", "newUsername": access.user, "newPassword": access.password, "confirmNewPassword": access.password,
    })), None)?;
    if status == 401 {
        return Ok(None); // it already has one: only the user knows it
    }
    if status != 200 || !succeeded(&answer) {
        return Err(format!("Sunshine kept its access ({status})").into());
    }
    save_access(&access)?;
    Ok(Some(access))
}

/// Depending on the version, "true" comes with or without quotes
fn succeeded(answer: &Value) -> bool {
    answer["status"] == true || answer["status"] == "true"
}

/// The Mac that is asking to be allowed, if any
pub fn request(access: &Access) -> Result<Answer<Option<Request>>, Failure> {
    let (status, answer) = call("GET", "/api/pin", None, Some(access))?;
    match status {
        401 => Ok(Answer::Refused),
        200 => Ok(Answer::Ok(answer["pairings"].as_array().and_then(|list| list.last()).map(|one| Request {
            id: one["id"].as_str().unwrap_or_default().into(),
            name: ["name", "client_name", "device_name"].iter().map(|key| text(&one[*key])).find(|name| !name.is_empty()).unwrap_or("Mac".into()),
        }))),
        // Older versions do not say who is asking
        _ => Ok(Answer::Ok(None)),
    }
}

/// The digits shown on the Mac. True if they were the right ones.
pub fn allow(access: &Access, request: Option<&Request>, pin: &str) -> Result<Answer<bool>, Failure> {
    let mut body = json!({ "pin": pin, "name": request.map_or("Mac", |request| &request.name) });
    if let Some(request) = request {
        body["pairing_id"] = request.id.as_str().into();
    }
    let (status, answer) = call("POST", "/api/pin", Some(&body), Some(access))?;
    Ok(if status == 401 { Answer::Refused } else { Answer::Ok(status == 200 && succeeded(&answer)) })
}

pub fn refuse(access: &Access, request: &Request) -> Result<(), Failure> {
    call("DELETE", "/api/pin", Some(&json!({ "pairing_id": request.id })), Some(access)).map(drop)
}

pub fn forget(access: &Access, id: &str) -> Result<Answer<bool>, Failure> {
    let (status, answer) = call("POST", "/api/clients/unpair", Some(&json!({ "uuid": id })), Some(access))?;
    Ok(if status == 401 { Answer::Refused } else { Answer::Ok(status == 200 && succeeded(&answer)) })
}

pub fn restart(access: &Access) -> Result<(), Failure> {
    // It leaves before it answers
    let _ = call("POST", "/api/restart", None, Some(access));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_as_everywhere() {
        for (clear, coded) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj"), ("sun:shine é", "c3VuOnNoaW5lIMOp")] {
            assert_eq!(base64(clear.as_bytes()), coded);
        }
    }

    #[test]
    fn answers_whole_or_in_chunks() {
        assert_eq!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":true}").unwrap(), (200, json!({ "status": true })));
        assert_eq!(parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n").unwrap(), (200, json!({ "a": 1 })));
        assert_eq!(parse(b"HTTP/1.1 401 Unauthorized\r\n\r\n").unwrap(), (401, Value::Null));
        assert!(parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\n{").is_err());
        assert!(parse(b"nothing").is_err());
    }

    #[test]
    fn settings_and_macs() {
        assert_eq!(setting("a = 1\nport = 48000 \n", "port"), Some("48000"));
        assert_eq!(setting("report = 1", "port"), None);
        let state = json!({ "root": { "named_devices": [{ "uuid": "1", "name": "MacBook\n" }, { "uuid": "2", "name": "" }] } });
        assert_eq!(macs_in(&state), [Mac { id: "1".into(), name: "MacBook".into() }, Mac { id: "2".into(), name: "Mac".into() }]);
        assert!(macs_in(&Value::Null).is_empty());
    }

    #[test]
    fn the_access_is_encrypted() {
        let sealed_bytes = sealed(b"secret", false).unwrap();
        assert!(!sealed_bytes.windows(6).any(|bytes| bytes == b"secret"));
        assert_eq!(sealed(&sealed_bytes, true).unwrap(), b"secret");
    }

    /// A fake Sunshine: asks for the access, holds one request, accepts 4071. Another one, with another certificate, gets nothing.
    #[cfg(feature = "trial")]
    #[test]
    fn a_mac_is_allowed() {
        use rustls::pki_types::PrivateKeyDer;
        use std::net::TcpListener;

        let folder = identity_folder();
        let serve = |write_certificate: bool| {
            let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            if write_certificate {
                std::fs::write(folder.join(CERTIFICATE), cert.pem()).unwrap();
            }
            #[allow(deprecated)]
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(ring::default_provider())).with_safe_default_protocol_versions().unwrap()
                .with_no_client_auth().with_single_cert(vec![cert.der().clone()], PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap()).unwrap();
            let (config, listener) = (Arc::new(config), TcpListener::bind("127.0.0.1:0").unwrap());
            std::env::set_var("BLACKGLASS_COMPANION_TEST_PAGE", listener.local_addr().unwrap().port().to_string());
            let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let heard = seen.clone();
            std::thread::spawn(move || for socket in listener.incoming() {
                let (mut socket, mut tls) = (socket.unwrap(), rustls::ServerConnection::new(config.clone()).unwrap());
                let mut stream = rustls::Stream::new(&mut tls, &mut socket);
                let (mut bytes, mut buffer) = (Vec::new(), [0; 4096]);
                let request = loop {
                    let Ok(count) = stream.read(&mut buffer) else { break String::new() };
                    bytes.extend(&buffer[..count]);
                    let request = String::from_utf8_lossy(&bytes).into_owned();
                    let Some((head, body)) = request.split_once("\r\n\r\n") else { continue };
                    let length: usize = head.split("Content-Length: ").nth(1).unwrap().lines().next().unwrap().parse().unwrap();
                    if body.len() >= length { break request }
                };
                if request.is_empty() { continue }
                heard.lock().unwrap().push(request.clone());
                let known = request.contains(&format!("Authorization: Basic {}\r\n", base64(b"sun:right")));
                let (status, body) = if !known { ("401 Unauthorized", json!({ "status": false })) }
                    else if request.starts_with("GET /api/pin") { ("200 OK", json!({ "pairings": [{ "id": "abc", "name": "MacBook" }] })) }
                    else { ("200 OK", json!({ "status": !request.starts_with("POST /api/pin") || request.contains("\"pin\":\"4071\"") && request.contains("\"pairing_id\":\"abc\"") })) };
                let body = body.to_string();
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
            });
            seen
        };

        let seen = serve(true);
        let (right, wrong) = (Access { user: "sun".into(), password: "right".into(), managed: false }, Access { user: "sun".into(), password: "bad".into(), managed: false });
        assert!(check(&right).unwrap() && !check(&wrong).unwrap());
        assert_eq!(request(&wrong).unwrap(), Answer::Refused);
        let Answer::Ok(Some(asking)) = request(&right).unwrap() else { panic!("no request") };
        assert_eq!(asking, Request { id: "abc".into(), name: "MacBook".into() });
        assert_eq!(allow(&right, Some(&asking), "1234").unwrap(), Answer::Ok(false));
        assert_eq!(allow(&right, Some(&asking), "4071").unwrap(), Answer::Ok(true));
        save_access(&right).unwrap();
        assert_eq!(saved_access().unwrap(), right);
        assert!(seen.lock().unwrap().iter().all(|request| request.contains("Origin: https://localhost:")));

        // Another program took the port: it must not even see the password
        let seen = serve(false);
        assert!(check(&right).is_err());
        assert!(seen.lock().unwrap().is_empty());
        std::fs::remove_file(access_file().unwrap()).unwrap();
    }
}
