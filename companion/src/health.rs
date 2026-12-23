//! How the PC is doing: processor, graphics card, memory. Measured only while a Mac looks at it.

use crate::awake::Processor;
use crate::graphics::Graphics;
use crate::news::Wish;
use crate::Hub;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use windows::core::w;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const STEP: Duration = Duration::from_secs(1);
const GIGABYTE: f64 = 1024.0 * 1024.0 * 1024.0;

fn memory() -> Option<(f64, f64)> {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    let total = status.ullTotalPhys as f64 / GIGABYTE;
    Some((total - status.ullAvailPhys as f64 / GIGABYTE, total))
}

/// "AMD Ryzen 7 9800X3D 8-Core Processor" says more than fits
fn plain_processor_name(name: &str) -> String {
    let name = name.replace("(R)", "").replace("(TM)", "").replace(" CPU", "");
    let name = name.split(" @").next().unwrap_or_default().split_whitespace()
        .filter(|word| !word.ends_with("-Core") && !["Processor", "AMD", "Intel"].contains(word)).collect::<Vec<_>>().join(" ");
    name.chars().take(40).collect()
}

fn processor_name() -> String {
    let mut text = [0u16; 128];
    let mut size = size_of_val(&text) as u32;
    let read = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"), w!("ProcessorNameString"), RRF_RT_REG_SZ, None,
            Some(text.as_mut_ptr().cast()), Some(&mut size))
    };
    let end = text.iter().position(|unit| *unit == 0).unwrap_or(0);
    if read.is_ok() { plain_processor_name(&String::from_utf16_lossy(&text[..end])) } else { String::new() }
}

fn measure(processor: &mut Processor, graphics: Option<&Graphics>) -> Value {
    let rounded = |value: f64| (value * 10.0).round() / 10.0;
    let mut value = json!({ "kind": "health", "processor": processor.percent() });
    if let Some((used, total)) = memory() {
        value["memory"] = json!([rounded(used), rounded(total)]);
    }
    if let Some(card) = graphics {
        value["graphics"] = json!(card.percent());
        if let Some(degrees) = card.temperature() {
            value["degrees"] = json!(degrees);
        }
        if let Some((used, total)) = card.memory() {
            value["graphicsMemory"] = json!([rounded(used as f64 / GIGABYTE), rounded(total as f64 / GIGABYTE)]);
        }
    }
    value
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let graphics = Graphics::open();
        let card_name = graphics.as_ref().and_then(Graphics::name).unwrap_or_default();
        let processor_name = processor_name();
        let mut processor = Processor::default();
        let mut watched = false;
        loop {
            if hub.connected.load(Ordering::Acquire) > 0 && hub.news.wants(Wish::Health) {
                if !std::mem::replace(&mut watched, true) {
                    processor.percent();
                    std::thread::sleep(Duration::from_millis(250));
                }
                let mut value = measure(&mut processor, graphics.as_ref());
                value["processorName"] = json!(processor_name);
                value["graphicsName"] = json!(card_name);
                hub.news.health(value);
                std::thread::sleep(STEP);
            } else {
                watched = false;
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_are_sensible() {
        let mut processor = Processor::default();
        processor.percent();
        std::thread::sleep(Duration::from_millis(200));
        let value = measure(&mut processor, Graphics::open().as_ref());
        println!("{} {value}", processor_name());
        assert!(value["processor"].as_u64().unwrap() <= 100);
        let (used, total) = (value["memory"][0].as_f64().unwrap(), value["memory"][1].as_f64().unwrap());
        assert!(used > 0.0 && used <= total);
    }

    #[test]
    fn names_are_short() {
        assert_eq!(plain_processor_name("AMD Ryzen 7 9800X3D 8-Core Processor           "), "Ryzen 7 9800X3D");
        assert_eq!(plain_processor_name("Intel(R) Core(TM) i7-9700K CPU @ 3.60GHz"), "Core i7-9700K");
    }
}
