use crate::source::{ks_unsupported, lock};
use shared::{CameraMemory, FPS, FRAME_BYTES, HEIGHT, WIDTH};
use std::ffi::c_void;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{implement, IUnknown, Interface, Ref, Result, GUID, HRESULT};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

/// Frame request, with the token to return along with it
struct Request(Option<IUnknown>);
// Media Foundation tokens can be used from any thread
unsafe impl Send for Request {}

struct Queue(IMFMediaEventQueue);
unsafe impl Send for Queue {}

struct State {
    running: MF_STREAM_STATE,
    requests: Option<Sender<Request>>,
    source: Option<IMFMediaSource>,
}

#[implement(IMFMediaStream2, IKsControl)]
pub struct Stream {
    queue: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    attributes: IMFAttributes,
    state: Mutex<State>,
}

pub fn media_type() -> Result<IMFMediaType> {
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        kind.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        kind.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        kind.SetUINT32(&MF_MT_SAMPLE_SIZE, FRAME_BYTES as u32)?;
        kind.SetUINT32(&MF_MT_DEFAULT_STRIDE, WIDTH as u32)?;
        kind.SetUINT32(&MF_MT_AVG_BITRATE, FRAME_BYTES as u32 * 8 * FPS)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, (WIDTH as u64) << 32 | HEIGHT as u64)?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

impl Stream {
    pub fn new() -> Result<Self> {
        unsafe {
            let descriptor = MFCreateStreamDescriptor(0, &[Some(media_type()?)])?;
            descriptor.GetMediaTypeHandler()?.SetCurrentMediaType(&media_type()?)?;

            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 4)?;
            let attributes = attributes.unwrap();
            for target in [&attributes, &descriptor.cast::<IMFAttributes>()?] {
                target.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
                target.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
                target.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
                target.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;
            }

            Ok(Self {
                queue: MFCreateEventQueue()?,
                descriptor,
                attributes,
                state: Mutex::new(State { running: MF_STREAM_STATE_STOPPED, requests: None, source: None }),
            })
        }
    }
}

impl Stream_Impl {
    pub fn attributes(&self) -> IMFAttributes {
        self.attributes.clone()
    }

    pub fn descriptor(&self) -> IMFStreamDescriptor {
        self.descriptor.clone()
    }

    pub fn set_source(&self, source: Option<IMFMediaSource>) {
        lock(&self.state).source = source;
    }

    pub fn start(&self) -> Result<()> {
        let mut state = lock(&self.state);
        if state.requests.is_none() {
            let memory = Arc::new(CameraMemory::create()?);
            let (sender, receiver) = channel();
            let queue = Queue(self.queue.clone());
            std::thread::spawn(move || deliver(memory, receiver, queue));
            state.requests = Some(sender);
        }
        state.running = MF_STREAM_STATE_RUNNING;
        drop(state);
        self.notify(MEStreamStarted)
    }

    pub fn stop(&self) -> Result<()> {
        let mut state = lock(&self.state);
        state.running = MF_STREAM_STATE_STOPPED;
        state.requests = None;
        drop(state);
        self.notify(MEStreamStopped)
    }

    pub fn shutdown(&self) {
        let mut state = lock(&self.state);
        state.running = MF_STREAM_STATE_STOPPED;
        state.requests = None;
        state.source = None;
        drop(state);
        let _ = unsafe { self.queue.Shutdown() };
    }

    fn notify(&self, event: MF_EVENT_TYPE) -> Result<()> {
        unsafe { self.queue.QueueEventParamVar(event.0 as u32, &GUID::zeroed(), HRESULT(0), std::ptr::null()) }
    }
}

/// Returns one frame per request, at the camera's pace, until the channel closes.
fn deliver(memory: Arc<CameraMemory>, requests: Receiver<Request>, queue: Queue) {
    let period = Duration::from_micros(1_000_000 / FPS as u64);
    let mut previous = 0;
    let mut next = Instant::now();
    let mut frame = vec![0u8; FRAME_BYTES];

    while let Ok(Request(token)) = requests.recv() {
        memory.mark_reader();

        // A new frame from the Mac goes out right away; otherwise repeat at the normal pace
        let deadline = next.max(Instant::now()) + period / 2;
        while memory.latest().is_none_or(|count| count == previous) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        next = Instant::now() + period / 2;

        match memory.latest() {
            Some(count) => {
                if count != previous && memory.read_frame(count, &mut frame) {
                    previous = count;
                }
            }
            None => {
                // Mac away or camera off: plain dark frame
                previous = 0;
                frame[..WIDTH * HEIGHT].fill(28);
                frame[WIDTH * HEIGHT..].fill(128);
            }
        }

        if let Err(error) = send(&queue.0, &frame, token.as_ref()) {
            if error.code() == MF_E_SHUTDOWN {
                return;
            }
        }
    }
}

fn send(queue: &IMFMediaEventQueue, frame: &[u8], token: Option<&IUnknown>) -> Result<()> {
    unsafe {
        let buffer = MFCreate2DMediaBuffer(WIDTH as u32, HEIGHT as u32, MFVideoFormat_NV12.data1, false)?;
        buffer.cast::<IMF2DBuffer>()?.ContiguousCopyFrom(frame)?;
        buffer.SetCurrentLength(FRAME_BYTES as u32)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(MFGetSystemTime())?;
        sample.SetSampleDuration(10_000_000 / FPS as i64)?;
        if let Some(token) = token {
            sample.SetUnknown(&MFSampleExtension_Token, token)?;
        }
        queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), HRESULT(0), &sample)
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.queue.BeginGetEvent(callback.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.queue.EndGetEvent(result.as_ref()) }
    }
    fn QueueEvent(&self, kind: u32, extended: *const GUID, status: HRESULT, value: *const PROPVARIANT) -> Result<()> {
        unsafe { self.queue.QueueEventParamVar(kind, extended, status, value) }
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        lock(&self.state).source.clone().ok_or(MF_E_SHUTDOWN.into())
    }
    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        Ok(self.descriptor.clone())
    }
    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        let state = lock(&self.state);
        match &state.requests {
            Some(requests) if state.running == MF_STREAM_STATE_RUNNING => {
                requests.send(Request(token.cloned())).map_err(|_| MF_E_SHUTDOWN.into())
            }
            _ => Err(MF_E_INVALIDREQUEST.into()),
        }
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        match value {
            MF_STREAM_STATE_RUNNING => self.start(),
            MF_STREAM_STATE_STOPPED => self.stop(),
            MF_STREAM_STATE_PAUSED => {
                lock(&self.state).running = value;
                Ok(())
            }
            _ => Err(MF_E_INVALID_STATE_TRANSITION.into()),
        }
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(lock(&self.state).running)
    }
}

ks_unsupported!(Stream_Impl);
