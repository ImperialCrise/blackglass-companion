//! Locks Windows once the Mac is gone, if it asked for it.

use crate::{log, Hub};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::System::Shutdown::LockWorkStation;

/// Disconnected on purpose
const GOODBYE: Duration = Duration::from_secs(3);
/// The network dropped: the Mac often comes back by itself
const LOST: Duration = Duration::from_secs(60);

pub fn lock_soon(hub: Arc<Hub>, on_purpose: bool) {
    let session = hub.session.load(Ordering::Acquire);
    std::thread::spawn(move || {
        std::thread::sleep(if on_purpose { GOODBYE } else { LOST });
        if hub.session.load(Ordering::Acquire) != session || hub.connected.load(Ordering::Acquire) > 0 {
            return;
        }
        if cfg!(feature = "trial") {
            return log::write("Windows would be locked");
        }
        match unsafe { LockWorkStation() } {
            Ok(()) => log::write("Windows locked: the Mac is gone"),
            Err(error) => log::write(&format!("Lock: {error}")),
        }
    });
}
