//! Notifications. Windows wants to know which application they are from, to give each one
//! its own settings, but only believes in those that are registered.

use super::{icon, App, Error};
use crate::image;
use bridge_proto::{Notification, ToCompositor};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{mpsc::Sender, Arc, Mutex},
};
use windows::core::{w, IInspectable, Interface, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
use windows::UI::Notifications::*;

const GROUP: &str = "dwm-bridge";
const EXPIRED: u32 = 1;
const BY_USER: u32 = 2;
const BY_APPLICATION: u32 = 3;
const OTHER: u32 = 4;

/// Those that are on the screen or in the notification center. Windows calls back on
/// threads of its own.
#[derive(Default, Clone)]
pub struct Toasts(Arc<Mutex<HashMap<u32, Shown>>>);

struct Shown {
    /// Distinguishes it from one that has replaced it.
    serial: u32,
    notifier: ToastNotifier,
    toast: ToastNotification,
    actions: Vec<String>,
    transient: bool,
    picture: Option<PathBuf>,
}

impl Shown {
    fn delete_picture(&self) {
        if let Some(path) = &self.picture {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn folder() -> PathBuf {
    std::env::temp_dir().join(format!("dwm-bridge-{}", std::process::id()))
}

impl Toasts {
    fn take(&self, id: u32, serial: Option<u32>) -> Option<Shown> {
        let mut all = self.0.lock().unwrap();
        let current = all.get(&id).is_some_and(|s| serial.is_none_or(|serial| s.serial == serial));
        let shown = if current { all.remove(&id) } else { None };
        shown.inspect(Shown::delete_picture)
    }

    /// `button` is the number of an action, or empty for the notification itself.
    fn activated(&self, id: u32, serial: Option<u32>, button: &str, out: &Sender<ToCompositor>) {
        let Some(shown) = self.take(id, serial) else { return };
        // Windows does this too, but not for all of them.
        let _ = hide(&shown);
        let action = button.parse::<usize>().unwrap_or(0);
        if let Some(action) = shown.actions.get(action).filter(|a| !a.is_empty()) {
            let _ = out.send(ToCompositor::NotificationInvoked { id, action: action.clone() });
        }
        let _ = out.send(ToCompositor::NotificationClosed { id, reason: BY_USER });
    }

    fn dismissed(&self, id: u32, serial: Option<u32>, reason: ToastDismissalReason, out: &Sender<ToCompositor>) {
        let reason = match reason {
            ToastDismissalReason::UserCanceled => BY_USER,
            // We have done it, and dealt with it already.
            ToastDismissalReason::ApplicationHidden => return,
            // It has only moved to the notification center.
            _ if !self.0.lock().unwrap().get(&id).is_some_and(|s| s.transient) => return,
            _ => EXPIRED,
        };
        if let Some(shown) = self.take(id, serial) {
            let _ = hide(&shown);
            let _ = out.send(ToCompositor::NotificationClosed { id, reason });
        }
    }

    pub fn close(&self, id: u32, out: &Sender<ToCompositor>) {
        if let Some(shown) = self.take(id, None) {
            let _ = hide(&shown);
            let _ = out.send(ToCompositor::NotificationClosed { id, reason: BY_APPLICATION });
        }
    }

    /// Nobody would be there to handle a click.
    pub fn clear(&self) {
        let all: Vec<_> = self.0.lock().unwrap().drain().collect();
        all.iter().for_each(|(_, shown)| drop(hide(shown)));
        let _ = std::fs::remove_dir_all(folder());
    }

    pub fn test(&self, id: u32, button: isize, out: &Sender<ToCompositor>) {
        match button {
            -1 => self.dismissed(id, None, ToastDismissalReason::UserCanceled, out),
            button => self.activated(id, None, &button.to_string(), out),
        }
    }
}

/// Removes it from the notification center as well.
fn hide(shown: &Shown) -> windows::core::Result<()> {
    shown.notifier.Hide(&shown.toast)
}

impl App {
    pub fn toast(&self, id: u32, n: Notification, pixels: &[u8]) -> Result<(), Error> {
        let result = self.show_toast(id, &n, pixels);
        if result.is_err() {
            // The application may wait for this.
            self.send(ToCompositor::NotificationClosed { id, reason: OTHER });
        }
        result
    }

    fn show_toast(&self, id: u32, n: &Notification, pixels: &[u8]) -> Result<(), Error> {
        let toasts = self.toasts.clone();
        let serial = self.toast_serial.get().wrapping_add(1);
        self.toast_serial.set(serial);
        let picture = match n.image {
            Some(size) => {
                let images = icon::images(&[size], pixels)?;
                let path = folder().join(format!("{serial}.png"));
                std::fs::create_dir_all(folder())?;
                std::fs::write(&path, image::pixels_to_png(size, &images[0].1)?)?;
                Some(path)
            }
            None => None,
        };
        let app = register(n)?;
        let test = self.test_hooks.get();
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml(n, picture.as_ref(), test)))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        toast.SetTag(&HSTRING::from(id.to_string()))?;
        toast.SetGroup(&HSTRING::from(GROUP))?;
        toast.SetExpiresOnReboot(true)?;
        // Tests should not disturb the user.
        toast.SetSuppressPopup(test)?;

        let (all, out) = (toasts.clone(), self.out.clone());
        toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
            let args = args.as_ref().and_then(|a| a.cast::<ToastActivatedEventArgs>().ok());
            let button = args.and_then(|a| a.Arguments().ok()).unwrap_or_default();
            all.activated(id, Some(serial), &button.to_string(), &out);
            Ok(())
        }))?;
        let (all, out) = (toasts.clone(), self.out.clone());
        toast.Dismissed(&TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, args| {
            let reason = args.as_ref().and_then(|a| a.Reason().ok()).unwrap_or(ToastDismissalReason::UserCanceled);
            all.dismissed(id, Some(serial), reason, &out);
            Ok(())
        }))?;
        let (all, out) = (toasts.clone(), self.out.clone());
        toast.Failed(&TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_, args| {
            let code = args.as_ref().and_then(|a| a.ErrorCode().ok()).unwrap_or_default();
            eprintln!("wlhost: Windows does not show a notification: {}", code.message());
            if all.take(id, Some(serial)).is_some() {
                let _ = out.send(ToCompositor::NotificationClosed { id, reason: OTHER });
            }
            Ok(())
        }))?;

        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&app)?;
        // "default" has the place of a button without a number.
        let default = if n.default { "default" } else { "" };
        let actions = [default].into_iter().chain(n.actions.iter().map(|(key, _)| key.as_str()));
        let shown = Shown {
            serial,
            notifier: notifier.clone(),
            toast: toast.clone(),
            actions: actions.map(String::from).collect(),
            transient: n.transient,
            picture,
        };
        let old = self.toasts.0.lock().unwrap().insert(id, shown);
        old.iter().for_each(Shown::delete_picture);
        if let Err(e) = notifier.Show(&toast) {
            self.toasts.take(id, Some(serial));
            return Err(e.into());
        }
        Ok(())
    }
}

/// Windows shows this name above the notifications, and in its settings. Returns the ID, the
/// same as for the windows of the application.
fn register(n: &Notification) -> Result<HSTRING, Error> {
    let allowed = |c: char| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' };
    let id = format!("WlBridge.{}", n.app.chars().take(80).map(allowed).collect::<String>());
    let key = HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{id}"));
    let name: Vec<u16> = n.name.encode_utf16().chain([0]).collect();
    let bytes = name.len() as u32 * 2;
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &key, w!("DisplayName"), REG_SZ.0, Some(name.as_ptr().cast()), bytes)
            .ok()?;
    }
    Ok(HSTRING::from(id))
}

fn xml(n: &Notification, picture: Option<&PathBuf>, test: bool) -> String {
    let picture = picture.map(|p| {
        let path = p.to_string_lossy().replace('%', "%25").replace('#', "%23").replace('\\', "/");
        format!("<image placement=\"appLogoOverride\" src=\"file:///{}\"/>", escape(&path))
    });
    let mut actions: String = n
        .actions
        .iter()
        .enumerate()
        .map(|(i, (_, label))| format!("<action content=\"{}\" arguments=\"{}\"/>", escape(label), i + 1))
        .collect();
    let mut attributes = String::new();
    if n.critical {
        // Those stay on the screen, but only with a button.
        attributes += " scenario=\"reminder\"";
        if actions.is_empty() {
            actions += "<action activationType=\"system\" arguments=\"dismiss\" content=\"\"/>";
        }
    } else if n.long {
        attributes += " duration=\"long\"";
    }
    let audio = if n.silent || test { "<audio silent=\"true\"/>" } else { "" };
    let body = if n.body.is_empty() { String::new() } else { format!("<text>{}</text>", escape(&n.body)) };
    format!(
        "<toast{attributes}><visual><binding template=\"ToastGeneric\"><text>{}</text>{body}{}</binding></visual>\
         <actions>{actions}</actions>{audio}</toast>",
        escape(&n.title),
        picture.unwrap_or_default(),
    )
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '"' => out += "&quot;",
            // Not allowed in XML at all
            c if c.is_control() && c != '\n' && c != '\t' => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}
