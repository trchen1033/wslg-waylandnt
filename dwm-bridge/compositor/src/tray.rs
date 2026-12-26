//! Icons of Linux applications in the notification area of the Windows taskbar.
//!
//! Applications offer them on the session bus of the user's distro, as described in
//! https://www.freedesktop.org/wiki/Specifications/StatusNotifierItem/. We are the
//! watcher that they look for. Their menus come over the same bus (com.canonical.dbusmenu),
//! and Windows draws them.

use crate::{
    host::Host,
    icons::{self, Image},
};
use bridge_proto::{MenuEntry, ToHost, TrayButton};
use futures_util::{stream::select, StreamExt};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use zbus::{
    block_on,
    connection::Builder,
    fdo::RequestNameFlags,
    interface,
    message::{Header, Type},
    object_server::SignalEmitter,
    Connection, MatchRule, Message, MessageStream, OwnedVariant, Variant,
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const BUS: &str = "org.freedesktop.DBus";
/// An application that does not answer keeps the others waiting.
const TIMEOUT: Duration = Duration::from_secs(2);
/// The session bus comes and goes with the user's session.
pub const RETRY: Duration = Duration::from_secs(5);

type Error = Box<dyn std::error::Error>;
type Properties = HashMap<String, OwnedVariant>;

enum Job {
    Register { sender: String, service: String },
    /// An item of this connection looks different now.
    Changed { sender: String, path: String },
    /// A connection has ended.
    Gone(String),
    Click { id: u16, button: TrayButton, x: i32, y: i32 },
    Chosen { id: u16, entry: i32 },
    BusLost,
}

pub struct Tray(mpsc::Sender<Job>);

impl Tray {
    /// In the system distro, `bus` is where the socket of the user's bus appears, as
    /// soon as they have one. Otherwise it is found through the environment.
    pub fn start(host: Host, bus: Option<String>, root: String) -> Tray {
        let (jobs, todo) = mpsc::channel();
        let tray = Tray(jobs.clone());
        std::thread::spawn(move || loop {
            if bus.as_ref().is_none_or(|path| Path::new(path).exists()) {
                match block_on(connect(bus.as_deref(), &jobs)) {
                    Ok((bus, names)) => Worker { bus, host: &host, root: &root, names, items: Vec::new() }.run(&todo),
                    Err(e) => tracing::info!("no icons in the notification area: {e}"),
                }
            }
            if bus.is_none() {
                break;
            }
            std::thread::sleep(RETRY);
        });
        tray
    }

    pub fn click(&self, id: u16, button: TrayButton, x: i32, y: i32) {
        let _ = self.0.send(Job::Click { id, button, x, y });
    }

    pub fn chosen(&self, id: u16, entry: i32) {
        let _ = self.0.send(Job::Chosen { id, entry });
    }
}

type Names = Arc<Mutex<Vec<String>>>;

struct Watcher {
    jobs: mpsc::Sender<Job>,
    names: Names,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// `service` is a bus name, or for some libraries the path of the item.
    fn register_status_notifier_item(&self, service: String, #[zbus(header)] header: Header<'_>) {
        if let Some(sender) = header.sender() {
            let _ = self.jobs.send(Job::Register { sender: sender.to_string(), service });
        }
    }

    /// There is only one, and that is us.
    fn register_status_notifier_host(&self, _service: String) {}

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.names.lock().unwrap().clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

async fn connect(path: Option<&str>, jobs: &mpsc::Sender<Job>) -> Result<(Connection, Names), Error> {
    let names = Names::default();
    let watcher = Watcher { jobs: jobs.clone(), names: names.clone() };
    let builder = match path {
        Some(path) => Builder::address(format!("unix:path={path}").as_str()),
        None => Builder::session(),
    };
    let bus = builder.method_timeout(TIMEOUT).serve_at(WATCHER_PATH, watcher).build().await?;
    let signals = |from| MatchRule::builder().msg_type(Type::Signal).interface(from);
    let changes = MessageStream::for_match_rule(signals(ITEM).build()?, &bus, None).await?;
    let owners = signals(BUS).sender(BUS).member("NameOwnerChanged").build()?;
    let owners = MessageStream::for_match_rule(owners, &bus, None).await?;
    let to = jobs.clone();
    std::thread::spawn(move || {
        block_on(async {
            let mut signals = select(changes, owners);
            while let Some(Ok(message)) = signals.next().await {
                if let Some(job) = signal(&message) {
                    let _ = to.send(job);
                }
            }
        });
        let _ = to.send(Job::BusLost);
    });
    // If a Linux desktop has the name, wait until it is done.
    bus.request_name_with_flags(WATCHER, RequestNameFlags::empty()).await?;
    Watcher::status_notifier_host_registered(&SignalEmitter::new(&bus, WATCHER_PATH)?).await?;
    tracing::info!("showing icons in the notification area");
    Ok((bus, names))
}

fn signal(message: &Message) -> Option<Job> {
    let header = message.header();
    if header.interface()?.as_str() == ITEM {
        return Some(Job::Changed { sender: header.sender()?.to_string(), path: header.path()?.to_string() });
    }
    let (name, _, new) = message.body().deserialize::<(String, String, String)>().ok()?;
    new.is_empty().then_some(Job::Gone(name))
}

struct Item {
    /// Windows remembers by this number whether the user wants to see the icon.
    id: u16,
    owner: String,
    path: String,
    menu: Option<String>,
    /// There is nothing to activate.
    only_menu: bool,
    /// What the host shows, if anything.
    shown: Option<(ToHost, Vec<u8>)>,
}

impl Item {
    fn name(&self) -> String {
        format!("{}{}", self.owner, self.path)
    }
}

struct Worker<'a> {
    bus: Connection,
    host: &'a Host,
    root: &'a str,
    names: Names,
    items: Vec<Item>,
}

impl Worker<'_> {
    /// Returns when the bus is gone.
    fn run(mut self, todo: &mpsc::Receiver<Job>) {
        while let Ok(first) = todo.recv() {
            // Applications announce every property by itself, but we read them all at once.
            let mut changed: Vec<(String, String)> = Vec::new();
            for job in std::iter::once(first).chain(todo.try_iter()) {
                match job {
                    Job::Register { sender, service } => self.register(sender, service),
                    Job::Changed { sender, path } => {
                        if !changed.contains(&(sender.clone(), path.clone())) {
                            changed.push((sender, path));
                        }
                    }
                    Job::Gone(name) => self.remove(|item| item.owner == name),
                    Job::Click { id, button, x, y } => {
                        if let Err(e) = self.click(id, button, x, y) {
                            tracing::debug!("click in the notification area: {e}");
                        }
                    }
                    Job::Chosen { id, entry } => {
                        if let Some((owner, menu)) = self.menu_of(id) {
                            let event = (entry, "clicked", Variant::I32(0), 0u32);
                            if let Err(e) = self.call(&owner, &menu, MENU, "Event", &event) {
                                tracing::debug!("choice from a menu: {e}");
                            }
                        }
                    }
                    Job::BusLost => {
                        self.remove(|_| true);
                        return tracing::info!("the session bus is gone");
                    }
                }
            }
            for (sender, path) in changed {
                if let Some(i) = self.items.iter().position(|i| i.owner == sender && i.path == path) {
                    self.refresh(i);
                }
            }
        }
    }

    fn call<B>(&self, to: &str, path: &str, interface: &str, method: &str, body: &B) -> zbus::Result<Message>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        block_on(self.bus.call_method(Some(to), path, Some(interface), method, body))
    }

    fn register(&mut self, sender: String, service: String) {
        let (owner, path) = if service.starts_with('/') {
            (sender, service)
        } else {
            let owner = self.call(BUS, "/org/freedesktop/DBus", BUS, "GetNameOwner", &(service,));
            let owner = owner.and_then(|m| m.body().deserialize::<String>());
            (owner.unwrap_or(sender), "/StatusNotifierItem".into())
        };
        let i = match self.items.iter().position(|i| i.owner == owner && i.path == path) {
            Some(i) => i,
            None => {
                self.items.push(Item { id: 0, owner, path, menu: None, only_menu: false, shown: None });
                let name = self.items.last().unwrap().name();
                self.names.lock().unwrap().push(name.clone());
                self.announce(&name, true);
                self.items.len() - 1
            }
        };
        self.refresh(i);
    }

    fn announce(&self, name: &str, new: bool) {
        let _ = block_on(async {
            let emitter = SignalEmitter::new(&self.bus, WATCHER_PATH)?;
            match new {
                true => Watcher::status_notifier_item_registered(&emitter, name).await,
                false => Watcher::status_notifier_item_unregistered(&emitter, name).await,
            }
        });
    }

    fn remove(&mut self, gone: impl Fn(&Item) -> bool) {
        let (gone, kept) = std::mem::take(&mut self.items).into_iter().partition(|i| gone(i));
        self.items = kept;
        for item in Vec::<Item>::from(gone) {
            if item.shown.is_some() {
                self.host.send(ToHost::TrayRemove { id: item.id });
            }
            let name = item.name();
            self.names.lock().unwrap().retain(|n| *n != name);
            self.announce(&name, false);
        }
    }

    fn refresh(&mut self, i: usize) {
        let Item { owner, path, .. } = &self.items[i];
        let all = self.call(owner, path, "org.freedesktop.DBus.Properties", "GetAll", &(ITEM,));
        let p = match all.and_then(|m| m.body().deserialize::<Properties>()) {
            Ok(properties) => properties,
            Err(e) => return tracing::debug!("cannot ask {owner} about its icon: {e}"),
        };
        if self.items[i].id == 0 {
            let id = text(&p, "Id").or(text(&p, "Title")).unwrap_or_default();
            self.items[i].id = free_id(&id, |id| self.items.iter().any(|item| item.id == id));
        }
        let id = self.items[i].id;
        let shown = (text(&p, "Status").as_deref() != Some("Passive")).then(|| {
            let (images, symbolic) = self.icon(&p);
            let sizes = images.iter().map(|i| i.size).collect();
            let item = ToHost::TrayItem { id, tooltip: tooltip(&p), sizes, symbolic };
            (item, images.into_iter().flat_map(|i| i.pixels).collect::<Vec<u8>>())
        });
        let item = &mut self.items[i];
        item.menu = p.get("Menu").and_then(|m| match &**m {
            Variant::ObjectPath(path) => Some(path.to_string()),
            _ => None,
        });
        // Some name a path where nothing is.
        item.menu.take_if(|m| m == "/" || m == "/NO_DBUSMENU");
        item.only_menu = matches!(p.get("ItemIsMenu").map(|v| &**v), Some(Variant::Bool(true)));
        if item.shown == shown {
            return;
        }
        match &shown {
            Some((message, pixels)) => self.host.send_with(message.clone(), pixels.clone()),
            None => self.host.send(ToHost::TrayRemove { id }),
        }
        item.shown = shown;
    }

    /// Also tells whether it is only a shape, to be drawn in the color of text.
    fn icon(&self, p: &Properties) -> (Vec<Image>, bool) {
        let attention = text(p, "Status").as_deref() == Some("NeedsAttention");
        let theme = text(p, "IconThemePath");
        for prefix in attention.then_some("Attention").into_iter().chain([""]) {
            if let Some(name) = text(p, &format!("{prefix}IconName")) {
                let images = icons::by_name(self.root, theme.as_deref(), Some(&name), None);
                if !images.is_empty() {
                    return (images, name.ends_with("-symbolic"));
                }
            }
            let pixmaps = p.get(&format!("{prefix}IconPixmap")).and_then(|v| v.try_clone().ok());
            let pixmaps = pixmaps.and_then(|v| Vec::<(i32, i32, Vec<u8>)>::try_from(v).ok()).unwrap_or_default();
            let images: Vec<_> = pixmaps.iter().filter_map(|(w, h, data)| icons::argb(*w, *h, data)).collect();
            if !images.is_empty() {
                return (images, false);
            }
        }
        (icons::by_name(self.root, None, None, text(p, "Id").as_deref()), false)
    }

    fn menu_of(&self, id: u16) -> Option<(String, String)> {
        let item = self.items.iter().find(|i| i.id == id)?;
        Some((item.owner.clone(), item.menu.clone()?))
    }

    fn click(&self, id: u16, button: TrayButton, x: i32, y: i32) -> Result<(), Error> {
        let Some(item) = self.items.iter().find(|i| i.id == id) else { return Ok(()) };
        let send = |method| self.call(&item.owner, &item.path, ITEM, method, &(x, y));
        match button {
            TrayButton::Left if !item.only_menu => {
                // Those with the Ayatana library have only a menu, but do not say so.
                if matches!(send("Activate"), Err(zbus::Error::MethodError(..) | zbus::Error::FDO(_))) && item.menu.is_some() {
                    self.show_menu(id, x, y)?;
                }
            }
            TrayButton::Middle => drop(send("SecondaryActivate")?),
            _ if item.menu.is_some() => self.show_menu(id, x, y)?,
            _ => drop(send("ContextMenu")?),
        }
        Ok(())
    }

    fn show_menu(&self, id: u16, x: i32, y: i32) -> Result<(), Error> {
        let (owner, menu) = self.menu_of(id).ok_or("no menu")?;
        // Lets the application fill it. Not all of them have this method.
        let about_to_show = |entry: i32| drop(self.call(&owner, &menu, MENU, "AboutToShow", &(entry,)));
        let layout = || -> Result<Vec<MenuEntry>, Error> {
            let everything = (0i32, -1i32, Vec::<&str>::new());
            let reply = self.call(&owner, &menu, MENU, "GetLayout", &everything)?;
            let (_, root) = reply.body().deserialize::<(u32, (i32, Properties, Vec<OwnedVariant>))>()?;
            Ok(root.2.iter().filter_map(|v| entry(v, 0)).collect())
        };
        about_to_show(0);
        let mut entries = layout()?;
        let unfilled = unfilled(&entries);
        if !unfilled.is_empty() {
            unfilled.into_iter().for_each(about_to_show);
            entries = layout()?;
        }
        if !entries.is_empty() {
            self.host.send(ToHost::TrayMenu { id, x, y, entries });
        }
        Ok(())
    }
}

/// A number that is the same in every session, unless another item has it.
fn free_id(name: &str, taken: impl Fn(u16) -> bool) -> u16 {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let mut id = hasher.finish() as u16;
    while id == 0 || taken(id) {
        id = id.wrapping_add(1);
    }
    id
}

fn string(v: &Variant) -> Option<String> {
    match v {
        Variant::Str(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

fn text(p: &Properties, name: &str) -> Option<String> {
    p.get(name).and_then(|v| string(v))
}

fn tooltip(p: &Properties) -> String {
    let title = text(p, "Title").or(text(p, "Id")).unwrap_or_default();
    // Name of an icon, its pixels, title, text
    let Some(Variant::Structure(s)) = p.get("ToolTip").map(|v| &**v) else { return title };
    let part = |i: usize| s.fields().get(i).and_then(string);
    let body = part(3).map(|t| without_markup(&t)).filter(|t| !t.is_empty());
    let lines: Vec<_> = [part(2).or(Some(title)), body].into_iter().flatten().filter(|l| !l.is_empty()).collect();
    lines.join("\n")
}

/// The text may have a few HTML tags.
pub fn without_markup(text: &str) -> String {
    let text = text.replace("<br>", "\n").replace("<br/>", "\n").replace("<br />", "\n");
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else { break };
        out += &rest[..start];
        rest = &rest[start + end + 1..];
    }
    out += rest;
    let out = out.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&");
    out.trim().to_string()
}

/// From (id, properties, children). None if it is hidden.
fn entry(v: &Variant, depth: usize) -> Option<MenuEntry> {
    const DEEPEST: usize = 8;
    let fields = match v {
        Variant::Variant(inner) => return entry(inner, depth),
        Variant::Structure(s) if depth < DEEPEST => s.fields(),
        _ => return None,
    };
    let [Variant::I32(id), Variant::Dict(properties), Variant::Array(children)] = fields else { return None };
    let get = |name: &str| {
        let is = |k: &Variant| matches!(k, Variant::Str(s) if s.as_str() == name);
        properties.iter().find(|(k, _)| is(k)).map(|(_, v)| match v {
            Variant::Variant(inner) => &**inner,
            v => v,
        })
    };
    let is = |name: &str, value: &str| get(name).and_then(string).as_deref() == Some(value);
    if matches!(get("visible"), Some(Variant::Bool(false))) {
        return None;
    }
    let on = matches!(get("toggle-state"), Some(Variant::I32(1)));
    Some(MenuEntry {
        id: *id,
        label: get("label").and_then(string).map(|l| mnemonic(&l)).unwrap_or_default(),
        separator: is("type", "separator"),
        enabled: !matches!(get("enabled"), Some(Variant::Bool(false))),
        checked: on && (is("toggle-type", "checkmark") || is("toggle-type", "radio")),
        radio: is("toggle-type", "radio"),
        submenu: is("children-display", "submenu")
            .then(|| children.inner().iter().filter_map(|c| entry(c, depth + 1)).collect()),
    })
}

/// Submenus that the application fills only on request.
fn unfilled(entries: &[MenuEntry]) -> Vec<i32> {
    let of = |e: &MenuEntry| match &e.submenu {
        Some(entries) if entries.is_empty() => vec![e.id],
        Some(entries) => unfilled(entries),
        None => Vec::new(),
    };
    entries.iter().flat_map(of).collect()
}

/// `_` before the letter to press becomes `&`, and `__` is a real one.
fn mnemonic(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' => out += "&&",
            '_' if chars.next_if_eq(&'_').is_some() => out.push('_'),
            '_' => out.push('&'),
            // Separates the shortcut in Windows menus.
            '\t' | '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(id: i32, properties: &[(&str, Variant<'static>)], children: Vec<Variant<'static>>) -> Variant<'static> {
        let properties: HashMap<String, Variant> =
            properties.iter().map(|(k, v)| (k.to_string(), v.try_clone().unwrap())).collect();
        Variant::new((id, properties, children))
    }

    #[test]
    fn menus_are_translated() {
        let hidden = layout(3, &[("visible", false.into())], vec![]);
        let radio = [("toggle-type", "radio".into()), ("toggle-state", 1i32.into()), ("enabled", false.into())];
        let children = vec![layout(2, &radio, vec![]), hidden, layout(4, &[("type", "separator".into())], vec![])];
        let menu = layout(1, &[("label", "_A__b & c".into()), ("children-display", "submenu".into())], children);
        let menu = entry(&menu, 0).unwrap();
        assert_eq!((menu.id, menu.label.as_str(), menu.enabled), (1, "&A_b && c", true));
        let inner = menu.submenu.as_ref().unwrap();
        assert_eq!(inner.len(), 2);
        assert!(inner[0].checked && inner[0].radio && !inner[0].enabled && inner[1].separator);
        assert!(unfilled(&[menu]).is_empty());
        let lazy = layout(7, &[("children-display", "submenu".into())], vec![]);
        assert_eq!(unfilled(&[entry(&lazy, 0).unwrap()]), [7]);
    }

    #[test]
    fn markup_is_removed() {
        assert_eq!(without_markup("<b>Up</b> &amp; running<br/>1 < 2"), "Up & running\n1 < 2");
    }

    #[test]
    fn numbers_are_stable_and_unique() {
        let first = free_id("app", |_| false);
        assert_eq!(first, free_id("app", |_| false));
        assert_ne!(first, free_id("app", |id| id == first));
    }
}
