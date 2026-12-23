use crate::{log, Hub};
use shared::{CameraMemory, CAMERA_CLSID, FPS, FRAME_BYTES, HEIGHT, WIDTH};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;
use windows::core::{Result, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

const MF_VERSION_VALUE: u32 = MF_SDK_VERSION << 16 | MF_API_VERSION;

/// Returns the channel where the Mac's H.264 frames go
pub fn start(hub: Arc<Hub>) -> SyncSender<Vec<u8>> {
    let (sender, receiver) = sync_channel(8);
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(error) = MFStartup(MF_VERSION_VALUE, MFSTARTUP_FULL) {
                log::write(&format!("Camera: {}", error.message()));
                return;
            }
        }
        // Kept alive with the relay: Windows removes the camera when it stops
        let _camera = match register() {
            Ok(camera) => {
                log::write("Camera: ready");
                Some(camera)
            }
            Err(error) => {
                log::write(&format!("Camera: {} ({:#x})", error.message(), error.code().0));
                None
            }
        };
        feed(&hub, &receiver);
    });
    sender
}

fn register() -> Result<IMFVirtualCamera> {
    unsafe {
        let camera = MFCreateVirtualCamera(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_CurrentUser,
            &HSTRING::from(crate::language::in_french_or("Caméra du Mac", "Mac Camera")),
            &HSTRING::from(format!("{{{CAMERA_CLSID:?}}}")),
            None,
        )?;
        camera.Start(None)?;
        Ok(camera)
    }
}

fn feed(hub: &Hub, images: &Receiver<Vec<u8>>) {
    let mut memory: Option<CameraMemory> = None;
    let mut decoder: Option<Decoder> = None;
    loop {
        if memory.is_none() {
            memory = CameraMemory::open().ok();
        }
        let used = memory.as_ref().is_some_and(CameraMemory::has_reader);
        if used != hub.camera_wanted.swap(used, Ordering::AcqRel) {
            log::write(if used { "Camera: watched by Windows" } else { "Camera: no longer watched" });
            decoder = None;
            hub.keyframe_wanted.store(used, Ordering::Release);
        }
        if !used {
            // The memory goes away with the camera service: it will be reopened
            memory = None;
        }

        let image = match images.recv_timeout(Duration::from_millis(200)) {
            Ok(image) => image,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(memory) = memory.as_ref().filter(|_| used) else { continue };

        let decoded = match &mut decoder {
            Some(decoder) => decoder.decode(&image, |frame| memory.write_frame(frame)),
            None => Decoder::new().and_then(|new| decoder.insert(new).decode(&image, |frame| memory.write_frame(frame))),
        };
        if let Err(error) = decoded {
            log::write(&format!("Camera: unreadable frame, {}", error.message()));
            decoder = None;
            hub.keyframe_wanted.store(true, Ordering::Release);
        }
    }
}

struct Decoder {
    transform: IMFTransform,
    stride: usize,
    rows: usize,
    time: i64,
    frame: Vec<u8>,
}

impl Decoder {
    fn new() -> Result<Self> {
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            transform.GetAttributes()?.SetUINT32(&MF_LOW_LATENCY, 1)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, (WIDTH as u64) << 32 | HEIGHT as u64)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;

            let mut decoder = Self { transform, stride: WIDTH, rows: HEIGHT, time: 0, frame: vec![0; FRAME_BYTES] };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        unsafe {
            for index in 0.. {
                let output = self.transform.GetOutputAvailableType(0, index)?;
                if output.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                let size = output.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let (width, rows) = ((size >> 32) as usize, size as u32 as usize);
                // 720 lines may be coded as 736: the padding is accepted, nothing else
                if width != WIDTH || rows < HEIGHT || rows > HEIGHT + 16 {
                    return Err(MF_E_INVALIDMEDIATYPE.into());
                }
                self.stride = output.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(WIDTH, |stride| stride as usize).max(WIDTH);
                self.rows = rows;
                return self.transform.SetOutputType(0, &output, 0);
            }
            unreachable!()
        }
    }

    fn decode(&mut self, image: &[u8], mut show: impl FnMut(&[u8])) -> Result<()> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(image.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(image.as_ptr(), target, image.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(image.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            self.time += 10_000_000 / FPS as i64;

            self.transform.ProcessInput(0, &sample, 0)?;
            while self.next_frame()? {
                show(&self.frame);
            }
            Ok(())
        }
    }

    unsafe fn next_frame(&mut self) -> Result<bool> {
        loop {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
            let mut outputs = [MFT_OUTPUT_DATA_BUFFER { pSample: std::mem::ManuallyDrop::new(Some(sample)), ..Default::default() }];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut outputs, &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut outputs[0].pSample);
            drop(std::mem::ManuallyDrop::take(&mut outputs[0].pEvents));

            match result {
                Ok(()) => {
                    let buffer = sample.unwrap().ConvertToContiguousBuffer()?;
                    let (mut data, mut length) = (std::ptr::null_mut(), 0);
                    buffer.Lock(&mut data, None, Some(&mut length))?;
                    let copied = self.copy(std::slice::from_raw_parts(data, length as usize));
                    buffer.Unlock()?;
                    return Ok(copied);
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.choose_output()?,
                Err(error) => return Err(error),
            }
        }
    }

    fn copy(&mut self, data: &[u8]) -> bool {
        if data.len() < self.stride * self.rows * 3 / 2 {
            return false;
        }
        let (light, color) = data.split_at(self.stride * self.rows);
        let rows = light.chunks(self.stride).take(HEIGHT).chain(color.chunks(self.stride).take(HEIGHT / 2));
        for (target, row) in self.frame.chunks_exact_mut(WIDTH).zip(rows) {
            target.copy_from_slice(&row[..WIDTH]);
        }
        true
    }
}

#[cfg(all(test, feature = "trial"))]
mod tests {
    use super::*;

    #[test]
    fn mac_images_are_decoded_without_delay() {
        let stream = std::fs::read(crate::network::identity_folder().join("camera.h264")).unwrap();
        let starts: Vec<_> = (0..stream.len() - 5).filter(|&at| stream[at..].starts_with(&[0, 0, 0, 1, 9])).collect();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION_VALUE, MFSTARTUP_FULL).unwrap();
        }
        let mut decoder = Decoder::new().unwrap();
        let (mut shown, mut first, mut last) = (0, None, Vec::new());
        for (index, &start) in starts.iter().enumerate() {
            let end = starts.get(index + 1).copied().unwrap_or(stream.len());
            decoder.decode(&stream[start..end], |frame| { shown += 1; first.get_or_insert(index); last = frame.to_vec(); }).unwrap();
        }
        println!("{shown} frames out of {}, first at {first:?}", starts.len());
        assert!(shown + 1 >= starts.len());
        // Red: luma 81, chroma 90 and 240
        for (at, expected) in [(0, 81), (WIDTH * HEIGHT - 1, 81), (WIDTH * HEIGHT, 90), (FRAME_BYTES - 1, 240)] {
            assert!(last[at].abs_diff(expected) <= 3, "{at}: {}", last[at]);
        }
    }
}
