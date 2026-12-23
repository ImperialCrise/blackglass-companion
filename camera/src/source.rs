use crate::stream::Stream;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};
use windows::core::{implement, ComObject, IUnknown, Interface, Ref, Result, GUID, HRESULT};
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// No hardware settings (zoom, exposure…) to offer
macro_rules! ks_unsupported {
    ($name:ident) => {
        impl IKsControl_Impl for $name {
            fn KsProperty(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
                Err($crate::source::ERROR_SET_NOT_FOUND.into())
            }
            fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
                Err($crate::source::ERROR_SET_NOT_FOUND.into())
            }
            fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
                Err($crate::source::ERROR_SET_NOT_FOUND.into())
            }
        }
    };
}
pub(crate) use ks_unsupported;

pub const ERROR_SET_NOT_FOUND: HRESULT = HRESULT(0x80070492u32 as i32);

#[implement(IMFMediaSourceEx, IMFGetService, IKsControl)]
pub struct Source {
    queue: IMFMediaEventQueue,
    attributes: IMFAttributes,
    presentation: IMFPresentationDescriptor,
    stream: ComObject<Stream>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    announced: bool,
    shut_down: bool,
}

impl Source {
    pub fn create(settings: &IMFAttributes) -> Result<IMFMediaSource> {
        unsafe {
            let stream = ComObject::new(Stream::new()?);
            let presentation = MFCreatePresentationDescriptor(Some(&[Some(stream.descriptor())]))?;
            presentation.SelectStream(0)?;

            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 8)?;
            let attributes = attributes.unwrap();
            settings.CopyAllItems(&attributes)?;

            let source: IMFMediaSourceEx =
                Source { queue: MFCreateEventQueue()?, attributes, presentation, stream: stream.clone(), state: Mutex::default() }
                    .into();
            let source: IMFMediaSource = source.cast()?;
            stream.set_source(Some(source.clone()));
            Ok(source)
        }
    }
}

impl Source_Impl {
    fn check(&self) -> Result<()> {
        if lock(&self.state).shut_down { Err(MF_E_SHUTDOWN.into()) } else { Ok(()) }
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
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

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        self.check()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        self.check()?;
        unsafe { self.presentation.Clone() }
    }

    fn Start(&self, _: Ref<IMFPresentationDescriptor>, _: *const GUID, _: *const PROPVARIANT) -> Result<()> {
        self.check()?;
        let known = std::mem::replace(&mut lock(&self.state).announced, true);
        let stream: IMFMediaStream2 = self.stream.to_interface();
        let time = PROPVARIANT::from(unsafe { MFGetSystemTime() });
        unsafe {
            let event = if known { MEUpdatedStream } else { MENewStream };
            self.queue.QueueEventParamUnk(event.0 as u32, &GUID::zeroed(), HRESULT(0), &stream)?;
            self.queue.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), HRESULT(0), &time)?;
        }
        self.stream.start()
    }

    fn Stop(&self) -> Result<()> {
        self.check()?;
        self.stream.stop()?;
        unsafe { self.queue.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), HRESULT(0), std::ptr::null()) }
    }

    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        if std::mem::replace(&mut lock(&self.state).shut_down, true) {
            return Err(MF_E_SHUTDOWN.into());
        }
        self.stream.shutdown();
        unsafe { self.queue.Shutdown() }
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        self.check()?;
        Ok(self.attributes.clone())
    }
    fn GetStreamAttributes(&self, stream: u32) -> Result<IMFAttributes> {
        self.check()?;
        if stream == 0 { Ok(self.stream.attributes()) } else { Err(MF_E_INVALIDSTREAMNUMBER.into()) }
    }
    fn SetD3DManager(&self, _: Ref<IUnknown>) -> Result<()> {
        // Frames arrive in ordinary memory, the graphics card is not involved
        Ok(())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if object.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *object = std::ptr::null_mut() };
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

ks_unsupported!(Source_Impl);
