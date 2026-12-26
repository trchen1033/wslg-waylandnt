//! Wire protocol between the Linux compositor and the Windows host.
//!
//! Each frame is `u32 header_len | u32 payload_len | postcard header | payload`.
//! Payloads are raw BGRA pixels. Scene pixels normally travel through memory
//! shared by both sides instead (see `ToHost::SharedMemory`), which leaves the
//! payload empty; the payload is the fallback when that memory is missing or full.
//!
//! Coordinates are Wayland logical pixels unless a field says otherwise. The
//! host alone converts to physical pixels, using the DPI of the window.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const VERSION: u32 = 13;
const MAX_HEADER: usize = 512 << 20; // What is on the clipboard is part of it.
const MAX_PAYLOAD: usize = 1 << 30;

pub type WinId = u32;
pub type SurfId = u32;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// One wl_surface in a window, listed bottom to top.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Node {
    pub surf: SurfId,
    /// Position and size relative to the window's root surface.
    pub dst: Rect,
    /// Source crop (x, y, w, h) in buffer pixels.
    pub src: [f64; 4],
    /// Buffer size in pixels.
    pub buf: (i32, i32),
    pub alpha: bool,
    /// Changed regions in buffer pixels; tightly packed in the pixel data in this order.
    pub damage: Vec<Rect>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum StateRequest {
    Maximize,
    Unmaximize,
    Fullscreen,
    Unfullscreen,
    Minimize,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum ImeMode {
    /// The IME draws its own composition window at the text cursor.
    OverTheSpot,
    /// The composition string is forwarded and drawn by the application.
    Inline,
}

/// What can be copied or dragged from one side to the other.
#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct Contents {
    /// With Linux line endings.
    pub text: Option<String>,
    /// Windows paths. The compositor alone knows how to translate them.
    pub files: Vec<String>,
    /// As on the Windows clipboard. The compositor translates this as well.
    pub html: Option<Vec<u8>>,
    pub rtf: Option<Vec<u8>>,
    /// A PNG file, or from Linux also one of another type that Windows knows.
    pub image: Option<Vec<u8>>,
}

/// The fields of `Contents`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    Files,
    Html,
    Rtf,
    Image,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::Files, Kind::Text, Kind::Html, Kind::Rtf, Kind::Image];
}

impl Contents {
    pub fn is_empty(&self) -> bool {
        self.kinds().is_empty()
    }

    pub fn kinds(&self) -> Vec<Kind> {
        let has = |kind: &Kind| match kind {
            Kind::Text => self.text.is_some(),
            Kind::Files => !self.files.is_empty(),
            Kind::Html => self.html.is_some(),
            Kind::Rtf => self.rtf.is_some(),
            Kind::Image => self.image.is_some(),
        };
        Kind::ALL.into_iter().filter(has).collect()
    }
}

/// Messages end up in logs, where this has no place.
impl std::fmt::Debug for Contents {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Contents({:?})", self.kinds())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ToHost {
    Config { ime: ImeMode, no_activate: bool, test_hooks: bool },
    /// Name and size of a section object that WSL maps into both the VM and
    /// Windows. Answered by `ToCompositor::SharedMemoryReady`.
    SharedMemory { name: String, size: u64 },
    CreateToplevel { win: WinId, parent: Option<WinId> },
    CreatePopup { win: WinId, parent: WinId, x: i32, y: i32 },
    MovePopup { win: WinId, x: i32, y: i32 },
    Destroy { win: WinId },
    DropSurface { surf: SurfId },
    Title { win: WinId, title: String },
    AppId { win: WinId, app_id: String },
    /// Edge lengths of square images, whose pixels follow in the payload.
    Icon { win: WinId, sizes: Vec<u32> },
    /// true: standard Windows caption and frame. false: the client draws its own
    /// title bar; Windows still supplies shadow, rounding, snap and resize.
    NativeFrame { win: WinId, native: bool },
    /// Zero means unlimited.
    SizeLimits { win: WinId, min: (i32, i32), max: (i32, i32) },
    State { win: WinId, req: StateRequest },
    /// Brings a window to the foreground, as far as Windows allows it.
    Activate { win: WinId },
    StartMove { win: WinId },
    /// xdg_toplevel.resize_edge
    StartResize { win: WinId, edge: u32 },
    /// Atomically replaces the contents of a window. `crop` is the part of the
    /// root surface that fills the client area. `acked` is the `seq` of the last
    /// `Configure` that the client had applied.
    /// Pixel data is at `shm` (offset, length) in shared memory, or else in the
    /// payload. The range may be reused once the scene is `Presented`.
    Scene {
        win: WinId,
        serial: u32,
        acked: u32,
        crop: Rect,
        nodes: Vec<Node>,
        shm: Option<(u64, u64)>,
    },
    /// CSS cursor name; None hides the cursor.
    CursorShape(Option<String>),
    CursorImage { w: i32, h: i32, hot: (i32, i32) },
    /// Text cursor rectangle of the focused text field, relative to the root
    /// surface of its window. None disables the IME.
    TextInput(Option<TextField>),
    ClipboardWrite(Contents),
    /// Answered by `ToCompositor::ClipboardContents`.
    ClipboardRead { id: u32, kind: Kind },
    /// An application drags something, with the mouse button held. From here on
    /// Windows is in charge. While the pointer is over our windows it is reported
    /// as usual, and the button is released when the drag has ended. The image is
    /// in the payload, if there is one: its size, and the position of the pointer in it.
    StartDrag { contents: Contents, image: Option<((i32, i32), (i32, i32))> },
    /// Whether the application under the pointer would take what is being dragged.
    DropFeedback { accepted: bool },
    /// An application is going to play sound. Windows shows the name in its mixer.
    AudioOpen { id: u32, name: String },
    /// Sound in the payload: 32 bit float, 48 kHz, stereo.
    AudioPlay { id: u32 },
    /// What has been sent is still played.
    AudioClose { id: u32 },
    /// Turns the microphone on or off.
    AudioRecord(bool),
    /// Adds an icon to the notification area of the taskbar, or changes it. Square
    /// images are in the payload as for `Icon`. A symbolic one is only a shape.
    TrayItem { id: u16, tooltip: String, sizes: Vec<u32>, symbolic: bool },
    TrayRemove { id: u16 },
    /// Shows the menu of such an icon, at a position in physical pixels. A choice is
    /// answered by `ToCompositor::TrayChosen`.
    TrayMenu { id: u16, x: i32, y: i32, entries: Vec<MenuEntry> },
    /// An application wants attention. Windows plays its own sound for that.
    Bell,
    /// Shows a notification, in place of the one with the same number. Its image is in the
    /// payload, as for `Icon`.
    Notify { id: u32, notification: Notification },
    NotifyClose { id: u32 },
    /// What the application of a window can handle. For anything else Windows should act as
    /// if it was the mouse, which is also how it starts.
    DirectInput { win: WinId, touch: bool, pen: bool },
    /// Keeps the pointer in a part of the client area, or where it is. From here on its
    /// movements are also reported as `PointerRelative`.
    ConstrainPointer { win: WinId, area: Option<Rect> },
    /// Sets the pointer free, and may put it somewhere first.
    ReleasePointer { to: Option<(WinId, f64, f64)> },
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Notification {
    /// Identifies the application. The user can change settings for each one.
    pub app: String,
    /// What it calls itself.
    pub name: String,
    pub title: String,
    pub body: String,
    /// A click on it is an action too, called "default".
    pub default: bool,
    /// Names and labels of the buttons.
    pub actions: Vec<(String, String)>,
    /// Stays on the screen until the user has seen it.
    pub critical: bool,
    pub long: bool,
    pub silent: bool,
    /// Not to be kept when it leaves the screen.
    pub transient: bool,
    pub image: Option<u32>,
}

/// Private messages do not belong into a log.
impl std::fmt::Debug for Notification {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Notification {{ app: {:?}, actions: {}, image: {:?} }}", self.app, self.actions.len(), self.image)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum TrayButton {
    Left,
    Middle,
    Right,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MenuEntry {
    pub id: i32,
    /// `&` comes before the letter that chooses it.
    pub label: String,
    pub separator: bool,
    pub enabled: bool,
    pub checked: bool,
    /// The mark is a dot, not a tick.
    pub radio: bool,
    pub submenu: Option<Vec<MenuEntry>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct TextField {
    pub win: WinId,
    pub cursor: Rect,
    /// The application can show a composition itself.
    pub inline: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Monitor {
    pub id: u64,
    pub name: String,
    /// Physical pixels.
    pub rect: Rect,
    pub refresh_mhz: i32,
    pub scale: f64,
    pub primary: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Sym {
    None,
    Char(char),
    Dead(char),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct KeyEntry {
    pub code: u16,
    /// Plain, Shift, AltGr, Shift+AltGr
    pub levels: [Sym; 4],
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Configure {
    pub win: WinId,
    pub seq: u32,
    /// (0, 0) lets the client choose.
    pub size: (i32, i32),
    pub maximized: bool,
    pub fullscreen: bool,
    pub resizing: bool,
    pub activated: bool,
    pub scale: f64,
    pub monitor: u64,
    /// Monitor work area relative to the client area; used to place popups.
    pub bounds: Rect,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct PenState {
    pub x: f64,
    pub y: f64,
    /// 0 to 1
    pub pressure: f64,
    /// In degrees, to the right and towards the user.
    pub tilt: (f64, f64),
    /// It touches the surface.
    pub contact: bool,
    /// The button on its side
    pub barrel: bool,
    pub eraser: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ToCompositor {
    Hello { version: u32, token: String },
    SharedMemoryReady,
    Monitors(Vec<Monitor>),
    Configure(Configure),
    /// The scene has reached the screen.
    Presented { win: WinId, serial: u32 },
    CloseRequest { win: WinId },
    /// A click on a title bar or similar: open menus should close.
    DismissPopups,
    PointerMotion { win: WinId, x: f64, y: f64 },
    PointerLeave,
    /// From the mouse itself, in its own units and without acceleration.
    PointerRelative { dx: i32, dy: i32 },
    /// evdev button code
    PointerButton { code: u32, pressed: bool },
    /// 120 units per wheel notch, Wayland sign convention.
    PointerAxis { horizontal: i32, vertical: i32 },
    /// Whether there is a touch screen, or a pen. Initially there is nothing.
    Digitizers { touch: bool, pen: bool },
    /// `id` stays the same while that finger is down.
    Touch { win: WinId, id: u32, x: f64, y: f64, phase: TouchPhase },
    /// Forget about all fingers.
    TouchCancel,
    Pen { win: WinId, state: PenState },
    /// It is too far away, or elsewhere.
    PenLeave,
    KeyboardFocus { win: Option<WinId>, caps: bool, num: bool },
    /// evdev key code
    Key { code: u16, pressed: bool },
    Keymap { keys: Vec<KeyEntry>, repeat_delay: i32, repeat_rate: i32 },
    /// Cursor is a byte offset into `text`.
    ImePreedit { text: String, cursor: i32 },
    ImeCommit { text: String },
    /// Something was copied on Windows. The contents are only sent on request.
    ClipboardChanged { kinds: Vec<Kind> },
    ClipboardContents { id: u32, contents: Contents },
    /// Something from another Windows application is dragged into a window.
    /// Followed by `PointerMotion`, and then `DragLeave` or `DragDrop`.
    DragEnter { win: WinId, x: f64, y: f64, contents: Contents },
    DragLeave,
    DragDrop,
    /// On an icon in the notification area, in physical pixels.
    TrayClick { id: u16, button: TrayButton, x: i32, y: i32 },
    TrayChosen { id: u16, entry: i32 },
    NotificationInvoked { id: u32, action: String },
    /// 1: expired, 2: by the user, 3: by `NotifyClose`, 4: for another reason
    NotificationClosed { id: u32, reason: u32 },
    /// Whether a device is open for the application. It is opened when there is
    /// sound, which takes a while, and closed after some silence.
    AudioDevice { id: u32, open: bool },
    /// Sent every second while an application plays. `reserve_us` is the least
    /// that was in store, and `latency_us` the time until new sound is heard.
    AudioTiming { id: u32, reserve_us: u32, latency_us: u32 },
    /// 32 bit float, 48 kHz, mono
    AudioRecorded { pcm: Vec<u8> },
}

fn bad(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T, payload: &[u8]) -> io::Result<()> {
    let body = postcard::to_stdvec(msg).map_err(bad)?;
    let mut head = Vec::with_capacity(8 + body.len());
    head.extend((body.len() as u32).to_le_bytes());
    head.extend((payload.len() as u32).to_le_bytes());
    head.extend(body);
    w.write_all(&head)?;
    w.write_all(payload)
}

pub fn read_msg<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<(T, Vec<u8>)> {
    let mut lens = [0u8; 8];
    r.read_exact(&mut lens)?;
    let head_len = u32::from_le_bytes(lens[..4].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(lens[4..].try_into().unwrap()) as usize;
    if head_len > MAX_HEADER || payload_len > MAX_PAYLOAD {
        return Err(bad("oversized message"));
    }
    let mut head = vec![0; head_len];
    r.read_exact(&mut head)?;
    let mut payload = Vec::with_capacity(payload_len);
    r.take(payload_len as u64).read_to_end(&mut payload)?;
    if payload.len() != payload_len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok((postcard::from_bytes(&head).map_err(bad)?, payload))
}

/// Logical to physical length, as wp_fractional_scale_v1 defines it.
pub fn to_physical(logical: i32, scale: f64) -> i32 {
    (logical as f64 * scale).round() as i32
}

/// Smallest logical length that covers `physical` pixels, so a window never
/// shows a gap at its right or bottom edge. Inverse of `to_physical` for any
/// length that `to_physical` can produce when scale >= 1.
pub fn to_logical(physical: i32, scale: f64) -> i32 {
    let mut l = (physical as f64 / scale).floor() as i32 - 1;
    while to_physical(l, scale) < physical {
        l += 1;
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_round_trips() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 3.0] {
            for l in 1..4000 {
                assert_eq!(to_logical(to_physical(l, scale), scale), l);
            }
            for p in 1..4000 {
                let covered = to_physical(to_logical(p, scale), scale);
                assert!(covered >= p && covered - p <= scale.ceil() as i32, "{p} at {scale}");
            }
        }
    }

    #[test]
    fn framing_round_trips() {
        let mut buf = Vec::new();
        write_msg(&mut buf, &ToHost::CursorImage { w: 1, h: 1, hot: (0, 0) }, &[1, 2, 3, 4]).unwrap();
        write_msg(&mut buf, &ToHost::Destroy { win: 7 }, &[]).unwrap();
        let mut r = &buf[..];
        let (m, p) = read_msg::<ToHost>(&mut r).unwrap();
        assert!(matches!(m, ToHost::CursorImage { w: 1, .. }) && p == [1, 2, 3, 4]);
        assert!(matches!(read_msg::<ToHost>(&mut r).unwrap().0, ToHost::Destroy { win: 7 }));
        assert!(read_msg::<ToHost>(&mut r).is_err());
    }
}
