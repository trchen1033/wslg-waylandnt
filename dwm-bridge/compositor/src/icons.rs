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
    delegate_xdg_toplevel_icon,
    reexports::{
        calloop::channel, wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        wayland_server::{protocol::wl_surface::WlSurface, Resource},
    },
    wayland::{
        compositor::with_states,
        shell::xdg::XdgToplevelSurfaceData,
        xdg_toplevel_icon::{ToplevelIconCachedState, XdgToplevelIconHandler},
    },
};
use std::{collections::HashMap, os::fd::AsRawFd};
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
pub struct Image {
    size: u32,
    pixels: Vec<u8>,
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
        let (icon, images, app_id) = with_states(&surface, |s| {
            let mut state = s.cached_state.get::<ToplevelIconCachedState>();
            let state = state.current();
            let images: Vec<_> = state
                .buffers()
                .iter()
                .filter_map(|(buffer, _)| scene::buffer_pixels(buffer))
                .filter(|((w, h), _)| w == h && *w as u32 <= LARGEST)
                .map(|((w, _), pixels)| Image { size: w as u32, pixels })
                .collect();
            let app_id =
                s.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone());
            (state.icon_name().map(String::from), images, app_id)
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

impl XdgToplevelIconHandler for App {
    fn set_icon(&mut self, _: XdgToplevel, surface: WlSurface) {
        // Takes effect with the next commit.
        if let Some(w) = self.window_of(&surface).and_then(|id| self.windows.get_mut(&id)) {
            w.new_icon = true;
        }
    }
}
delegate_xdg_toplevel_icon!(App);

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
        let dirs = data_dirs(&env, program.as_deref(), exe.as_ref().and_then(|e| e.to_str()));
        // The application may be in a container, and see other files than we do.
        let roots = pid.map(|p| format!("/proc/{p}/root")).into_iter().chain([distro.to_string()]);
        let program = program.as_deref().and_then(|p| p.rsplit('/').next());
        for root in roots {
            let found = Files { root: &root, dirs: &dirs }.find(self.icon.as_deref(), self.app_id.as_deref(), program);
            if !found.is_empty() {
                return found;
            }
        }
        tracing::debug!("no icon for {:?}, {program:?}", self.app_id);
        Vec::new()
    }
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
        for theme in ["hicolor", "Adwaita", "breeze"] {
            for dir in self.dirs.iter().map(|d| format!("{d}/icons/{theme}")) {
                for path in ["scalable/apps", "apps/64", "apps/48", "apps/32"] {
                    let images = self.read(&format!("{dir}/{path}/{icon}.svg")).map(|d| svg(&d)).unwrap_or_default();
                    if !images.is_empty() {
                        return images;
                    }
                }
                let images: Vec<_> = [16, 22, 24, 32, 48, 64, 96, 128, 256, 512]
                    .iter()
                    .filter_map(|n| png(&self.read(&format!("{dir}/{n}x{n}/apps/{icon}.png"))?))
                    .collect();
                if !images.is_empty() {
                    return images;
                }
            }
        }
        for dir in self.dirs.iter().map(|d| format!("{d}/pixmaps/{icon}")) {
            let images = self.read(&format!("{dir}.svg")).map(|d| svg(&d)).unwrap_or_default();
            if !images.is_empty() {
                return images;
            }
            let image = self.read(&format!("{dir}.png")).and_then(|d| png(&d));
            if let Some(image) = image.or_else(|| xpm(&self.read(&format!("{dir}.xpm"))?)) {
                return vec![image];
            }
        }
        Vec::new()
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
        let files = Files { root: root.to_str().unwrap(), dirs: &dirs };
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
