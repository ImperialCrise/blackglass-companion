//! Memory shared between the relay (user session) and the virtual camera
//! (loaded by the Windows camera service). Nothing is written to disk.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::core::{w, Result, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::SystemInformation::GetTickCount64;

pub const CAMERA_CLSID: GUID = GUID::from_u128(0x6d1c1d0e_5a0b_4c55_9d0f_1c7e3a8b42f6);
pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
pub const FPS: u32 = 30;
pub const FRAME_BYTES: usize = WIDTH * HEIGHT * 3 / 2;

const SLOTS: usize = 3;
const NAME: PCWSTR = w!("Global\\BlackglassMacCamera1");
const FRESH_MS: u64 = 1000;

#[repr(C)]
struct Header {
    /// Last time an application asked for a frame
    reader_tick: AtomicU64,
    /// Last frame received from the Mac
    frame_tick: AtomicU64,
    /// Number of frames written; the latest is in slot (count - 1) % SLOTS
    count: AtomicU32,
    /// Odd while the slot is being written
    sequence: [AtomicU32; SLOTS],
}

const DATA_OFFSET: usize = 4096;
const TOTAL: usize = DATA_OFFSET + SLOTS * FRAME_BYTES;

pub struct CameraMemory {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for CameraMemory {}
unsafe impl Sync for CameraMemory {}

pub fn now() -> u64 {
    unsafe { GetTickCount64() }
}

impl CameraMemory {
    /// Service side: only Windows, administrators and the person at the screen have access.
    pub fn create() -> Result<Self> {
        unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GRGW;;;IU)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let mapping =
                CreateFileMappingW(INVALID_HANDLE_VALUE, Some(&attributes), PAGE_READWRITE, 0, TOTAL as u32, NAME);
            LocalFree(Some(HLOCAL(descriptor.0)));
            Self::map(mapping?)
        }
    }

    /// Relay side: only exists while Windows is using the camera.
    pub fn open() -> Result<Self> {
        unsafe { Self::map(OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, NAME)?) }
    }

    unsafe fn map(mapping: HANDLE) -> Result<Self> {
        let view = MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, TOTAL);
        if view.Value.is_null() {
            let error = windows::core::Error::from_win32();
            let _ = CloseHandle(mapping);
            return Err(error);
        }
        Ok(Self { mapping, view })
    }

    fn header(&self) -> &Header {
        unsafe { &*(self.view.Value as *const Header) }
    }

    fn slot(&self, index: usize) -> *mut u8 {
        unsafe { (self.view.Value as *mut u8).add(DATA_OFFSET + (index % SLOTS) * FRAME_BYTES) }
    }

    pub fn mark_reader(&self) {
        self.header().reader_tick.store(now(), Ordering::Release);
    }

    pub fn has_reader(&self) -> bool {
        now().saturating_sub(self.header().reader_tick.load(Ordering::Acquire)) < FRESH_MS
    }

    pub fn write_frame(&self, nv12: &[u8]) {
        assert_eq!(nv12.len(), FRAME_BYTES);
        let header = self.header();
        let count = header.count.load(Ordering::Relaxed);
        let index = count as usize % SLOTS;
        header.sequence[index].fetch_or(1, Ordering::AcqRel);
        unsafe { std::ptr::copy_nonoverlapping(nv12.as_ptr(), self.slot(index), FRAME_BYTES) };
        header.sequence[index].fetch_add(1, Ordering::AcqRel);
        header.frame_tick.store(now(), Ordering::Release);
        header.count.store(count.wrapping_add(1), Ordering::Release);
    }

    /// Number of the latest frame, or None if the Mac has stopped sending.
    pub fn latest(&self) -> Option<u32> {
        let header = self.header();
        let count = header.count.load(Ordering::Acquire);
        let age = now().saturating_sub(header.frame_tick.load(Ordering::Acquire));
        (count != 0 && age < FRESH_MS).then_some(count)
    }

    /// Copies frame `count`; false if it was replaced while being read.
    pub fn read_frame(&self, count: u32, target: &mut [u8]) -> bool {
        assert_eq!(target.len(), FRAME_BYTES);
        let index = count.wrapping_sub(1) as usize % SLOTS;
        let sequence = &self.header().sequence[index];
        let before = sequence.load(Ordering::Acquire);
        unsafe { std::ptr::copy_nonoverlapping(self.slot(index), target.as_mut_ptr(), FRAME_BYTES) };
        std::sync::atomic::fence(Ordering::Acquire);
        before % 2 == 0 && before == sequence.load(Ordering::Acquire)
    }
}

impl Drop for CameraMemory {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}
