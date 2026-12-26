//! Notifications of Linux applications, which Windows shows as its own. We are the server
//! described in https://specifications.freedesktop.org/notification-spec/latest/ on the
//! session bus of the user's distro.

use crate::{
    host::Host,
    icons::{self, Image},
    paths,
    tray::{without_markup, RETRY},
};
use bridge_proto::{Notification, ToHost};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
};
use zbus::{
    block_on, connection::Builder, fdo::RequestNameFlags, interface, object_server::SignalEmitter, Connection,
    MessageStream, OwnedVariant, Variant,
};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// Windows shows them this large at common scales.
const IMAGE_SIZE: u32 = 96;
/// Windows does not take more than a few kilobytes, and shows only a few lines.
const MAX_TEXT: usize = 800;
const MAX_LABEL: usize = 80;
/// That many buttons fit.
const MAX_ACTIONS: usize = 5;

enum Event {
    /// With a token that lets the application come to the foreground.
    Invoked { id: u32, action: String, token: String },
    Closed { id: u32, reason: u32 },
    BusLost,
}

pub struct Notifications(mpsc::Sender<Event>);

impl Notifications {
    /// `bus` and `root` are the same as for the notification area.
    pub fn start(host: Host, bus: Option<String>, root: String) -> Self {
        let (events, todo) = mpsc::channel();
        let notifications = Notifications(events.clone());
        std::thread::spawn(move || loop {
            if bus.as_ref().is_none_or(|path| Path::new(path).exists()) {
                let server = Server { host: host.clone(), root: root.clone() };
                match block_on(serve(bus.as_deref(), server, events.clone())) {
                    Ok(bus) => emit(&bus, &todo),
                    Err(e) => tracing::info!("no notifications: {e}"),
                }
            }
            if bus.is_none() {
                break;
            }
            std::thread::sleep(RETRY);
        });
        notifications
    }

    pub fn invoked(&self, id: u32, action: String, token: String) {
        let _ = self.0.send(Event::Invoked { id, action, token });
    }

    pub fn closed(&self, id: u32, reason: u32) {
        let _ = self.0.send(Event::Closed { id, reason });
    }
}

async fn serve(path: Option<&str>, server: Server, events: mpsc::Sender<Event>) -> zbus::Result<Connection> {
    let builder = match path {
        Some(path) => Builder::address(format!("unix:path={path}").as_str()),
        None => Builder::session(),
    };
    let bus = builder.serve_at(PATH, server).build().await?;
    let mut messages = MessageStream::from(&bus);
    std::thread::spawn(move || {
        block_on(async { while let Some(Ok(_)) = messages.next().await {} });
        let _ = events.send(Event::BusLost);
    });
    // If a Linux desktop has the name, wait until it is done.
    bus.request_name_with_flags(NAME, RequestNameFlags::empty()).await?;
    Ok(bus)
}

/// Tells the applications what happens, until the bus is gone.
fn emit(bus: &Connection, todo: &mpsc::Receiver<Event>) {
    for event in todo {
        let result = block_on(async {
            let emitter = SignalEmitter::new(bus, PATH)?;
            match event {
                Event::Invoked { id, action, token } => {
                    Server::activation_token(&emitter, id, &token).await?;
                    Server::action_invoked(&emitter, id, &action).await?;
                }
                Event::Closed { id, reason } => Server::notification_closed(&emitter, id, reason).await?,
                Event::BusLost => return Ok(false),
            }
            Ok::<_, zbus::Error>(true)
        });
        match result {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => tracing::debug!("cannot tell what happened to a notification: {e}"),
        }
    }
}

/// Continues when the bus has been lost, as Windows still shows the older ones.
static LAST_ID: AtomicU32 = AtomicU32::new(0);

struct Server {
    host: Host,
    root: String,
}

#[interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let id = match replaces_id {
            0 => LAST_ID.fetch_add(1, Ordering::Relaxed) + 1,
            id => id,
        };
        let on = |name: &str| matches!(hints.get(name).map(|v| &**v), Some(Variant::Bool(true)));
        let entry = text(&hints, "desktop-entry");
        let image = self.image(&hints, &app_icon, entry.as_deref());
        // Windows has nothing shorter than what is the default for applications.
        let long = expire_timeout == 0 || expire_timeout > 7000;
        let name = [Some(app_name), entry.clone()].into_iter().flatten().find(|n| !n.is_empty());
        let name = name.unwrap_or_else(|| "Linux".into());
        let mut pairs: Vec<_> =
            actions.chunks_exact(2).map(|a| (a[0].clone(), shorten(&a[1], MAX_LABEL))).collect();
        let default = pairs.iter().any(|(key, _)| key == "default");
        pairs.retain(|(key, _)| key != "default");
        pairs.truncate(MAX_ACTIONS);
        let notification = Notification {
            app: entry.unwrap_or_else(|| name.clone()),
            name: shorten(&name, MAX_LABEL),
            title: shorten(&summary, MAX_LABEL * 2),
            body: shorten(&without_markup(&body), MAX_TEXT),
            default,
            actions: pairs,
            critical: matches!(hints.get("urgency").map(|v| &**v), Some(Variant::U8(2))),
            long,
            silent: on("suppress-sound"),
            transient: on("transient"),
            image: image.as_ref().map(|i| i.size),
        };
        self.host.send_with(ToHost::Notify { id, notification }, image.map(|i| i.pixels).unwrap_or_default());
        id
    }

    fn close_notification(&self, id: u32) {
        self.host.send(ToHost::NotifyClose { id });
    }

    fn get_capabilities(&self) -> Vec<&str> {
        // The markup is removed. But those that do not find it here would send `&lt;` for
        // others to show, or nothing different at all.
        vec!["actions", "body", "body-markup", "icon-static", "persistence"]
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("dwm-bridge", "wslg-waylandnt", env!("CARGO_PKG_VERSION"), "1.2")
    }

    #[zbus(signal)]
    async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activation_token(emitter: &SignalEmitter<'_>, id: u32, activation_token: &str) -> zbus::Result<()>;
}

impl Server {
    fn image(&self, hints: &HashMap<String, OwnedVariant>, app_icon: &str, entry: Option<&str>) -> Option<Image> {
        // The names from older versions of the specification.
        let data = ["image-data", "image_data", "icon_data"].iter().find_map(|n| raw(hints.get(*n)?));
        if data.is_some() {
            return data;
        }
        let paths = ["image-path", "image_path"].iter().find_map(|n| text(hints, n));
        for name in paths.into_iter().chain([app_icon.to_string()]).filter(|n| !n.is_empty()) {
            let name = if name.starts_with("file:") { paths::path_of(&name)? } else { name };
            let found = fitting(icons::by_name(&self.root, None, Some(&name), None));
            if found.is_some() {
                return found;
            }
        }
        fitting(icons::by_name(&self.root, None, None, entry))
    }
}

fn fitting(images: Vec<Image>) -> Option<Image> {
    let large = images.iter().filter(|i| i.size >= IMAGE_SIZE).min_by_key(|i| i.size).cloned();
    large.or_else(|| images.into_iter().max_by_key(|i| i.size))
}

/// (width, height, bytes per row, has alpha, bits per sample, channels, data)
fn raw(v: &OwnedVariant) -> Option<Image> {
    let v = v.try_clone().ok()?;
    let (w, h, row, alpha, bits, channels, data) = <(i32, i32, i32, bool, i32, i32, Vec<u8>)>::try_from(v).ok()?;
    let expected = if alpha { 4 } else { 3 };
    (bits == 8 && channels == expected).then(|| icons::rgb(w, h, row, alpha, &data)).flatten()
}

fn text(hints: &HashMap<String, OwnedVariant>, name: &str) -> Option<String> {
    match &**hints.get(name)? {
        Variant::Str(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_between_characters() {
        assert_eq!(shorten("žluť", 4), "žluť");
        assert_eq!(shorten("ž uťoučký", 2), "ž…");
    }

    #[test]
    fn images_may_have_padding() {
        let image = |alpha, row, data: Vec<u8>| {
            let v = Variant::new((1i32, 2i32, row, alpha, 8i32, if alpha { 4i32 } else { 3 }, data));
            raw(&v.try_to_owned().unwrap()).map(|i| i.pixels)
        };
        // One column, centered in a square of two
        let rows = image(false, 4, vec![1, 2, 3, 0, 4, 5, 6]).unwrap();
        assert_eq!(rows, [3, 2, 1, 255, 0, 0, 0, 0, 6, 5, 4, 255, 0, 0, 0, 0]);
        assert_eq!(image(true, 4, vec![255, 0, 0, 128, 0, 0, 0, 0]).unwrap()[..4], [0, 0, 128, 128]);
        assert!(image(true, 3, vec![0; 8]).is_none() && image(false, 4, vec![0; 6]).is_none());
    }
}
