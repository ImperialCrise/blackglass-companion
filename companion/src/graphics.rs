//! NVIDIA card, queried through the library installed with its driver. Other cards: nothing is known.

use core::ffi::{c_char, c_void, CStr};
use windows::core::{s, w};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

type Device = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sample {
    program: u32,
    time: u64,
    compute: u32,
    memory: u32,
    encoder: u32,
    decoder: u32,
}

pub struct Graphics {
    device: Device,
    utilization: unsafe extern "C" fn(Device, *mut Utilization) -> i32,
    temperature: Option<unsafe extern "C" fn(Device, u32, *mut u32) -> i32>,
    memory: Option<unsafe extern "C" fn(Device, *mut Memory) -> i32>,
    name: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
    programs: Option<unsafe extern "C" fn(Device, *mut Sample, *mut u32, u64) -> i32>,
}

// The library accepts calls from any thread
unsafe impl Send for Graphics {}

impl Graphics {
    pub fn open() -> Option<Self> {
        unsafe {
            let library = LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(GetProcAddress(library, s!("nvmlInit_v2"))?);
            let by_index: unsafe extern "C" fn(u32, *mut Device) -> i32 = std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetHandleByIndex_v2"))?);
            let mut device = std::ptr::null_mut();
            (init() == 0 && by_index(0, &mut device) == 0).then_some(Self {
                device,
                utilization: std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetUtilizationRates"))?),
                temperature: std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetTemperature"))),
                memory: std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetMemoryInfo"))),
                name: std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetName"))),
                programs: std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetProcessUtilization"))),
            })
        }
    }

    pub fn percent(&self) -> u64 {
        let mut value = Utilization::default();
        if unsafe { (self.utilization)(self.device, &mut value) } == 0 { value.gpu as u64 } else { 0 }
    }

    /// In degrees Celsius
    pub fn temperature(&self) -> Option<u32> {
        let mut value = 0;
        (unsafe { (self.temperature?)(self.device, 0, &mut value) } == 0).then_some(value)
    }

    /// Used and total, in bytes
    pub fn memory(&self) -> Option<(u64, u64)> {
        let mut value = Memory::default();
        (unsafe { (self.memory?)(self.device, &mut value) } == 0).then_some((value.used, value.total))
    }

    pub fn name(&self) -> Option<String> {
        let mut text = [0 as c_char; 96];
        (unsafe { (self.name?)(self.device, text.as_mut_ptr(), text.len() as u32) } == 0)
            .then(|| unsafe { CStr::from_ptr(text.as_ptr()) }.to_string_lossy().trim_start_matches("NVIDIA ").to_string())
    }

    /// Share of the card each program used lately, in percent
    pub fn programs(&self, since: &mut u64) -> Vec<(u32, u32)> {
        let Some(ask) = self.programs else { return Vec::new() };
        let mut samples = [Sample::default(); 256];
        let mut count = samples.len() as u32;
        if unsafe { ask(self.device, samples.as_mut_ptr(), &mut count, *since) } != 0 {
            return Vec::new();
        }
        let samples = &samples[..count as usize];
        *since = samples.iter().map(|sample| sample.time).max().unwrap_or(*since);
        samples.iter().map(|sample| (sample.program, sample.compute.max(sample.encoder))).filter(|(_, percent)| *percent <= 100).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_answers_sensibly() {
        if let Some(card) = Graphics::open() {
            let mut since = 0;
            println!("{:?}: {}%, {:?} °C, {:?} bytes, {} programs", card.name(), card.percent(), card.temperature(), card.memory(), card.programs(&mut since).len());
            assert!(card.percent() <= 100);
            assert!(card.temperature().is_none_or(|degrees| degrees < 120));
            assert!(card.memory().is_none_or(|(used, total)| used <= total));
        }
    }
}
