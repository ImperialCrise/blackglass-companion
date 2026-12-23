//! Windows notifications, shown under the notch of the Mac. Read only while a Mac asks for them,
//! sent only to it, and never written anywhere.

use crate::news::Wish;
use crate::picture::{self, Format};
use crate::{log, Hub};
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use windows::core::{h, Result};
use windows::Foundation::Size;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus as Access};
use windows::UI::Notifications::{NotificationKinds, UserNotification};

const STEP: Duration = Duration::from_millis(900);
const LOGO: u32 = 72;

/// New ones since last time; those already there at the start are old news
#[derive(Default)]
struct Seen(Option<HashSet<u32>>);

impl Seen {
    fn fresh(&mut self, present: &[u32]) -> Vec<u32> {
        let known = self.0.replace(present.iter().copied().collect());
        known.map_or(Vec::new(), |known| present.iter().copied().filter(|id| !known.contains(id)).collect())
    }
}

fn clean(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit { text } else { text.chars().take(limit - 1).chain(['…']).collect() }
}

fn describe(note: &UserNotification) -> Result<serde_json::Value> {
    let texts: Vec<String> = note.Notification()?.Visual()?.GetBinding(h!("ToastGeneric"))?.GetTextElements()?
        .into_iter().filter_map(|text| text.Text().ok()).map(|text| clean(&text.to_string(), 180)).filter(|text| !text.is_empty()).collect();
    let about = note.AppInfo().and_then(|app| app.DisplayInfo());
    let app = about.as_ref().ok().and_then(|about| about.DisplayName().ok()).map(|name| clean(&name.to_string(), 40)).unwrap_or_default();
    let logo = about.ok().and_then(|about| about.GetLogo(Size { Width: LOGO as f32, Height: LOGO as f32 }).ok())
        .and_then(|logo| picture::small(&windows::core::Interface::cast(&logo).ok()?, LOGO, Format::Png));
    let mut value = json!({ "kind": "notification", "app": app, "title": texts.first(), "text": texts.get(1..).unwrap_or_default().join(" ") });
    if let Some(logo) = logo {
        value["logo"] = json!(logo);
    }
    Ok(value)
}

fn listen(hub: &Hub) -> Result<()> {
    let listener = UserNotificationListener::Current()?;
    let mut seen = Seen::default();
    let mut asked = false;
    loop {
        std::thread::sleep(STEP);
        if hub.connected.load(Ordering::Acquire) == 0 || !hub.news.wants(Wish::Notifications) {
            seen = Seen::default();
            continue;
        }
        if !std::mem::replace(&mut asked, true) && listener.GetAccessStatus()? != Access::Allowed && listener.RequestAccessAsync()?.get()? != Access::Allowed {
            log::write("Notifications: refused in the privacy settings of Windows");
        }
        if listener.GetAccessStatus()? != Access::Allowed {
            continue; // can be allowed at any time in the settings of Windows
        }
        let present: Vec<UserNotification> = listener.GetNotificationsAsync(NotificationKinds::Toast)?.get()?.into_iter().collect();
        let ids: Vec<u32> = present.iter().filter_map(|note| note.Id().ok()).collect();
        let fresh = seen.fresh(&ids);
        for note in present.iter().filter(|note| note.Id().is_ok_and(|id| fresh.contains(&id))) {
            if let Ok(value) = describe(note) {
                hub.news.event(value);
            }
        }
    }
}

pub fn start(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut last = String::new();
        loop {
            if let Err(error) = listen(&hub) {
                let text = error.to_string();
                if text != last {
                    log::write(&format!("Notifications: {text}"));
                    last = text;
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_notifications_stay_quiet() {
        let mut seen = Seen::default();
        assert!(seen.fresh(&[1, 2]).is_empty());
        assert_eq!(seen.fresh(&[1, 2, 3]), [3]);
        assert!(seen.fresh(&[2, 3]).is_empty());
        assert_eq!(seen.fresh(&[4]), [4]);
    }

    #[test]
    fn long_texts_are_cut() {
        assert_eq!(clean("  two\nlines ", 20), "two lines");
        assert_eq!(clean("abcdef", 4), "abc…");
    }

    /// Counts only, nothing is read: cargo test notifications_are_reachable -- --ignored --nocapture
    #[test]
    #[ignore]
    fn notifications_are_reachable() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).unwrap() };
        let listener = UserNotificationListener::Current().unwrap();
        println!("access {:?}", listener.GetAccessStatus());
        let present: Vec<_> = listener.GetNotificationsAsync(NotificationKinds::Toast).unwrap().get().unwrap().into_iter().collect();
        let readable = present.iter().filter(|note| describe(note).is_ok()).count();
        let logos = present.iter().filter(|note| describe(note).is_ok_and(|value| value["logo"].is_string())).count();
        println!("{} there, {readable} readable, {logos} with a logo", present.len());
    }
}
