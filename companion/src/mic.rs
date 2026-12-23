use crate::{log, Hub};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_DeviceInterface_FriendlyName;
use windows::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const RATE: usize = 48_000;
/// Headroom kept to absorb Wi-Fi hiccups
const CUSHION: usize = RATE * 40 / 1000;
const TOO_LATE: usize = RATE * 140 / 1000;
const CABLE: &str = "VB-Audio Virtual Cable";

/// Pending sound from the Mac: mono, 48 kHz, 16-bit
#[derive(Default)]
pub struct SoundBuffer {
    samples: VecDeque<i16>,
    flowing: bool,
}

impl SoundBuffer {
    pub fn clear(&mut self) {
        self.samples.clear();
        self.flowing = false;
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.samples.extend(bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])));
        if self.samples.len() > TOO_LATE {
            // The network caught up after a stall: jump to the present rather than keep the delay
            let excess = self.samples.len() - CUSHION;
            self.samples.drain(..excess);
        }
    }

    pub fn pull(&mut self, target: &mut [i16]) {
        if !self.flowing && self.samples.len() >= CUSHION {
            self.flowing = true;
        }
        for sample in target {
            *sample = if self.flowing { self.samples.pop_front().unwrap_or(0) } else { 0 };
        }
        if self.samples.is_empty() {
            self.flowing = false;
        }
    }
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut last_error = String::new();
        loop {
            if let Err(error) = relay(&hub) {
                hub.mic_wanted.store(false, Ordering::Release);
                hub.has_cable.store(false, Ordering::Release);
                let text = error.message();
                if text != last_error {
                    log::write(&format!("Mic: {text}"));
                    last_error = text;
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn find_cable(devices: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<IMMDevice> {
    unsafe {
        let list = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        for index in 0..list.GetCount()? {
            let device = list.Item(index)?;
            let name = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_DeviceInterface_FriendlyName as *const _ as *const _)?;
            if name.to_string().contains(CABLE) {
                return Ok(device);
            }
        }
    }
    Err(windows::core::Error::new(ERROR_NOT_FOUND.to_hresult(), "VB-CABLE is not installed"))
}

/// Name to show: "ms-teams.exe" says less than "Teams"
fn display_name(program: &str) -> String {
    let name = program.strip_suffix(".exe").unwrap_or(program);
    let known = [
        ("ms-teams", "Teams"), ("msedge", "Edge"), ("msedgewebview2", "Edge"), ("obs64", "OBS"), ("obs32", "OBS"), ("whatsapp.root", "WhatsApp"),
        ("windowscamera", "Camera"), ("soundrec", "Sound Recorder"), ("steamwebhelper", "Steam"), ("ts3client_win64", "TeamSpeak"),
    ];
    if let Some((_, shown)) = known.iter().find(|(file, _)| *file == name) {
        return shown.to_string();
    }
    let mut letters = name.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).take(24).collect()).unwrap_or_default()
}

/// The program of the Windows application listening to this microphone, if any
fn listener(sessions: &IAudioSessionManager2) -> Result<Option<u32>> {
    unsafe {
        let list = sessions.GetSessionEnumerator()?;
        for index in 0..list.GetCount()? {
            let session = list.GetSession(index)?;
            if session.GetState()? == AudioSessionStateActive {
                return Ok(Some(session.cast::<IAudioSessionControl2>()?.GetProcessId().unwrap_or(0)));
            }
        }
    }
    Ok(None)
}

fn relay(hub: &Hub) -> Result<()> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let speaker = find_cable(&devices, eRender)?;
        let sessions: IAudioSessionManager2 = find_cable(&devices, eCapture)?.Activate(CLSCTX_ALL, None)?;
        log::write("Mic: ready");
        hub.has_cable.store(true, Ordering::Release);

        loop {
            let program = listener(&sessions)?;
            if let Some(id) = program {
                *hub.mic_app.lock().unwrap() = crate::game::program_name(id).map(|name| display_name(&name)).unwrap_or_default();
            }
            hub.mic_wanted.store(program.is_some(), Ordering::Release);
            if program.is_some() {
                play(hub, &speaker, &sessions)?;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Plays the Mac's sound into the cable as long as someone is listening
unsafe fn play(hub: &Hub, speaker: &IMMDevice, sessions: &IAudioSessionManager2) -> Result<()> {
    let client: IAudioClient = speaker.Activate(CLSCTX_ALL, None)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: RATE as u32,
        nAvgBytesPerSec: RATE as u32 * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &format, None)?;
    let ready = OwnedEvent(CreateEventW(None, false, false, None)?);
    client.SetEventHandle(ready.0)?;
    let output: IAudioRenderClient = client.GetService()?;
    let capacity = client.GetBufferSize()?;
    hub.sound.lock().unwrap().clear();
    client.Start()?;
    log::write("Mic: listened to by Windows");

    let mut checked = Instant::now();
    loop {
        if WaitForSingleObject(ready.0, 500) == WAIT_OBJECT_0 {
            let free = capacity - client.GetCurrentPadding()?;
            if free > 0 {
                let target = output.GetBuffer(free)?;
                hub.sound.lock().unwrap().pull(std::slice::from_raw_parts_mut(target as *mut i16, free as usize));
                output.ReleaseBuffer(free, 0)?;
            }
        }
        if checked.elapsed() > Duration::from_millis(500) {
            checked = Instant::now();
            if listener(sessions)?.is_none() {
                client.Stop()?;
                log::write("Mic: no longer listened to");
                return Ok(());
            }
        }
    }
}

struct OwnedEvent(HANDLE);
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(count: usize) -> Vec<u8> {
        std::iter::repeat_n(7i16.to_le_bytes(), count).flatten().collect()
    }

    #[test]
    fn waits_for_a_cushion_then_flows() {
        let mut buffer = SoundBuffer::default();
        let mut out = [1i16; 480];
        buffer.push(&bytes(CUSHION - 1));
        buffer.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0));
        buffer.push(&bytes(1));
        buffer.pull(&mut out);
        assert!(out.iter().all(|&s| s == 7));
    }

    #[test]
    fn names_are_readable() {
        for (program, shown) in [("discord.exe", "Discord"), ("ms-teams.exe", "Teams"), ("chrome.exe", "Chrome"), ("é.exe", "É"), ("", "")] {
            assert_eq!(display_name(program), shown);
        }
    }

    #[test]
    fn delay_never_piles_up() {
        let mut buffer = SoundBuffer::default();
        for _ in 0..100 {
            buffer.push(&bytes(4800));
            assert!(buffer.samples.len() <= TOO_LATE);
        }
    }
}
