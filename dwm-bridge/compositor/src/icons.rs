//! Window icons. Applications can send one, but most only say who they are, and
//! leave it to the desktop to look for their desktop file and its icon.
//!
//! The files are looked for where the application itself would, as it may come from
//! a place that only its environment knows, such as `nix shell`.

use crate::{
    paths::{open_inside, read_inside},
    scene,
    state::{App, Role},
};
use bridge_proto::{ToHost, WinId};
use resvg::{tiny_skia, usvg};
use smithay::{
    reexports::{
        calloop::channel,
        wayland_protocols::xdg::toplevel_icon::v1::server::{
            xdg_toplevel_icon_manager_v1::{self, XdgToplevelIconManagerV1},
            xdg_toplevel_icon_v1::{self, XdgToplevelIconV1},
        },
        wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource},
    },
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};
use std::{
    collections::HashMap,
    os::fd::AsRawFd,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        res::{self, ConnectionExt as _},
        xproto::{AtomEnum, ConnectionExt as _},
    },
};

/// What Windows asks for at common scales. Others are scaled down from the next one.
const SIZES: [u32; 11] = [16, 20, 24, 28, 32, 40, 48, 56, 64, 96, 128];
const LARGEST: u32 = 1024;

/// A square one, in premultiplied BGRA.
#[derive(Clone)]
pub struct Image {
    pub size: u32,
    pub pixels: Vec<u8>,
}

pub struct Icons {
    results: channel::Sender<(WinId, u32, Vec<Image>)>,
    /// Number of the latest search. Older ones no longer matter to their window.
    generation: u32,
    /// Where we see the root of the user's distro.
    root: String,
}

struct Search {
    /// Name from an icon theme, if the application has said so.
    icon: Option<String>,
    app_id: Option<String>,
    pid: Option<i32>,
    /// The X11 display that the window is from.
    display: Option<String>,
}

impl Icons {
    /// What the searches find arrives on the channel, for `icon_found`.
    pub fn new(root: String) -> (Self, channel::Channel<(WinId, u32, Vec<Image>)>) {
        let (results, rx) = channel::channel();
        (Icons { results, generation: 0, root }, rx)
    }
}

impl App {
    /// To be called when anything has changed that the icon depends on.
    pub fn update_icon(&mut self, win: WinId) {
        let Some(w) = self.windows.get(&win) else { return };
        let Role::Toplevel(t) = &w.role else { return };
        let surface = t.wl_surface().clone();
        let Given { name: icon, images } = w.own_icon.clone();
        let app_id = with_states(&surface, |s| {
            s.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone())
        });
        self.icons.generation += 1;
        let generation = self.icons.generation;
        self.windows.get_mut(&win).unwrap().icon = generation;
        if !images.is_empty() {
            return self.icon_found(win, generation, images);
        }
        let x11 = self.is_x11(&surface);
        let search = Search {
            icon,
            app_id,
            pid: surface
                .client()
                .filter(|_| !x11)
                .and_then(|c| c.get_credentials(&self.dh).ok())
                .map(|c| c.pid),
            display: self.xwayland.as_ref().filter(|_| x11).map(|x| x.name()),
        };
        let (results, root) = (self.icons.results.clone(), self.icons.root.clone());
        std::thread::spawn(move || results.send((win, generation, search.run(&root))));
    }

    pub fn icon_found(&mut self, win: WinId, generation: u32, images: Vec<Image>) {
        let current = self.windows.get(&win).is_some_and(|w| w.icon == generation);
        if !current || images.is_empty() {
            return; // Without one, the host shows that of the parent, or a general one.
        }
        let sizes = images.iter().map(|i| i.size).collect();
        self.host.send_with(ToHost::Icon { win, sizes }, images.into_iter().flat_map(|i| i.pixels).collect());
    }
}

/// What an application has said about the icon of a window.
#[derive(Default, Clone)]
pub struct Given {
    name: Option<String>,
    images: Vec<Image>,
}

/// An icon that is being put together. Frozen once a window has it.
#[derive(Default)]
pub struct Draft {
    icon: Mutex<Given>,
    used: AtomicBool,
}

/// Smithay has this protocol too. But version 0.7.1 keeps watching the buffers of an
/// icon that is gone, and disconnects clients that then destroy them, such as Qt.
pub fn offer_protocol(dh: &DisplayHandle) {
    dh.create_global::<App, XdgToplevelIconManagerV1, _>(1, ());
}

impl GlobalDispatch<XdgToplevelIconManagerV1, ()> for App {
    fn bind(
        _: &mut App,
        _: &DisplayHandle,
        _: &Client,
        manager: New<XdgToplevelIconManagerV1>,
        _: &(),
        init: &mut DataInit<'_, App>,
    ) {
        let manager = init.init(manager, ());
        [16, 32, 64].into_iter().for_each(|size| manager.icon_size(size));
        manager.done();
    }
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for App {
    fn request(
        app: &mut App,
        _: &Client,
        _: &XdgToplevelIconManagerV1,
        request: xdg_toplevel_icon_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, App>,
    ) {
        use xdg_toplevel_icon_manager_v1::Request;
        match request {
            Request::CreateIcon { id } => drop(init.init(id, Draft::default())),
            Request::SetIcon { toplevel, icon } => {
                let draft = icon.as_ref().and_then(|i| i.data::<Draft>());
                let given = draft.map(|d| {
                    d.used.store(true, Ordering::Relaxed);
                    d.icon.lock().unwrap().clone()
                });
                let surface = app.xdg.get_toplevel(&toplevel).map(|t| t.wl_surface().clone());
                let win = surface.and_then(|s| app.window_of(&s));
                if let Some(w) = win.and_then(|id| app.windows.get_mut(&id)) {
                    // Takes effect with the next commit.
                    w.new_icon = Some(given.unwrap_or_default());
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevelIconV1, Draft> for App {
    fn request(
        _: &mut App,
        _: &Client,
        icon: &XdgToplevelIconV1,
        request: xdg_toplevel_icon_v1::Request,
        draft: &Draft,
        _: &DisplayHandle,
        _: &mut DataInit<'_, App>,
    ) {
        use xdg_toplevel_icon_v1::{Error, Request};
        if matches!(request, Request::Destroy) {
            return;
        }
        if draft.used.load(Ordering::Relaxed) {
            return icon.post_error(Error::Immutable, "the icon belongs to a window already");
        }
        let mut given = draft.icon.lock().unwrap();
        match request {
            Request::SetName { icon_name } => given.name = Some(icon_name),
            // Whether it is meant for another scale does not matter, only its size does.
            Request::AddBuffer { buffer, .. } => match scene::buffer_pixels(&buffer) {
                Some(((w, h), pixels)) if w == h => {
                    let size = w as u32;
                    given.images.retain(|i| i.size != size);
                    if (1..=LARGEST).contains(&size) {
                        given.images.push(Image { size, pixels });
                    }
                }
                _ => icon.post_error(Error::InvalidBuffer, "not a square in shared memory"),
            },
            _ => {}
        }
    }
}

impl Search {
    fn run(self, distro: &str) -> Vec<Image> {
        let mut pid = self.pid;
        if let (Some(display), Some(class)) = (&self.display, &self.app_id) {
            match from_x11(display, class) {
                Ok((images, _)) if !images.is_empty() => return images,
                Ok((_, client)) => pid = client,
                Err(e) => tracing::debug!("cannot ask X11 for the icon of {class}: {e}"),
            }
        }
        let (env, program) = pid.map(process).unwrap_or_default();
        let exe = pid.and_then(|p| std::fs::read_link(format!("/proc/{p}/exe")).ok());
        let mut dirs = data_dirs(&env, program.as_deref(), exe.as_ref().and_then(|e| e.to_str()));
        dirs.extend(nixos_profiles(distro));
        // The application may be in a container, and see other files than we do.
        let roots = pid.map(|p| format!("/proc/{p}/root")).into_iter().chain([distro.to_string()]);
        let program = program.as_deref().and_then(|p| p.rsplit('/').next());
        for root in roots {
            let found = Files { root: &root, own: None, dirs: &dirs }.find(self.icon.as_deref(), self.app_id.as_deref(), program);
            if !found.is_empty() {
                return found;
            }
        }
        tracing::debug!("no icon for {:?}, {program:?}", self.app_id);
        Vec::new()
    }
}

/// For an icon that belongs to no window. `own` is a folder of the application.
pub fn by_name(root: &str, own: Option<&str>, icon: Option<&str>, app_id: Option<&str>) -> Vec<Image> {
    let mut dirs = data_dirs(&std::env::vars().collect(), None, None);
    dirs.extend(nixos_profiles(root));
    Files { root, own, dirs: &dirs }.find(icon, app_id, None)
}

/// Environment and name of a program. The kernel shows the former only if we run as
/// the same user and group.
fn process(pid: i32) -> (HashMap<String, String>, Option<String>) {
    let read = |file: &str| {
        let bytes = std::fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        String::from_utf8_lossy(&bytes).split('\0').map(String::from).collect::<Vec<_>>()
    };
    let env = read("environ").iter().filter_map(|v| v.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
    (env, read("cmdline").into_iter().next().filter(|p| !p.is_empty()))
}

/// What users of NixOS have for themselves.
fn nixos_profiles(root: &str) -> Vec<String> {
    let all = "/etc/profiles/per-user";
    let users = Files { root, own: None, dirs: &[] }.list(all);
    users.iter().map(|user| format!("{all}/{user}/share")).collect()
}

/// Folders with `applications` and `icons`, best first.
fn data_dirs(env: &HashMap<String, String>, program: Option<&str>, exe: Option<&str>) -> Vec<String> {
    let var = |name: &str| env.get(name).map(String::as_str).filter(|v| !v.is_empty());
    let mut dirs: Vec<String> = Vec::new();
    let home = var("XDG_DATA_HOME").map(String::from).or_else(|| Some(format!("{}/.local/share", var("HOME")?)));
    dirs.extend(home.iter().cloned());
    dirs.extend(var("XDG_DATA_DIRS").unwrap_or_default().split(':').map(String::from));
    // /somewhere/bin/program has its files in /somewhere/share. `nix shell` changes
    // nothing but PATH.
    let folder = |p: &str| p.rsplit_once('/').map(|(folder, _)| folder.to_string());
    let programs = [program, exe].into_iter().flatten().filter_map(folder);
    let path = var("PATH").unwrap_or_default().split(':').map(String::from);
    dirs.extend(programs.chain(path).filter_map(|bin| Some(format!("{}/share", bin.strip_suffix("/bin")?))));
    dirs.extend(home.map(|h| format!("{h}/flatpak/exports/share")));
    dirs.extend(var("USER").map(|u| format!("/etc/profiles/per-user/{u}/share")));
    dirs.extend(
        [
            "/usr/local/share",
            "/usr/share",
            "/var/lib/flatpak/exports/share",
            "/var/lib/snapd/desktop",
            "/run/current-system/sw/share",
            // The same, for the system distro, which does not see /run.
            "/nix/var/nix/profiles/system/sw/share",
        ]
        .map(String::from),
    );
    let mut seen = Vec::new();
    for dir in dirs {
        let dir = dir.trim_end_matches('/').to_string();
        if dir.starts_with('/') && !seen.contains(&dir) {
            seen.push(dir);
        }
    }
    seen
}

struct Files<'a> {
    root: &'a str,
    /// More icons, in the application's own folder.
    own: Option<&'a str>,
    dirs: &'a [String],
}

impl Files<'_> {
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        read_inside(self.root, path).ok()
    }

    fn find(&self, icon: Option<&str>, app_id: Option<&str>, program: Option<&str>) -> Vec<Image> {
        if let Some(found) = icon.map(|i| self.load(i)).filter(|f| !f.is_empty()) {
            return found;
        }
        for id in [app_id, program].into_iter().flatten().filter(|id| !id.is_empty() && !id.contains('/')) {
            let icon = self.desktop_icon(id);
            // Some have an icon by that name, but no desktop file.
            let found = self.load(icon.as_deref().unwrap_or(id));
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// The icon that a desktop file names for this application.
    fn desktop_icon(&self, id: &str) -> Option<String> {
        let read = |path: &str| Some(String::from_utf8_lossy(&self.read(path)?).into_owned());
        let exact = self.dirs.iter().find_map(|d| {
            let entry = read(&format!("{d}/applications/{id}.desktop"))?;
            desktop_key(&entry, "Icon").map(String::from)
        });
        exact.or_else(|| {
            // X11 applications in particular have other names than their files.
            self.dirs.iter().find_map(|d| {
                let dir = format!("{d}/applications");
                self.list(&dir).iter().find_map(|file| {
                    let stem = file.strip_suffix(".desktop")?;
                    let entry = read(&format!("{dir}/{file}"))?;
                    let same = stem.eq_ignore_ascii_case(id)
                        || desktop_key(&entry, "StartupWMClass").is_some_and(|c| c.eq_ignore_ascii_case(id));
                    desktop_key(&entry, "Icon").filter(|_| same).map(String::from)
                })
            })
        })
    }

    fn list(&self, path: &str) -> Vec<String> {
        let Ok(dir) = open_inside(self.root, path) else { return Vec::new() };
        let Ok(files) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else { return Vec::new() };
        let mut names: Vec<_> = files.flatten().filter_map(|f| f.file_name().into_string().ok()).collect();
        names.sort();
        names
    }

    /// An icon by its name in a theme, or its path. We do not know the user's theme,
    /// but applications have to put theirs into hicolor.
    fn load(&self, icon: &str) -> Vec<Image> {
        if icon.starts_with('/') {
            let Some(data) = self.read(icon) else { return Vec::new() };
            return match icon.rsplit('.').next() {
                Some("png") => png(&data).into_iter().collect(),
                Some("xpm") => xpm(&data).into_iter().collect(),
                _ => svg(&data),
            };
        }
        let known = |ext: &&str| [".png", ".svg", ".xpm"].contains(ext);
        let icon = icon.char_indices().rev().nth(3).filter(|(i, _)| known(&&icon[*i..])).map_or(icon, |(i, _)| &icon[..i]);
        if icon.is_empty() || icon.contains('/') {
            return Vec::new();
        }
        if let Some(own) = self.own {
            let images = self.flat(&format!("{own}/{icon}"));
            if !images.is_empty() {
                return images;
            }
        }
        let folders = || self.own.map(String::from).into_iter().chain(self.dirs.iter().map(|d| format!("{d}/icons")));
        for theme in ["hicolor", "Adwaita", "breeze"] {
            for dir in folders().map(|d| format!("{d}/{theme}")) {
                for kind in ["apps", "status"] {
                    let images = self.themed(&dir, kind, icon);
                    if !images.is_empty() {
                        return images;
                    }
                }
            }
        }
        for dir in self.dirs {
            let images = self.flat(&format!("{dir}/pixmaps/{icon}"));
            if !images.is_empty() {
                return images;
            }
        }
        Vec::new()
    }

    fn themed(&self, dir: &str, kind: &str, icon: &str) -> Vec<Image> {
        let sized = [64, 48, 32, 24, 22].map(|size| format!("{kind}/{size}"));
        for path in [format!("scalable/{kind}"), format!("symbolic/{kind}")].into_iter().chain(sized) {
            let images = self.read(&format!("{dir}/{path}/{icon}.svg")).map(|d| svg(&d)).unwrap_or_default();
            if !images.is_empty() {
                return images;
            }
        }
        [16, 22, 24, 32, 48, 64, 96, 128, 256, 512]
            .iter()
            .filter_map(|n| png(&self.read(&format!("{dir}/{n}x{n}/{kind}/{icon}.png"))?))
            .collect()
    }

    /// A file of any format. The path lacks the end of its name.
    fn flat(&self, path: &str) -> Vec<Image> {
        let images = self.read(&format!("{path}.svg")).map(|d| svg(&d)).unwrap_or_default();
        if !images.is_empty() {
            return images;
        }
        let image = self.read(&format!("{path}.png")).and_then(|d| png(&d));
        image.or_else(|| xpm(&self.read(&format!("{path}.xpm"))?)).into_iter().collect()
    }
}

/// A value from the main section of a desktop file.
fn desktop_key<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    entry
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim_end() == key)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

fn svg(data: &[u8]) -> Vec<Image> {
    // No other file is ever opened on behalf of the icon.
    let mut resolvers = usvg::Resolvers::default();
    resolvers.image_href.resolve_string = Box::new(|_, _, _| None);
    let tree = match usvg::Tree::from_data(data, &usvg::Options::default(), &resolvers) {
        Ok(tree) => tree,
        Err(e) => {
            tracing::debug!("unusable icon: {e}");
            return Vec::new();
        }
    };
    let (w, h) = (tree.size().width(), tree.size().height());
    let draw = |size: u32| {
        let scale = size as f32 / w.max(h);
        let (x, y) = ((size as f32 - w * scale) / 2., (size as f32 - h * scale) / 2.);
        let mut out = tiny_skia::Pixmap::new(size, size)?;
        resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale).post_translate(x, y), &mut out.as_mut());
        Some(Image { size, pixels: swap_red_blue(out.take()) })
    };
    SIZES.iter().filter_map(|s| draw(*s)).collect()
}

fn png(data: &[u8]) -> Option<Image> {
    let image = tiny_skia::Pixmap::decode_png(data).ok()?;
    let (w, h) = (image.width(), image.height());
    square(w, h, &swap_red_blue(image.take()))
}

/// C source with an array of strings: sizes, then colors, then rows of pixels.
fn xpm(data: &[u8]) -> Option<Image> {
    let mut strings = data.split(|b| *b == b'"').skip(1).step_by(2);
    let header = std::str::from_utf8(strings.next()?).ok()?;
    let mut numbers = header.split_whitespace().map(|n| n.parse::<u32>().ok());
    let mut number = || numbers.next()?;
    // The last one is the number of characters for each pixel.
    let (w, h, colors, chars) = (number()?, number()?, number()?, number()? as usize);
    if w > LARGEST || h > LARGEST || !(1..=8).contains(&chars) {
        return None;
    }
    let mut palette = HashMap::new();
    for _ in 0..colors {
        let (key, color) = strings.next()?.split_at_checked(chars)?;
        palette.insert(key, xpm_color(std::str::from_utf8(color).ok()?));
    }
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..h {
        let row = strings.next()?.get(..w as usize * chars)?;
        for key in row.chunks_exact(chars) {
            pixels.extend(palette.get(key)?);
        }
    }
    square(w, h, &pixels)
}

/// Takes the one for color screens from `s name m white c light blue`, as BGRA.
fn xpm_color(definition: &str) -> [u8; 4] {
    const KEYS: [&str; 5] = ["c", "g", "g4", "m", "s"];
    let words = definition.split_whitespace().skip_while(|w| *w != "c").skip(1);
    let name = words.take_while(|w| !KEYS.contains(w)).collect::<String>().to_lowercase();
    if name == "none" {
        return [0; 4];
    }
    // X11 also has 4 digits per channel, of which we need the first two.
    let name = match name.strip_prefix('#') {
        Some(hex) if hex.len() == 12 && hex.is_ascii() => format!("#{}{}{}", &hex[..2], &hex[4..6], &hex[8..10]),
        _ => name,
    };
    // The names in CSS are those of X11, with few exceptions.
    name.parse::<svgtypes::Color>().map_or([0, 0, 0, 255], |c| [c.blue, c.green, c.red, 255])
}

/// From rows of RGB or RGBA, where the last one may be shorter.
pub fn rgb(w: i32, h: i32, row: i32, alpha: bool, data: &[u8]) -> Option<Image> {
    let channels = if alpha { 4 } else { 3 };
    let (w, h, row) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?, usize::try_from(row).ok()?);
    let used = w as usize * channels;
    if w == 0 || w > LARGEST || h > LARGEST || row < used {
        return None;
    }
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        for p in data.get(y * row..y * row + used)?.chunks_exact(channels) {
            let a = if alpha { p[3] as u32 } else { 255 };
            pixels.extend([p[2], p[1], p[0], 255].map(|c| (c as u32 * a / 255) as u8));
        }
    }
    square(w, h, &pixels)
}

fn swap_red_blue(mut pixels: Vec<u8>) -> Vec<u8> {
    pixels.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
    pixels
}

/// Centers an image in a square.
fn square(w: u32, h: u32, pixels: &[u8]) -> Option<Image> {
    let size = w.max(h);
    if w == 0 || h == 0 || size > LARGEST || pixels.len() != (w * h * 4) as usize {
        return None;
    }
    let mut out = vec![0; (size * size * 4) as usize];
    let (x, y) = ((size - w) / 2, (size - h) / 2);
    for (i, row) in pixels.chunks_exact(w as usize * 4).enumerate() {
        let start = (((y + i as u32) * size + x) * 4) as usize;
        out[start..start + row.len()].copy_from_slice(row);
    }
    Some(Image { size, pixels: out })
}

/// Icon and process of the X11 window with this class. xwayland-satellite passes on
/// the class, but neither of those.
fn from_x11(display: &str, class: &str) -> Result<(Vec<Image>, Option<i32>), Box<dyn std::error::Error>> {
    let (conn, screen) = x11rb::connect(Some(display))?;
    let icon_atom = conn.intern_atom(false, b"_NET_WM_ICON")?.reply()?.atom;
    let mut pid = None;
    for window in conn.query_tree(conn.setup().roots[screen].root)?.reply()?.children {
        // The window may be gone by now.
        let Ok(name) = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?.reply() else {
            continue;
        };
        let mut names = name.value.split(|b| *b == 0);
        let instance = names.next().unwrap_or_default();
        if names.next().unwrap_or(instance) != class.as_bytes() {
            continue;
        }
        let property = conn.get_property(false, window, icon_atom, AtomEnum::CARDINAL, 0, 4 << 20)?.reply();
        let images = property.ok().and_then(|p| Some(net_wm_icon(&p.value32()?.collect::<Vec<_>>())));
        if let Some(images) = images.filter(|i| !i.is_empty()) {
            return Ok((images, None));
        }
        if pid.is_none() && conn.extension_information(res::X11_EXTENSION_NAME)?.is_some() {
            let spec = res::ClientIdSpec { client: window, mask: res::ClientIdMask::LOCAL_CLIENT_PID };
            pid = conn.res_query_client_ids(&[spec])?.reply().ok().and_then(|r| Some(*r.ids.first()?.value.first()? as i32));
        }
    }
    Ok((Vec::new(), pid))
}

/// From the notification area: like those of X11, but in network byte order.
pub fn argb(w: i32, h: i32, data: &[u8]) -> Option<Image> {
    let pixels = data.chunks_exact(4).map(|p| u32::from_be_bytes(p.try_into().unwrap()));
    let image: Vec<u32> = [w as u32, h as u32].into_iter().chain(pixels).collect();
    net_wm_icon(&image).into_iter().next()
}

/// Any number of images, each with its width and height before the pixels.
fn net_wm_icon(mut data: &[u32]) -> Vec<Image> {
    let mut images = Vec::new();
    while let [w, h, rest @ ..] = data {
        let Some(len) = w.checked_mul(*h).map(|n| n as usize).filter(|n| *n > 0 && *n <= rest.len()) else { break };
        let (pixels, next) = rest.split_at(len);
        let premultiplied: Vec<u8> = pixels
            .iter()
            .flat_map(|p| {
                let [b, g, r, a] = p.to_le_bytes();
                let m = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
                [m(b), m(g), m(r), a]
            })
            .collect();
        images.extend((w.max(h) <= &LARGEST).then(|| square(*w, *h, &premultiplied)).flatten());
        data = next;
    }
    images
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const RED: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4"><rect width="8" height="4" fill="#ff0000"/></svg>"##;

    #[test]
    fn icons_are_found_through_desktop_files() {
        let root = std::env::temp_dir().join(format!("dwm-bridge-icons-{}", std::process::id()));
        let at = |path: &str| root.join(path);
        for dir in ["store/share/applications", "store/share/icons/hicolor/scalable/apps", "run"] {
            fs::create_dir_all(at(dir)).unwrap();
        }
        let entry = "[Desktop Entry]\nName=App\nIcon = the-app.svg\nStartupWMClass=Odd\n[Desktop Action x]\nIcon=no\n";
        fs::write(at("store/share/applications/org.example.App.desktop"), entry).unwrap();
        fs::write(at("store/share/icons/hicolor/scalable/apps/the-app.svg"), RED).unwrap();
        // Leads elsewhere from outside, as in NixOS.
        symlink("/store", at("run/current")).unwrap();
        let env = [("XDG_DATA_DIRS", "relative:/run/current/share/"), ("PATH", "/opt/y/bin:/sbin:/opt/x/bin")];
        let env = env.map(|(k, v)| (k.to_string(), v.to_string())).into();
        let dirs = data_dirs(&env, Some("x"), Some("/opt/x/bin/x"));
        assert_eq!(dirs[..3], ["/run/current/share", "/opt/x/share", "/opt/y/share"]);
        let files = Files { root: root.to_str().unwrap(), own: None, dirs: &dirs };
        for id in ["org.example.App", "org.example.app", "odd", "the-app"] {
            assert_eq!(files.find(None, Some(id), None).len(), SIZES.len(), "{id}");
        }
        assert_eq!(files.find(Some("the-app"), None, None).len(), SIZES.len());
        assert_eq!(files.find(None, Some("unknown"), Some("odd")).len(), SIZES.len());
        assert!(files.find(Some("none"), Some("../the-app"), Some("x")).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drawings_are_centered_and_in_windows_order() {
        let image = &svg(RED.as_bytes())[0];
        let pixel = |y: usize| &image.pixels[(y * 16 + 8) * 4..][..4];
        assert_eq!((image.size, image.pixels.len()), (16, 16 * 16 * 4));
        assert_eq!((pixel(1), pixel(8), pixel(14)), (&[0; 4][..], &[0, 0, 255, 255][..], &[0; 4][..]));
        assert!(svg(b"<html/>").is_empty() && png(b"no").is_none());
    }

    #[test]
    fn xpm_images_are_read() {
        let file = br##"/* XPM */ static char *x[] = { "2 2 4 2", /* colors */
            "  c None", ".. s x m black c Light Blue", "a  c #f00", "b	c #12FF34FF56FF g white",
            "  ..", "a b	" };"##;
        let image = xpm(file).unwrap();
        assert_eq!(image.size, 2);
        assert_eq!(image.pixels, [0, 0, 0, 0, 230, 216, 173, 255, 0, 0, 255, 255, 0x56, 0x34, 0x12, 255]);
        for bad in [&b""[..], b"\"9 9 1 1\", \"a c red\", \"aaa\"", b"\"4000000000 9 1 1\"", b"\"1 1 1 1\", \"\""] {
            assert!(xpm(bad).is_none());
        }
    }

    #[test]
    fn x11_icons_are_premultiplied_and_checked() {
        let images = net_wm_icon(&[1, 1, 0x80ff0040, 2, 1, 0xff010203, 0, 9, 9, 0]);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].pixels, [32, 0, 128, 128]);
        assert_eq!((images[1].size, &images[1].pixels[..4]), (2, &[3, 2, 1, 255][..]));
        assert!(net_wm_icon(&[u32::MAX, u32::MAX, 1]).is_empty());
    }
}
