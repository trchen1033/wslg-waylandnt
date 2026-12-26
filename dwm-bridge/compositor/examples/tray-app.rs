//! For test.sh: an icon in the notification area that prints what happens to it.
//! With "menu-only" it has nothing to activate, like those of the Ayatana library.

use std::collections::HashMap;
use zbus::{block_on, connection::Builder, interface, object_server::SignalEmitter, Connection, OwnedVariant, Variant};

struct Item {
    active: bool,
}

struct Common;

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    async fn activate(&mut self, x: i32, y: i32, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        println!("activate {x} {y}");
        self.active = true;
        let _ = Self::new_tool_tip(&emitter).await;
        let _ = Self::new_icon(&emitter).await;
    }
    fn secondary_activate(&self, _x: i32, _y: i32) {
        println!("middle");
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "tray-app"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        if self.active { "Changed" } else { "Test" }
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        vec![(16, 16, [255, 255, 0, 0].repeat(256))]
    }
    #[zbus(property)]
    fn menu(&self) -> zbus::OwnedObjectPath {
        zbus::ObjectPath::try_from("/Menu").unwrap().into()
    }
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Common {
    #[zbus(property)]
    fn id(&self) -> &str {
        "tray-app-menu"
    }
    #[zbus(property)]
    fn menu(&self) -> zbus::OwnedObjectPath {
        zbus::ObjectPath::try_from("/Menu").unwrap().into()
    }
}

/// The submenu is only filled when it is about to be shown.
struct Menu {
    filled: bool,
}

type Layout = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

fn entry(id: i32, properties: &[(&str, &str)], children: Vec<Layout>) -> Layout {
    let own = |v: Variant<'_>| v.try_to_owned().unwrap();
    let properties = properties.iter().map(|(k, v)| (k.to_string(), own(Variant::from(*v)))).collect();
    (id, properties, children.into_iter().map(|c| own(Variant::new(c))).collect())
}

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn about_to_show(&mut self, id: i32) -> bool {
        self.filled |= id == 20;
        id == 20
    }
    fn get_layout(&self, _parent: i32, _depth: i32, _properties: Vec<String>) -> (u32, Layout) {
        let inner = if self.filled { vec![entry(21, &[("label", "_Inner")], vec![])] } else { vec![] };
        let entries = vec![
            entry(10, &[("label", "_First")], vec![]),
            entry(11, &[("type", "separator")], vec![]),
            entry(20, &[("label", "_More"), ("children-display", "submenu")], inner),
        ];
        (1, entry(0, &[("children-display", "submenu")], entries))
    }
    fn event(&self, id: i32, kind: String, _data: OwnedVariant, _time: u32) {
        println!("{kind} {id}");
    }
}

async fn run() -> zbus::Result<Connection> {
    let builder = Builder::session().serve_at("/Menu", Menu { filled: false });
    let bus = match std::env::args().nth(1).as_deref() {
        Some("menu-only") => builder.serve_at("/Own/Path", Common),
        _ => builder.serve_at("/StatusNotifierItem", Item { active: false }),
    };
    let bus = bus.build().await?;
    let name = match std::env::args().nth(1).as_deref() {
        Some("menu-only") => "/Own/Path".to_string(),
        _ => bus.unique_name().unwrap().to_string(),
    };
    let watcher = "org.kde.StatusNotifierWatcher";
    bus.call_method(Some(watcher), "/StatusNotifierWatcher", Some(watcher), "RegisterStatusNotifierItem", &(name,)).await?;
    Ok(bus)
}

fn main() {
    let _bus = block_on(run()).unwrap();
    println!("registered");
    loop {
        std::thread::park();
    }
}
