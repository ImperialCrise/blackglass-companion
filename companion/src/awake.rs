//! Prevents sleep while a Mac is connected or the PC is working, and for a while after.
//! The rest of the time, Windows sleeps according to its own settings.

use crate::{log, Hub};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{s, w};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows::Win32::System::Threading::GetSystemTimes;

const CHECK: Duration = Duration::from_secs(20);
/// Time to come back after a disconnection, or to connect after waking up
const KEEP: Duration = Duration::from_secs(30 * 60);
/// A computation or a render uses far more than this, an idle desktop far less
const BUSY_PERCENT: u64 = 15;

struct Decision {
    needed: Instant,
    checked: Instant,
}

impl Decision {
    fn new(now: Instant) -> Self {
        Self { needed: now, checked: now }
    }

    fn stay_awake(&mut self, now: Instant, in_use: bool) -> bool {
        // A long gap between two passes: the PC is waking up, surely because someone wants to use it
        let resumed = now.duration_since(self.checked) > 4 * CHECK;
        self.checked = now;
        if in_use || resumed {
            self.needed = now;
        }
        now.duration_since(self.needed) < KEEP
    }
}

#[derive(Default)]
struct Processor {
    idle: u64,
    total: u64,
}

impl Processor {
    /// Average load since the previous call
    fn percent(&mut self) -> u64 {
        let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
        if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
            return 0;
        }
        let ticks = |time: FILETIME| (time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64;
        // Kernel time already includes idle time
        let (idle, total) = (ticks(idle), ticks(kernel) + ticks(user));
        let (idle_delta, delta) = (idle.saturating_sub(self.idle), total.saturating_sub(self.total));
        let first = self.total == 0;
        (self.idle, self.total) = (idle, total);
        if first || delta == 0 { 0 } else { 100 - (idle_delta * 100 / delta).min(100) }
    }
}

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

/// NVIDIA card, queried through the library installed with its driver
struct Graphics {
    device: *mut core::ffi::c_void,
    utilization: unsafe extern "C" fn(*mut core::ffi::c_void, *mut Utilization) -> i32,
}

impl Graphics {
    fn open() -> Option<Self> {
        unsafe {
            let library = LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(GetProcAddress(library, s!("nvmlInit_v2"))?);
            let by_index: unsafe extern "C" fn(u32, *mut *mut core::ffi::c_void) -> i32 =
                std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetHandleByIndex_v2"))?);
            let utilization = std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetUtilizationRates"))?);
            let mut device = std::ptr::null_mut();
            (init() == 0 && by_index(0, &mut device) == 0).then_some(Self { device, utilization })
        }
    }

    fn percent(&self) -> u64 {
        let mut value = Utilization::default();
        if unsafe { (self.utilization)(self.device, &mut value) } == 0 { value.gpu as u64 } else { 0 }
    }
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let mut decision = Decision::new(Instant::now());
        let mut processor = Processor::default();
        let graphics = Graphics::open();
        let mut held = None;
        loop {
            let connected = hub.connected.load(Ordering::Acquire) > 0;
            let load = processor.percent().max(graphics.as_ref().map_or(0, Graphics::percent));
            let wanted = decision.stay_awake(Instant::now(), connected || load >= BUSY_PERCENT);
            if held != Some(wanted) {
                // The request belongs to this thread: Windows forgets it if the relay stops
                unsafe { SetThreadExecutionState(if wanted { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
                log::write(if wanted { "Sleep: blocked" } else { "Sleep: allowed" });
                held = Some(wanted);
            }
            std::thread::sleep(CHECK);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_waits_for_the_mac_to_leave() {
        let mut now = Instant::now();
        let mut decision = Decision::new(now);
        let mut pass = |duration: Duration, in_use: bool| {
            let mut last = false;
            for _ in 0..duration.as_secs() / CHECK.as_secs() {
                now += CHECK;
                last = decision.stay_awake(now, in_use);
            }
            last
        };
        assert!(pass(Duration::from_secs(5 * 3600), true), "never sleeps with a Mac connected");
        assert!(pass(KEEP - CHECK, false), "a grace period after it leaves");
        assert!(!pass(2 * CHECK, false));

        now += Duration::from_secs(8 * 3600);
        assert!(decision.stay_awake(now, false), "on wake-up, time to connect");
    }

    #[test]
    fn load_is_a_percentage() {
        let mut processor = Processor::default();
        assert_eq!(processor.percent(), 0);
        std::thread::sleep(Duration::from_millis(300));
        assert!(processor.percent() <= 100);
        if let Some(graphics) = Graphics::open() {
            let percent = graphics.percent();
            println!("graphics card: {percent}%");
            assert!(percent <= 100);
        }
    }
}
