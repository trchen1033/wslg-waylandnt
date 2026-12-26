//! Window management and input.
//!
//! Win32 calls can re-enter the window procedure, so no RefCell borrow may be
//! held across one. Per-window state lives in Cells for that reason.

use crate::{audio, clipboard, data, gfx::*, ime::Ime, keyboard, net::HvSocket, private_desktop, shm::SharedMemory};
use bridge_proto::*;
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    rc::Rc,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};
use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::{Dwm::*, Gdi::*};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::{
    Com::{CoInitializeEx, StructuredStorage::PROPVARIANT, COINIT_MULTITHREADED},
    DataExchange::{AddClipboardFormatListener, GetClipboardOwner},
    Diagnostics::Debug,
    LibraryLoader::GetModuleHandleW,
    Ole::OleInitialize,
    Registry::*,
};
use windows::Win32::UI::{
    Controls::{MARGINS, WM_MOUSELEAVE},
    HiDpi::*,
    Input::KeyboardAndMouse::*,
    Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
    WindowsAndMessaging::*,
};

mod drag;
mod icon;
mod pointer;
mod toast;
mod touch;
mod tray;

type Error = Box<dyn std::error::Error>;

const WM_INBOX: u32 = WM_APP;
/// Test hook: wParam 1 starts a composition, 2 commits one.
const WM_TEST_IME: u32 = WM_APP + 1;
/// Test hook: as if the window had moved to a monitor with DPI wParam.
const WM_TEST_DPI: u32 = WM_APP + 2;
/// Test hook: compare held keys with the real keyboard from now on.
const WM_TEST_CHECK_KEYS: u32 = WM_APP + 3;
/// Test hook: a step of a drag, see `App::test_drag`.
const WM_TEST_DRAG: u32 = WM_APP + 4;
/// From an icon in the notification area.
const WM_TRAY: u32 = WM_APP + 5;
/// Test hook, for the window of the notification area: wParam is a notification, lParam a
/// button of it, or -1 when it is dismissed.
const WM_TEST_TOAST: u32 = WM_APP + 6;
/// Test hook: wParam 1 moves the mouse by lParam, 0 returns the size of the area that the
/// pointer is kept in.
const WM_TEST_POINTER: u32 = WM_APP + 7;
/// Test hook: a finger or a pen, see `App::test_touch`.
const WM_TEST_TOUCH: u32 = WM_APP + 8;
const TOPLEVEL_CLASS: PCWSTR = w!("WlBridgeToplevel");
const POPUP_CLASS: PCWSTR = w!("WlBridgePopup");

struct Win {
    id: WinId,
    hwnd: HWND,
    toplevel: bool,
    parent: Option<WinId>,
    target: Target,
    native: Cell<bool>,
    scale: Cell<f64>,
    crop: Cell<Rect>,
    /// Popup origin relative to the parent's client area.
    origin: Cell<(i32, i32)>,
    shown: Cell<bool>,
    sizing: Cell<bool>,
    seq: Cell<u32>,
    acked: Cell<u32>,
    last: RefCell<Option<Configure>>,
    limits: Cell<((i32, i32), (i32, i32))>,
    fullscreen: Cell<Option<WINDOWPLACEMENT>>,
    /// Scene whose completion is withheld while minimized, so clients stop drawing.
    held: Cell<Option<u32>>,
    icon: icon::Icon,
    /// Whether the application handles touch screens, and pens.
    direct_input: Cell<(bool, bool)>,
}

struct App {
    vm_id: String,
    /// Message-only window that receives compositor messages and owns the
    /// clipboard contents we put there.
    hub: HWND,
    gfx: Gfx,
    ime: Ime,
    inbox: mpsc::Receiver<(ToHost, Vec<u8>)>,
    out: mpsc::Sender<ToCompositor>,
    pacer: mpsc::Sender<(WinId, u32)>,
    shm: RefCell<Option<SharedMemory>>,
    wins: RefCell<HashMap<WinId, Rc<Win>>>,
    focus: Cell<Option<WinId>>,
    /// Keys pressed as far as the client knows: evdev code and virtual key.
    keys: RefCell<HashMap<u16, VIRTUAL_KEY>>,
    /// Off in tests, whose key presses are only messages.
    check_keys: Cell<bool>,
    buttons: RefCell<HashSet<u32>>,
    pointer_inside: Cell<bool>,
    cursor: Cell<HCURSOR>,
    cursor_owned: Cell<bool>,
    ime_mode: Cell<ImeMode>,
    text_input: Cell<Option<TextField>>,
    no_activate: Cell<bool>,
    test_hooks: Cell<bool>,
    last_vk_packet: Cell<bool>,
    monitors: RefCell<Vec<Monitor>>,
    drag: drag::Drag,
    tray: tray::Tray,
    pointer: pointer::Pointer,
    touch: touch::Touch,
    toasts: toast::Toasts,
    toast_serial: Cell<u32>,
}

thread_local!(static APP: OnceCell<&'static App> = const { OnceCell::new() });

pub fn run() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().collect();
    let (vm_id, port) = match &args[1..] {
        [vm_id, port] => (vm_id, port),
        [vm_id, port, flag] if flag == "--private-desktop" => {
            private_desktop::enter()?;
            (vm_id, port)
        }
        _ => return Err("usage: wlhost <vm-id> <port>, with a token on stdin".into()),
    };
    let mut token = String::new();
    BufReader::new(std::io::stdin()).read_line(&mut token)?;
    let sock = HvSocket::connect(vm_id, port.parse()?)?;
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        OleInitialize(None)?;
        let instance = GetModuleHandleW(None)?.into();
        for class in [TOPLEVEL_CLASS, POPUP_CLASS] {
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                hIcon: LoadIconW(None, IDI_APPLICATION)?,
                lpszClassName: class,
                ..Default::default()
            });
        }
        // Must exist before the reader thread posts to it.
        let inbox_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            POPUP_CLASS,
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )?;

        let (out, out_rx) = mpsc::channel::<ToCompositor>();
        let mut writer = sock.duplicate();
        std::thread::spawn(move || {
            for m in out_rx {
                if write_msg(&mut writer, &m, &[]).is_err() {
                    break;
                }
            }
        });
        let (play_tx, play_rx) = mpsc::channel();
        let (record_tx, record_rx) = mpsc::channel();
        let (play_out, record_out) = (out.clone(), out.clone());
        std::thread::spawn(move || audio::playback(play_rx, play_out));
        std::thread::spawn(move || audio::recording(record_rx, record_out));
        let (in_tx, inbox) = mpsc::channel();
        let target = inbox_hwnd.0 as usize;
        std::thread::spawn(move || {
            let mut r = BufReader::with_capacity(1 << 18, sock);
            loop {
                let msg = read_msg::<ToHost>(&mut r);
                let done = msg.is_err();
                match msg {
                    // Kept off the main thread, which may be busy.
                    Ok((m @ (ToHost::AudioOpen { .. } | ToHost::AudioPlay { .. } | ToHost::AudioClose { .. }), pcm)) => {
                        let _ = play_tx.send((m, pcm));
                        continue;
                    }
                    Ok((ToHost::AudioRecord(on), _)) => {
                        let _ = record_tx.send(on);
                        continue;
                    }
                    Ok(m) => {
                        if let ToHost::Config { test_hooks, .. } = m.0 {
                            audio::LOOPBACK.store(test_hooks, Ordering::Relaxed);
                        }
                        let _ = in_tx.send(m);
                    }
                    Err(_) => {}
                }
                let hwnd = HWND(target as *mut _);
                let _ = PostMessageW(Some(hwnd), WM_INBOX, WPARAM(done as usize), LPARAM(0));
                if done {
                    break;
                }
            }
        });
        let (pacer, scenes) = mpsc::channel::<(WinId, u32)>();
        let pace_out = out.clone();
        std::thread::spawn(move || {
            while let Ok(first) = scenes.recv() {
                let mut batch = vec![first];
                batch.extend(scenes.try_iter());
                // Returns after DWM's next frame, i.e. in step with the display.
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(16));
                }
                for (win, serial) in batch {
                    let _ = pace_out.send(ToCompositor::Presented { win, serial });
                }
            }
        });

        let app: &'static App = Box::leak(Box::new(App {
            vm_id: vm_id.clone(),
            hub: inbox_hwnd,
            gfx: Gfx::new()?,
            ime: Default::default(),
            inbox,
            out,
            pacer,
            shm: Default::default(),
            wins: Default::default(),
            focus: Default::default(),
            keys: Default::default(),
            check_keys: Cell::new(true),
            buttons: Default::default(),
            pointer_inside: Default::default(),
            cursor: Cell::new(LoadCursorW(None, IDC_ARROW)?),
            cursor_owned: Default::default(),
            ime_mode: Cell::new(ImeMode::OverTheSpot),
            text_input: Default::default(),
            no_activate: Default::default(),
            test_hooks: Default::default(),
            last_vk_packet: Default::default(),
            monitors: Default::default(),
            drag: Default::default(),
            tray: Default::default(),
            pointer: Default::default(),
            touch: Default::default(),
            toasts: Default::default(),
            toast_serial: Default::default(),
        }));
        APP.with(|a| a.set(app).ok());
        app.send(ToCompositor::Hello { version: VERSION, token: token.trim().into() });
        app.send_monitors();
        app.send(keyboard::keymap());
        AddClipboardFormatListener(inbox_hwnd)?;
        app.send(clipboard_changed());

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        app.tray_clear();
        app.toasts.clear();
    }
    Ok(())
}

fn clipboard_changed() -> ToCompositor {
    ToCompositor::ClipboardChanged { kinds: clipboard::kinds() }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(app) = APP.with(|a| a.get().copied()) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    if msg == WM_INBOX {
        if wp.0 != 0 {
            PostQuitMessage(0);
        }
        app.drain_inbox();
        return LRESULT(0);
    }
    if msg == WM_CLIPBOARDUPDATE && hwnd == app.hub {
        // Not for what came from the compositor in the first place.
        if GetClipboardOwner().ok() != Some(app.hub) {
            app.send(clipboard_changed());
        }
        return LRESULT(0);
    }
    if hwnd == app.tray.window.get() {
        return app.tray_message(msg, wp, lp).unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp));
    }
    let id = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as WinId;
    let win = app.wins.borrow().get(&id).cloned();
    match win.and_then(|w| app.message(&w, msg, wp, lp)) {
        Some(r) => r,
        None => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn dark_mode() -> bool {
    !registry_flag(w!("AppsUseLightTheme"))
}

/// A setting of the colors of Windows. On if it is missing.
fn registry_flag(name: PCWSTR) -> bool {
    let (mut value, mut len) = (1u32, 4u32);
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut len),
        );
    }
    value != 0
}

fn lo(v: isize) -> i32 {
    v as i16 as i32
}
fn hi(v: isize) -> i32 {
    (v >> 16) as i16 as i32
}

impl Win {
    fn client_size(&self) -> (i32, i32) {
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        (r.right, r.bottom)
    }
    fn client_origin(&self) -> POINT {
        let mut p = POINT::default();
        let _ = unsafe { ClientToScreen(self.hwnd, &mut p) };
        p
    }
    fn style(&self) -> WINDOW_STYLE {
        WINDOW_STYLE(unsafe { GetWindowLongPtrW(self.hwnd, GWL_STYLE) } as u32)
    }
    fn floating(&self) -> bool {
        self.fullscreen.get().is_none()
            && unsafe { !IsZoomed(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() }
    }
    /// Outer window size for a client size in physical pixels.
    fn outer(&self, w: i32, h: i32) -> (i32, i32) {
        if !self.native.get() || self.fullscreen.get().is_some() {
            return (w, h);
        }
        let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
        unsafe {
            let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32);
            let _ = AdjustWindowRectExForDpi(&mut r, self.style(), false, ex, GetDpiForWindow(self.hwnd));
        }
        (r.right - r.left, r.bottom - r.top)
    }
}

impl App {
    fn send(&self, m: ToCompositor) {
        let _ = self.out.send(m);
    }

    fn win(&self, id: WinId) -> Option<Rc<Win>> {
        self.wins.borrow().get(&id).cloned()
    }

    fn drain_inbox(&self) {
        while let Ok((m, payload)) = self.inbox.try_recv() {
            self.handle(m, payload);
        }
    }

    fn handle(&self, m: ToHost, payload: Vec<u8>) {
        if let Err(e) = self.try_handle(m, payload) {
            eprintln!("wlhost: {e}");
        }
    }

    fn try_handle(&self, m: ToHost, payload: Vec<u8>) -> Result<(), Error> {
        match m {
            ToHost::Config { ime, no_activate, test_hooks } => {
                self.ime_mode.set(ime);
                self.no_activate.set(no_activate);
                self.test_hooks.set(test_hooks);
                self.check_keys.set(!test_hooks);
                self.send_digitizers();
            }
            ToHost::SharedMemory { name, size } => {
                *self.shm.borrow_mut() = Some(SharedMemory::open(&self.vm_id, &name, size)?);
                self.send(ToCompositor::SharedMemoryReady);
            }
            ToHost::CreateToplevel { win, parent } => self.create(win, parent, None)?,
            ToHost::CreatePopup { win, parent, x, y } => self.create(win, Some(parent), Some((x, y)))?,
            ToHost::MovePopup { win, x, y } => {
                if let Some(w) = self.win(win) {
                    w.origin.set((x, y));
                    if w.shown.get() {
                        self.place_popup(&w);
                    }
                }
            }
            ToHost::Destroy { win } => {
                let w = self.wins.borrow_mut().remove(&win);
                if self.focus.get() == Some(win) {
                    self.focus.set(None);
                    self.keys.borrow_mut().clear();
                }
                if let Some(w) = w {
                    if let Some(serial) = w.held.take() {
                        let _ = self.pacer.send((win, serial));
                    }
                    drag::revoke(&w);
                    unsafe { DestroyWindow(w.hwnd)? };
                }
            }
            ToHost::DropSurface { surf } => self.gfx.drop_surface(surf),
            ToHost::Title { win, title } => {
                if let Some(w) = self.win(win) {
                    unsafe { SetWindowTextW(w.hwnd, &HSTRING::from(title))? };
                }
            }
            ToHost::AppId { win, app_id } => {
                // Gives each application its own taskbar group.
                if let Some(w) = self.win(win) {
                    unsafe {
                        let store: IPropertyStore = SHGetPropertyStoreForWindow(w.hwnd)?;
                        let id = format!("WlBridge.{}", app_id.replace(' ', "_"));
                        store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(id.as_str()))?;
                    }
                }
            }
            ToHost::Icon { win, sizes } => {
                if let Some(w) = self.win(win) {
                    w.icon.set(&w, icon::images(&sizes, &payload)?);
                }
            }
            ToHost::NativeFrame { win, native } => {
                if let Some(w) = self.win(win) {
                    if w.native.replace(native) != native {
                        self.refresh_frame(&w)?;
                    }
                }
            }
            ToHost::SizeLimits { win, min, max } => {
                if let Some(w) = self.win(win) {
                    w.limits.set((min, max));
                }
            }
            ToHost::State { win, req } => {
                if let Some(w) = self.win(win) {
                    self.set_state(&w, req)?;
                }
            }
            ToHost::Activate { win } => {
                if let Some(w) = self.win(win).filter(|_| !self.no_activate.get()) {
                    let _ = unsafe { SetForegroundWindow(w.hwnd) };
                }
            }
            ToHost::StartMove { win } => self.start_move(win, HTCAPTION),
            ToHost::StartResize { win, edge } => {
                let hit = match edge {
                    1 => HTTOP,
                    2 => HTBOTTOM,
                    4 => HTLEFT,
                    5 => HTTOPLEFT,
                    6 => HTBOTTOMLEFT,
                    8 => HTRIGHT,
                    9 => HTTOPRIGHT,
                    10 => HTBOTTOMRIGHT,
                    _ => return Ok(()),
                };
                self.start_move(win, hit);
            }
            ToHost::Scene { win, serial, acked, crop, nodes, shm } => {
                let Some(w) = self.win(win) else {
                    let _ = self.pacer.send((win, serial));
                    return Ok(());
                };
                let result = match shm {
                    Some((offset, len)) => {
                        let shm = self.shm.borrow();
                        let pixels = shm.as_ref().and_then(|s| s.range(offset, len)).unwrap_or(&[]);
                        self.gfx.apply(&w.target, crop, w.scale.get(), &nodes, pixels)
                    }
                    None => self.gfx.apply(&w.target, crop, w.scale.get(), &nodes, &payload),
                };
                w.crop.set(crop);
                w.acked.set(acked);
                let shown = result.map_err(Error::from).and_then(|_| self.present(&w));
                // Always answer, or the client would wait for its frame callback forever.
                if unsafe { IsIconic(w.hwnd) }.as_bool() {
                    w.held.set(Some(serial));
                } else {
                    let _ = self.pacer.send((win, serial));
                }
                shown?;
            }
            ToHost::CursorShape(name) => {
                let cursor = match name {
                    Some(n) => unsafe { LoadCursorW(None, cursor_id(&n))? },
                    None => HCURSOR::default(),
                };
                self.set_cursor(cursor, false);
            }
            ToHost::CursorImage { w, h, hot } => {
                self.set_cursor(make_cursor(w, h, hot, payload)?, true);
            }
            ToHost::TextInput(field) => {
                self.text_input.set(field);
                self.update_ime();
            }
            ToHost::ClipboardWrite(contents) => clipboard::write(self.hub, &contents)?,
            ToHost::ClipboardRead { id, kind } => {
                let result = clipboard::read(self.hub, kind);
                let out = self.out.clone();
                // Always answer, or the paste would hang.
                let answer = move |contents| drop(out.send(ToCompositor::ClipboardContents { id, contents }));
                match result {
                    Ok(contents) if kind == Kind::Image => {
                        std::thread::spawn(move || {
                            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                            answer(data::finish(contents));
                        });
                    }
                    result => {
                        answer(result.as_ref().cloned().unwrap_or_default());
                        result?;
                    }
                }
            }
            ToHost::StartDrag { contents, image } => self.start_drag(&contents, image, &payload)?,
            ToHost::DropFeedback { accepted } => self.drag.answer(accepted),
            ToHost::TrayItem { id, tooltip, sizes, symbolic } => {
                self.tray_item(id, tooltip, icon::images(&sizes, &payload)?, symbolic)?
            }
            ToHost::TrayRemove { id } => self.tray_remove(id),
            ToHost::TrayMenu { id, x, y, entries } => self.tray_menu(id, x, y, &entries)?,
            ToHost::Bell => {
                // Tests should not make noise.
                if !self.test_hooks.get() {
                    let _ = unsafe { Debug::MessageBeep(MB_OK) };
                }
            }
            ToHost::Notify { id, notification } => self.toast(id, notification, &payload)?,
            ToHost::DirectInput { win, touch, pen } => {
                if let Some(w) = self.win(win) {
                    w.direct_input.set((touch, pen));
                }
            }
            ToHost::ConstrainPointer { win, area } => self.constrain_pointer(win, area),
            ToHost::ReleasePointer { to } => self.release_pointer(to),
            ToHost::NotifyClose { id } => self.toasts.close(id, &self.out),
            // The reader thread has dealt with these.
            ToHost::AudioOpen { .. }
            | ToHost::AudioPlay { .. }
            | ToHost::AudioClose { .. }
            | ToHost::AudioRecord(_) => {}
        }
        Ok(())
    }

    fn create(&self, id: WinId, parent: Option<WinId>, popup: Option<(i32, i32)>) -> Result<(), Error> {
        let parent_win = parent.and_then(|p| self.win(p));
        let owner = parent_win.as_ref().map(|p| p.hwnd);
        let (class, style, ex) = if popup.is_some() {
            // Never activated: the toplevel keeps the focus and an active title bar.
            (POPUP_CLASS, WS_POPUP, WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP)
        } else {
            (TOPLEVEL_CLASS, WS_OVERLAPPEDWINDOW, WS_EX_NOREDIRECTIONBITMAP)
        };
        unsafe {
            let hwnd = CreateWindowExW(
                ex,
                class,
                None,
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                owner,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?;
            let dark = dark_mode();
            let on = BOOL::from(dark);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
            if popup.is_some() {
                let corners = DWMWCP_DONOTROUND;
                let _ =
                    DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const corners).cast(), 4);
            }
            Ime::detach(hwnd);
            let scale = match (&popup, &parent_win) {
                (Some(_), Some(p)) => p.scale.get(),
                _ => GetDpiForWindow(hwnd) as f64 / 96.,
            };
            let win = Rc::new(Win {
                id,
                hwnd,
                toplevel: popup.is_none(),
                parent,
                target: self.gfx.target(hwnd, dark)?,
                native: Cell::new(popup.is_none()),
                scale: Cell::new(scale),
                crop: Default::default(),
                origin: Cell::new(popup.unwrap_or_default()),
                shown: Default::default(),
                sizing: Default::default(),
                seq: Default::default(),
                acked: Default::default(),
                last: Default::default(),
                limits: Default::default(),
                fullscreen: Default::default(),
                held: Default::default(),
                icon: Default::default(),
                direct_input: Default::default(),
            });
            self.wins.borrow_mut().insert(id, win.clone());
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, id as isize);
            if let Err(e) = APP.with(|a| drag::register(a.get().unwrap(), &win)) {
                eprintln!("wlhost: cannot drop on this window: {e}");
            }
            if win.toplevel {
                // Until it gets its own, if ever.
                if let Some(p) = &parent_win {
                    win.icon.set(&win, p.icon.images());
                }
                self.configure(&win);
                self.send_digitizers();
            }
        }
        Ok(())
    }

    /// Makes an applied scene visible, sizing the window to it where Windows
    /// is not the one in charge of the size.
    fn present(&self, w: &Rc<Win>) -> Result<(), Error> {
        let (crop, scale) = (w.crop.get(), w.scale.get());
        let want = (to_physical(crop.w, scale), to_physical(crop.h, scale));
        let have = w.client_size();
        self.gfx.show_background(
            &w.target,
            w.toplevel && w.shown.get() && (have.0 > want.0 + scale as i32 || have.1 > want.1 + scale as i32),
        )?;
        self.gfx.commit()?;
        if !w.toplevel {
            self.place_popup(w);
            return Ok(());
        }
        let first = !w.shown.replace(true);
        let logical = (to_logical(have.0, scale), to_logical(have.1, scale));
        let resize = w.floating()
            && !w.sizing.get()
            && w.acked.get() == w.seq.get()
            && logical != (crop.w, crop.h);
        if first || resize {
            let (cx, cy) = w.outer(want.0, want.1);
            unsafe {
                SetWindowPos(w.hwnd, None, 0, 0, cx, cy, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)?;
                if first {
                    if self.no_activate.get() {
                        let _ = ShowWindow(w.hwnd, SW_SHOWNOACTIVATE);
                    } else {
                        let _ = ShowWindow(w.hwnd, SW_SHOWNORMAL);
                        let _ = SetForegroundWindow(w.hwnd);
                    }
                }
            }
            self.configure(w);
        }
        Ok(())
    }

    fn place_popup(&self, w: &Win) {
        let Some(parent) = w.parent.and_then(|p| self.win(p)) else { return };
        let (o, s, crop) = (parent.client_origin(), w.scale.get(), w.crop.get());
        let (x, y) = w.origin.get();
        w.shown.set(true);
        let _ = unsafe {
            SetWindowPos(
                w.hwnd,
                Some(HWND_TOP),
                o.x + to_physical(x, s),
                o.y + to_physical(y, s),
                to_physical(crop.w, s),
                to_physical(crop.h, s),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
    }

    /// Reports the window's size and state to the compositor if they changed.
    fn configure(&self, w: &Win) {
        if !w.toplevel || unsafe { IsIconic(w.hwnd) }.as_bool() {
            return;
        }
        let scale = w.scale.get();
        let (cw, ch) = w.client_size();
        let origin = w.client_origin();
        let (monitor, info) = unsafe {
            let m = MonitorFromWindow(w.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(m, &mut info);
            (m.0 as u64, info)
        };
        let fullscreen = w.fullscreen.get().is_some();
        let area = if fullscreen { info.rcMonitor } else { info.rcWork };
        let logical = |v: i32| (v as f64 / scale) as i32;
        let mut c = Configure {
            win: w.id,
            seq: 0,
            size: if w.shown.get() || !w.floating() {
                (to_logical(cw, scale).max(1), to_logical(ch, scale).max(1))
            } else {
                (0, 0)
            },
            maximized: unsafe { IsZoomed(w.hwnd) }.as_bool() && !fullscreen,
            fullscreen,
            resizing: w.sizing.get(),
            activated: self.focus.get() == Some(w.id),
            scale,
            monitor,
            bounds: Rect {
                x: logical(area.left - origin.x),
                y: logical(area.top - origin.y),
                w: logical(area.right - area.left),
                h: logical(area.bottom - area.top),
            },
        };
        let same = w.last.borrow().as_ref().is_some_and(|l| {
            (l.size, l.maximized, l.fullscreen, l.resizing, l.activated, l.scale, l.monitor, l.bounds)
                == (c.size, c.maximized, c.fullscreen, c.resizing, c.activated, c.scale, c.monitor, c.bounds)
        });
        if same {
            return;
        }
        w.seq.set(w.seq.get() + 1);
        c.seq = w.seq.get();
        *w.last.borrow_mut() = Some(c.clone());
        self.send(ToCompositor::Configure(c));
    }

    /// During an interactive resize, gives the client a moment to draw at the
    /// new size so that frame and contents move together.
    fn wait_for_content(&self, w: &Win) {
        let deadline = Instant::now() + Duration::from_millis(40);
        while w.acked.get() != w.seq.get() {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.inbox.recv_timeout(left) {
                Ok((m, payload)) => self.handle(m, payload),
                Err(_) => break,
            }
        }
    }

    fn refresh_frame(&self, w: &Win) -> Result<(), Error> {
        unsafe {
            // Keeps the DWM shadow and rounded corners on windows without a caption.
            let bottom = if w.native.get() { 0 } else { 1 };
            DwmExtendFrameIntoClientArea(w.hwnd, &MARGINS { cyBottomHeight: bottom, ..Default::default() })?;
            SetWindowPos(
                w.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(())
    }

    fn set_state(&self, w: &Rc<Win>, req: StateRequest) -> Result<(), Error> {
        unsafe {
            match req {
                StateRequest::Maximize => {
                    w.shown.set(true);
                    let _ = ShowWindow(w.hwnd, SW_MAXIMIZE);
                }
                StateRequest::Unmaximize => {
                    if IsZoomed(w.hwnd).as_bool() {
                        let _ = ShowWindow(w.hwnd, SW_RESTORE);
                    }
                }
                StateRequest::Minimize => {
                    let _ = ShowWindow(w.hwnd, SW_MINIMIZE);
                }
                StateRequest::Fullscreen if w.fullscreen.get().is_none() => {
                    let mut place =
                        WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                    GetWindowPlacement(w.hwnd, &mut place)?;
                    let mut info =
                        MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    let _ = GetMonitorInfoW(MonitorFromWindow(w.hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
                    w.fullscreen.set(Some(place));
                    let style = (w.style() & !WS_OVERLAPPEDWINDOW) | WS_POPUP;
                    SetWindowLongPtrW(w.hwnd, GWL_STYLE, style.0 as isize);
                    let r = info.rcMonitor;
                    let show = if w.shown.get() { SWP_SHOWWINDOW } else { SWP_NOACTIVATE };
                    let (cx, cy) = (r.right - r.left, r.bottom - r.top);
                    SetWindowPos(w.hwnd, Some(HWND_TOP), r.left, r.top, cx, cy, SWP_FRAMECHANGED | show)?;
                }
                StateRequest::Unfullscreen => {
                    if let Some(place) = w.fullscreen.take() {
                        let style = (w.style() & !WS_POPUP) | WS_OVERLAPPEDWINDOW;
                        SetWindowLongPtrW(w.hwnd, GWL_STYLE, style.0 as isize);
                        if w.shown.get() {
                            SetWindowPlacement(w.hwnd, &place)?;
                        }
                        self.refresh_frame(w)?;
                    }
                }
                _ => {}
            }
        }
        self.configure(w);
        Ok(())
    }

    /// Hands a client-initiated move or resize to the normal Windows loop, so
    /// snapping and drag-to-maximize work.
    fn start_move(&self, id: WinId, hit: u32) {
        let Some(w) = self.win(id) else { return };
        if self.move_by_touch(&w, hit) {
            return;
        }
        self.release_buttons();
        unsafe {
            let _ = ReleaseCapture();
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            if GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 {
                let at = LPARAM(((p.y as u16 as isize) << 16) | p.x as u16 as isize);
                let _ = PostMessageW(Some(w.hwnd), WM_NCLBUTTONDOWN, WPARAM(hit as usize), at);
            }
        }
    }

    fn release_buttons(&self) {
        let held: Vec<u32> = self.buttons.borrow_mut().drain().collect();
        for code in held {
            self.send(ToCompositor::PointerButton { code, pressed: false });
        }
    }

    fn set_cursor(&self, cursor: HCURSOR, owned: bool) {
        let old = self.cursor.replace(cursor);
        let old_owned = self.cursor_owned.replace(owned);
        unsafe {
            if self.pointer_inside.get() {
                SetCursor(Some(cursor));
            }
            if old_owned {
                let _ = DestroyIcon(HICON(old.0));
            }
        }
    }

    fn update_ime(&self) {
        let Some(focus) = self.focus.get().and_then(|f| self.win(f)) else { return };
        let field = self.text_input.get().and_then(|field| {
            let w = self.win(field.win)?;
            let mut top = w.clone();
            while !top.toplevel {
                top = self.win(top.parent?)?;
            }
            if top.id != focus.id {
                return None;
            }
            let mode = if field.inline { self.ime_mode.get() } else { ImeMode::OverTheSpot };
            self.ime.mode.set(mode);
            Some((w.hwnd, field.cursor, w.crop.get(), w.scale.get()))
        });
        self.ime.set_caret(focus.hwnd, field);
    }

    fn send_monitors(&self) {
        unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
            (*(out.0 as *mut Vec<HMONITOR>)).push(m);
            true.into()
        }
        let mut handles = Vec::<HMONITOR>::new();
        let monitors = unsafe {
            let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut handles as isize));
            handles
                .into_iter()
                .map(|m| {
                    let mut info = MONITORINFOEXW::default();
                    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                    let _ = GetMonitorInfoW(m, (&raw mut info).cast());
                    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
                    let _ = EnumDisplaySettingsW(
                        PCWSTR(info.szDevice.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut mode,
                    );
                    let (mut dpi, mut dpi_y) = (96, 96);
                    let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
                    let r = info.monitorInfo.rcMonitor;
                    let name = String::from_utf16_lossy(&info.szDevice);
                    Monitor {
                        id: m.0 as u64,
                        name: name.trim_matches(|c| "\0\\.".contains(c)).into(),
                        rect: Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top },
                        refresh_mhz: mode.dmDisplayFrequency.max(1) as i32 * 1000,
                        scale: dpi as f64 / 96.,
                        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                    }
                })
                .collect::<Vec<_>>()
        };
        if *self.monitors.borrow() != monitors {
            *self.monitors.borrow_mut() = monitors.clone();
            self.send(ToCompositor::Monitors(monitors));
        }
    }

    fn message(&self, w: &Rc<Win>, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        const DONE: Option<LRESULT> = Some(LRESULT(0));
        let hwnd = w.hwnd;
        if (WM_IME_SETCONTEXT..=WM_IME_KEYUP).contains(&msg)
            || (WM_IME_STARTCOMPOSITION..=WM_IME_COMPOSITION).contains(&msg)
        {
            return self.ime.message(hwnd, msg, wp, lp, &|m| self.send(m));
        }
        if (WM_POINTERUPDATE..=WM_POINTERCAPTURECHANGED).contains(&msg) || msg == touch::WM_TABLET_QUERYSYSTEMGESTURESTATUS {
            return self.pointer_message(w, msg, wp);
        }
        match msg {
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_CLOSE => {
                self.send(ToCompositor::CloseRequest { win: w.id });
                return DONE;
            }
            WM_NCCALCSIZE if w.toplevel && !w.native.get() && wp.0 != 0 => {
                // The whole window is client area. A maximized window extends
                // past the monitor by the frame width; take that back.
                if unsafe { IsZoomed(hwnd) }.as_bool() && w.fullscreen.get().is_none() {
                    unsafe {
                        let dpi = GetDpiForWindow(hwnd);
                        let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                        let (cx, cy) = (
                            GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad,
                            GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad,
                        );
                        let r = &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                        r.left += cx;
                        r.right -= cx;
                        r.top += cy;
                        r.bottom -= cy;
                    }
                }
                return DONE;
            }
            WM_NCHITTEST if w.toplevel && !w.native.get() => {
                return Some(LRESULT(self.frameless_hit(w, lo(lp.0), hi(lp.0)) as isize));
            }
            WM_GETMINMAXINFO if w.toplevel => {
                let ((min_w, min_h), (max_w, max_h)) = w.limits.get();
                let s = w.scale.get();
                let info = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
                let min = w.outer(to_physical(min_w, s), to_physical(min_h, s));
                let max = w.outer(to_physical(max_w, s), to_physical(max_h, s));
                info.ptMinTrackSize.x = info.ptMinTrackSize.x.max(min.0);
                info.ptMinTrackSize.y = info.ptMinTrackSize.y.max(min.1);
                if max_w > 0 {
                    info.ptMaxTrackSize.x = max.0;
                }
                if max_h > 0 {
                    info.ptMaxTrackSize.y = max.1;
                }
                return DONE;
            }
            WM_SIZE if w.toplevel => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    if let Some(serial) = w.held.take() {
                        let _ = self.pacer.send((w.id, serial));
                    }
                    self.configure(w);
                    if w.sizing.get() && w.shown.get() {
                        self.wait_for_content(w);
                    }
                }
                return DONE;
            }
            WM_MOVE if w.toplevel => {
                self.configure(w);
                self.update_ime();
                return DONE;
            }
            WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE if w.toplevel => {
                w.sizing.set(msg == WM_ENTERSIZEMOVE);
                self.configure(w);
                return DONE;
            }
            WM_DPICHANGED if w.toplevel => {
                w.scale.set((wp.0 & 0xffff) as f64 / 96.);
                w.icon.refresh(w);
                let r = unsafe { *(lp.0 as *const RECT) };
                let (cx, cy) = (r.right - r.left, r.bottom - r.top);
                let _ = unsafe {
                    SetWindowPos(hwnd, None, r.left, r.top, cx, cy, SWP_NOZORDER | SWP_NOACTIVATE)
                };
                self.configure(w);
                self.send_monitors();
                return DONE;
            }
            WM_DISPLAYCHANGE => {
                self.send_monitors();
                self.configure(w);
            }
            WM_INPUTLANGCHANGE => self.send(keyboard::keymap()),
            WM_SETFOCUS if w.toplevel => {
                self.focus.set(Some(w.id));
                self.clip_pointer();
                let on = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } & 1 != 0;
                self.send(ToCompositor::KeyboardFocus {
                    win: Some(w.id),
                    caps: on(VK_CAPITAL),
                    num: on(VK_NUMLOCK),
                });
                self.configure(w);
                self.update_ime();
                return DONE;
            }
            WM_KILLFOCUS if w.toplevel => {
                self.ime.set_caret(hwnd, None);
                self.focus.set(None);
                self.clip_pointer();
                self.keys.borrow_mut().clear();
                self.send(ToCompositor::KeyboardFocus { win: None, caps: false, num: false });
                self.configure(w);
                return DONE;
            }
            WM_MOUSEACTIVATE if !w.toplevel => return Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN => self.send(ToCompositor::DismissPopups),
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => return self.key(msg, wp, lp),
            WM_CHAR => {
                // Characters injected without a key: emoji panel, touch
                // keyboard, voice typing. Ordinary keys were already sent.
                if self.last_vk_packet.get() {
                    self.send_packet_char(wp.0 as u16);
                }
                return DONE;
            }
            WM_DEADCHAR | WM_SYSCHAR | WM_SYSDEADCHAR => return DONE,
            WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT => {
                unsafe { SetCursor(Some(self.cursor.get())) };
                return Some(LRESULT(1));
            }
            WM_MOUSEMOVE => {
                if !self.pointer_inside.replace(true) {
                    unsafe { SetCursor(Some(self.cursor.get())) };
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // In tests the real pointer is elsewhere, so Windows would report
                // that it left right after every move.
                if !self.test_hooks.get() {
                    let _ = unsafe { TrackMouseEvent(&mut track) };
                }
                self.motion(w, lp);
                return DONE;
            }
            WM_INPUT => self.raw_input(lp),
            WM_WINDOWPOSCHANGED => self.clip_pointer(),
            WM_MOUSELEAVE => {
                self.pointer_inside.set(false);
                if !self.drag.is_own() {
                    self.send(ToCompositor::PointerLeave);
                }
                return DONE;
            }
            WM_LBUTTONDOWN => return self.button(w, 0x110, true, lp),
            WM_LBUTTONUP => return self.button(w, 0x110, false, lp),
            WM_RBUTTONDOWN => return self.button(w, 0x111, true, lp),
            WM_RBUTTONUP => return self.button(w, 0x111, false, lp),
            WM_MBUTTONDOWN => return self.button(w, 0x112, true, lp),
            WM_MBUTTONUP => return self.button(w, 0x112, false, lp),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let code = if hi(wp.0 as isize) == 1 { 0x113 } else { 0x114 };
                self.button(w, code, msg == WM_XBUTTONDOWN, lp);
                return Some(LRESULT(1));
            }
            WM_CAPTURECHANGED => {
                self.release_buttons();
                return DONE;
            }
            WM_MOUSEWHEEL => {
                let vertical = -hi(wp.0 as isize);
                self.send(ToCompositor::PointerAxis { horizontal: 0, vertical });
                return DONE;
            }
            WM_MOUSEHWHEEL => {
                let horizontal = hi(wp.0 as isize);
                self.send(ToCompositor::PointerAxis { horizontal, vertical: 0 });
                return DONE;
            }
            WM_TEST_IME if self.test_hooks.get() => {
                let ok = self.ime.test_compose(hwnd, "にほんご", wp.0 == 2);
                return Some(LRESULT(ok as isize));
            }
            WM_TEST_POINTER if self.test_hooks.get() => return Some(LRESULT(self.test_pointer(wp.0, lp.0))),
            WM_DEVICECHANGE => self.send_digitizers(),
            WM_TEST_TOUCH if self.test_hooks.get() => self.test_touch(w, wp.0, lp.0),
            WM_TEST_CHECK_KEYS if self.test_hooks.get() => self.check_keys.set(true),
            WM_TEST_DRAG if self.test_hooks.get() => {
                let app = APP.with(|a| *a.get().unwrap());
                let result = app.test_drag(w, wp.0, lo(lp.0), hi(lp.0));
                return Some(LRESULT(result.inspect_err(|e| eprintln!("wlhost: {e}")).unwrap_or(false) as isize));
            }
            WM_TEST_DPI if self.test_hooks.get() => {
                let mut r = RECT::default();
                let _ = unsafe { GetWindowRect(hwnd, &mut r) };
                let k = wp.0 as f64 / 96. / w.scale.get();
                r.right = r.left + ((r.right - r.left) as f64 * k) as i32;
                r.bottom = r.top + ((r.bottom - r.top) as f64 * k) as i32;
                let dpi = WPARAM(wp.0 << 16 | wp.0);
                return Some(unsafe { SendMessageW(hwnd, WM_DPICHANGED, Some(dpi), Some(LPARAM(&raw const r as isize))) });
            }
            _ => {}
        }
        None
    }

    fn frameless_hit(&self, w: &Win, x: i32, y: i32) -> u32 {
        let mut r = RECT::default();
        let _ = unsafe { GetWindowRect(w.hwnd, &mut r) };
        if !w.floating() {
            return HTCLIENT;
        }
        let edge = to_physical(5, w.scale.get());
        let col = (x < r.left + edge) as usize + 2 * (x >= r.right - edge) as usize;
        let row = (y < r.top + edge) as usize + 2 * (y >= r.bottom - edge) as usize;
        [
            [HTCLIENT, HTLEFT, HTRIGHT],
            [HTTOP, HTTOPLEFT, HTTOPRIGHT],
            [HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT],
        ][row.min(2)][col.min(2)]
    }

    fn motion(&self, w: &Win, lp: LPARAM) {
        let s = w.scale.get();
        self.send(ToCompositor::PointerMotion {
            win: w.id,
            x: lo(lp.0) as f64 / s,
            y: hi(lp.0) as f64 / s,
        });
    }

    fn button(&self, w: &Win, code: u32, pressed: bool, lp: LPARAM) -> Option<LRESULT> {
        self.motion(w, lp);
        if pressed {
            self.release_stale_keys();
        }
        let changed = if pressed {
            self.buttons.borrow_mut().insert(code)
        } else {
            self.buttons.borrow_mut().remove(&code)
        };
        if changed {
            self.send(ToCompositor::PointerButton { code, pressed });
        }
        // Keep getting events when a drag leaves the window.
        if pressed {
            unsafe { SetCapture(w.hwnd) };
        } else if self.buttons.borrow().is_empty() {
            let _ = unsafe { ReleaseCapture() };
        }
        Some(LRESULT(0))
    }

    fn key(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        let vk = VIRTUAL_KEY(wp.0 as u16);
        if msg == WM_SYSKEYDOWN && (vk == VK_F4 || vk == VK_SPACE) {
            return None; // Alt+F4 and the system menu belong to Windows.
        }
        if pressed {
            self.last_vk_packet.set(vk == VK_PACKET);
            self.release_stale_keys();
        }
        if vk == VK_PACKET || (pressed && vk == VK_PROCESSKEY) {
            return Some(LRESULT(0)); // Text will arrive as WM_CHAR or from the IME.
        }
        let mut scancode = (lp.0 as u32 >> 16) & 0xff;
        let mut extended = lp.0 & (1 << 24) != 0;
        if scancode == 0 {
            let sc = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC_EX) };
            scancode = sc & 0xff;
            extended = sc & 0xff00 == 0xe000;
        }
        let time = unsafe { GetMessageTime() };
        if keyboard::is_altgr_ctrl(vk.0 as u32, extended, time) {
            return Some(LRESULT(0));
        }
        if let Some(code) = keyboard::evdev_code(scancode, extended) {
            // Auto-repeat is dropped (clients do their own), as are releases
            // of keys whose press went to the IME.
            let changed = if pressed {
                self.keys.borrow_mut().insert(code, keyboard::sided(vk, scancode, extended)).is_none()
            } else {
                self.keys.borrow_mut().remove(&code).is_some()
            };
            if changed {
                self.send(ToCompositor::Key { code, pressed });
            }
        }
        Some(LRESULT(0))
    }

    /// Windows keeps some releases to itself, such as that of the Windows key in
    /// Win+Space. The client would take the key for held, and any other key for
    /// a shortcut.
    fn release_stale_keys(&self) {
        if !self.check_keys.get() || self.keys.borrow().is_empty() {
            return;
        }
        let up = |vk: &VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } >= 0;
        let stale: Vec<u16> = self.keys.borrow().iter().filter(|(_, vk)| up(vk)).map(|(c, _)| *c).collect();
        // The release may just not have been processed yet. Asked in this order,
        // it is either in the queue by now or never going to be.
        let mut msg = MSG::default();
        let mut queued = |m| unsafe { PeekMessageW(&mut msg, None, m, m, PM_NOREMOVE) }.as_bool();
        if queued(WM_KEYUP) || queued(WM_SYSKEYUP) {
            return;
        }
        for code in stale {
            self.keys.borrow_mut().remove(&code);
            self.send(ToCompositor::Key { code, pressed: false });
        }
    }

    fn send_packet_char(&self, unit: u16) {
        thread_local!(static HIGH: Cell<Option<u16>> = const { Cell::new(None) });
        let units = match HIGH.take() {
            Some(high) => vec![high, unit],
            None if (0xD800..0xDC00).contains(&unit) => return HIGH.set(Some(unit)),
            None => vec![unit],
        };
        self.send(ToCompositor::ImeCommit { text: String::from_utf16_lossy(&units) });
    }
}

fn cursor_id(name: &str) -> PCWSTR {
    match name {
        "text" | "vertical-text" => IDC_IBEAM,
        "pointer" | "grab" | "grabbing" => IDC_HAND,
        "help" | "context-menu" => IDC_HELP,
        "wait" => IDC_WAIT,
        "progress" => IDC_APPSTARTING,
        "crosshair" | "cell" => IDC_CROSS,
        "move" | "all-scroll" => IDC_SIZEALL,
        "no-drop" | "not-allowed" => IDC_NO,
        "e-resize" | "w-resize" | "ew-resize" | "col-resize" => IDC_SIZEWE,
        "n-resize" | "s-resize" | "ns-resize" | "row-resize" => IDC_SIZENS,
        "ne-resize" | "sw-resize" | "nesw-resize" => IDC_SIZENESW,
        "nw-resize" | "se-resize" | "nwse-resize" => IDC_SIZENWSE,
        _ => IDC_ARROW,
    }
}

fn make_cursor(w: i32, h: i32, hot: (i32, i32), pixels: Vec<u8>) -> Result<HCURSOR, Error> {
    Ok(HCURSOR(make_icon(w, h, Some(hot), pixels)?.0))
}

/// An icon, or a cursor if it has a hot spot.
fn make_icon(w: i32, h: i32, hot: Option<(i32, i32)>, mut pixels: Vec<u8>) -> Result<HICON, Error> {
    if w <= 0 || h <= 0 || pixels.len() != (w * h * 4) as usize {
        return Err("bad icon or cursor image".into());
    }
    // Wayland alpha is premultiplied, that of Windows icons and cursors is not.
    for p in pixels.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = (*c as u32 * 255 / a).min(255) as u8;
            }
        }
    }
    let (x, y) = hot.unwrap_or_default();
    unsafe {
        let color = CreateBitmap(w, h, 1, 32, Some(pixels.as_ptr().cast()));
        let mask_bits = vec![0u8; (((w + 15) / 16 * 2) * h) as usize];
        let mask = CreateBitmap(w, h, 1, 1, Some(mask_bits.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: hot.is_none().into(),
            xHotspot: x.max(0) as u32,
            yHotspot: y.max(0) as u32,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        Ok(icon?)
    }
}
