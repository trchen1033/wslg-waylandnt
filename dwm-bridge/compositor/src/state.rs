//! Wayland state. Window management decisions are made by Windows; this module
//! translates them into xdg-shell terms and back.

use crate::{audio::{self, Audio}, clipboard::Clipboard, constraint::Active, drag::Drag, host::Host, icons::{self, Icons}, notifications::Notifications, paths::Distro, scene, shm::Arena, text_input::TextInputs, touch::Touch, tray::Tray, typing::Typing, xwayland::Xwayland};
use bridge_proto::*;
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    delegate_compositor, delegate_cursor_shape, delegate_data_device, delegate_fractional_scale,
    delegate_kde_decoration, delegate_output, delegate_primary_selection, delegate_seat, delegate_shm, delegate_viewporter,
    delegate_xdg_activation, delegate_xdg_decoration, delegate_xdg_shell,
    input::{
        keyboard::{FilterResult, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, RelativeMotionEvent},
        Seat, SeatHandler, SeatState,
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            LoopHandle, LoopSignal,
        },
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as XdgMode,
            shell::server::xdg_toplevel::{ResizeEdge, State as XdgState},
        },
        wayland_protocols_misc::server_decoration::server::{
            org_kde_kwin_server_decoration::{Mode as KdeMode, OrgKdeKwinServerDecoration},
            org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode,
        },
        wayland_server::{
            backend::{ClientData, GlobalId, ObjectId},
            protocol::{
                wl_buffer::WlBuffer, wl_data_device_manager::DndAction, wl_callback::WlCallback, wl_output::WlOutput, wl_seat::WlSeat,
                wl_surface::WlSurface,
            },
            Client, DisplayHandle, Resource, WEnum,
        },
    },
    utils::{Rectangle, Serial, Transform, SERIAL_COUNTER},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            get_parent, is_sync_subsurface, send_surface_state, with_states, with_surface_tree_upward,
            CompositorClientState, CompositorHandler, CompositorState, TraversalAction,
        },
        cursor_shape::CursorShapeManagerState,
        pointer_constraints::PointerConstraintsState,
        relative_pointer::RelativePointerManagerState,
        fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState},
        output::{OutputHandler, OutputManagerState},
        selection::{
            data_device::{
                default_action_chooser, set_data_device_focus, DataDeviceHandler, DataDeviceState,
            },
            primary_selection::{set_primary_focus, PrimarySelectionHandler, PrimarySelectionState},
            SelectionHandler, SelectionSource, SelectionTarget,
        },
        shell::{
            kde::decoration::{KdeDecorationHandler, KdeDecorationState},
            xdg::{
                decoration::{XdgDecorationHandler, XdgDecorationState},
                Configure as XdgConfigure, PopupSurface, PositionerState, SurfaceCachedState,
                ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            },
        },
        shm::{ShmHandler, ShmState},
        tablet_manager::TabletManagerState,
        viewporter::ViewporterState,
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
    },
};
use std::{
    collections::{HashMap, VecDeque},
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct ClientState(CompositorClientState);
impl ClientData for ClientState {}

pub enum Role {
    Toplevel(ToplevelSurface),
    Popup { surface: PopupSurface, positioner: PositionerState, grabbed: bool },
}

pub struct Window {
    pub id: WinId,
    pub role: Role,
    /// The window exists on the Windows side.
    pub created: bool,
    /// It has shown something. Clients may attach a null buffer before that,
    /// which does not count as closing the window.
    mapped: bool,
    /// Last state reported by Windows.
    conf: Option<Configure>,
    /// xdg configures in flight, with the Windows `seq` each one answers.
    sent: VecDeque<(Serial, u32)>,
    acked: u32,
    committed: u32,
    /// Outcome of decoration negotiation: true for server side.
    decoration: Option<bool>,
    native: bool,
    pub crop: Rect,
    /// Whether the application handles touch screens, and pens.
    pub direct_input: (bool, bool),
    limits: ((i32, i32), (i32, i32)),
    origin: (i32, i32),
    /// Number of the latest search for its icon.
    pub icon: u32,
    pub own_icon: icons::Given,
    /// Set since the last commit.
    pub new_icon: Option<icons::Given>,
    pub dirty: bool,
    /// Serial of the scene on its way to the screen; at most one at a time.
    in_flight: Option<u32>,
    callbacks: Vec<WlCallback>,
}

impl Window {
    pub fn surface(&self) -> &WlSurface {
        match &self.role {
            Role::Toplevel(t) => t.wl_surface(),
            Role::Popup { surface, .. } => surface.wl_surface(),
        }
    }
}

pub struct App {
    pub dh: DisplayHandle,
    pub host: Host,
    pub host_lost: bool,
    pub signal: LoopSignal,
    pub loop_handle: LoopHandle<'static, App>,
    start: Instant,
    force_native: bool,

    compositor: CompositorState,
    pub xdg: XdgShellState,
    shm: ShmState,
    seats: SeatState<App>,
    pub seat: Seat<App>,
    data_device: DataDeviceState,
    kde: KdeDecorationState,
    pub text_inputs: TextInputs,
    pub clipboard: Clipboard,
    pub drag: Drag,
    pub icons: Icons,
    pub distro: Arc<Distro>,
    primary: PrimarySelectionState,
    activation: XdgActivationState,
    pub xwayland: Option<Xwayland>,
    pub audio: Option<Audio>,
    pub tray: Option<Tray>,
    pub notifications: Option<Notifications>,
    pub typing: Typing,

    pub windows: HashMap<WinId, Window>,
    by_surface: HashMap<ObjectId, WinId>,
    next_id: u32,
    pub arena: Option<Arena>,
    /// The host has mapped the arena.
    pub arena_ready: bool,
    /// Arena ranges to release when a scene is presented.
    ranges: HashMap<(WinId, u32), usize>,
    outputs: HashMap<u64, (Output, GlobalId)>,
    default_scale: f64,
    /// Toplevel with Win32 focus.
    pub focus: Option<WinId>,
    /// Popups holding a grab, outermost first.
    grabs: Vec<WinId>,
    /// The seat knows too, but cannot be asked from within `focus_changed`.
    keyboard_focus: Option<WlSurface>,
    text_field: Option<TextField>,
    /// Pointer position in root surface coordinates.
    pointer: (WinId, (i32, i32)),
    /// Position of the surface below the pointer within its root surface.
    pub pointer_offset: (i32, i32),
    /// What keeps the pointer in place.
    pub constraint: Option<Active>,
    pub touch: Touch,
    last_click: Option<(WinId, (i32, i32))>,
    cursor_surface: Option<WlSurface>,
    /// Frame callbacks of surfaces that are not part of a window.
    loose_callbacks: Vec<WlCallback>,
}

pub struct Hit {
    pub win: WinId,
    /// In coordinates of the root surface
    pub at: (f64, f64),
    /// With its position in the root surface
    pub under: Option<(WlSurface, (i32, i32))>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dh: DisplayHandle,
        host: Host,
        loop_handle: LoopHandle<'static, App>,
        signal: LoopSignal,
        force_native: bool,
        clipboard: Clipboard,
        drag: Drag,
        icons: Icons,
        distro: Arc<Distro>,
    ) -> Self {
        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&dh, "windows");
        seat.add_pointer();
        seat.add_keyboard(Default::default(), 500, 30).expect("xkeyboard-config is missing");
        OutputManagerState::new_with_xdg_output::<App>(&dh);
        FractionalScaleManagerState::new::<App>(&dh);
        ViewporterState::new::<App>(&dh);
        CursorShapeManagerState::new::<App>(&dh);
        PointerConstraintsState::new::<App>(&dh);
        RelativePointerManagerState::new::<App>(&dh);
        TabletManagerState::new::<App>(&dh);
        XdgDecorationState::new::<App>(&dh);
        icons::offer_protocol(&dh);
        App {
            compositor: CompositorState::new_v6::<App>(&dh),
            xdg: XdgShellState::new::<App>(&dh),
            shm: ShmState::new::<App>(&dh, []),
            data_device: DataDeviceState::new::<App>(&dh),
            kde: KdeDecorationState::new::<App>(&dh, KdeDefaultMode::Server),
            text_inputs: TextInputs::init(&dh),
            primary: PrimarySelectionState::new::<App>(&dh),
            activation: XdgActivationState::new::<App>(&dh),
            xwayland: None,
            audio: None,
            tray: None,
            notifications: None,
            typing: Default::default(),
            pointer: Default::default(),
            pointer_offset: Default::default(),
            constraint: None,
            touch: Default::default(),
            last_click: None,
            keyboard_focus: None,
            seats,
            seat,
            dh,
            host,
            host_lost: false,
            signal,
            loop_handle,
            start: Instant::now(),
            force_native,
            clipboard,
            drag,
            icons,
            distro,
            windows: Default::default(),
            by_surface: Default::default(),
            next_id: 1,
            arena: None,
            arena_ready: false,
            ranges: Default::default(),
            outputs: Default::default(),
            default_scale: 1.,
            focus: None,
            grabs: Default::default(),
            text_field: None,
            cursor_surface: None,
            loose_callbacks: Default::default(),
        }
    }

    pub fn now(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub fn window_of(&self, surface: &WlSurface) -> Option<WinId> {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.by_surface.get(&root.id()).copied()
    }

    fn add_window(&mut self, role: Role) {
        let id = self.next_id;
        self.next_id += 1;
        let w = Window {
            id,
            role,
            created: false,
            mapped: false,
            conf: None,
            sent: Default::default(),
            acked: 0,
            committed: 0,
            decoration: None,
            native: true,
            crop: Default::default(),
                direct_input: Default::default(),
            limits: Default::default(),
            origin: Default::default(),
            icon: 0,
            own_icon: Default::default(),
            new_icon: None,
            dirty: false,
            in_flight: None,
            callbacks: Vec::new(),
        };
        self.by_surface.insert(w.surface().id(), id);
        self.windows.insert(id, w);
    }

    fn remove_window(&mut self, surface: &WlSurface) {
        let Some(id) = self.by_surface.remove(&surface.id()) else { return };
        let Some(w) = self.windows.remove(&id) else { return };
        if w.created {
            self.host.send(ToHost::Destroy { win: id });
        }
        self.grabs.retain(|g| *g != id);
        if self.focus == Some(id) {
            self.focus = None;
        }
        self.update_keyboard_focus();
    }

    /// The scale a surface should render at: that of the monitor its window is on.
    fn scale_of(&self, win: WinId) -> f64 {
        let mut id = Some(win);
        while let Some(w) = id.and_then(|i| self.windows.get(&i)) {
            if let Some(c) = &w.conf {
                return c.scale;
            }
            id = self.parent_of(w);
        }
        self.default_scale
    }

    fn parent_of(&self, w: &Window) -> Option<WinId> {
        let parent = match &w.role {
            Role::Toplevel(t) => t.parent(),
            Role::Popup { surface, .. } => surface.get_parent_surface(),
        }?;
        self.by_surface.get(&parent.id()).copied()
    }

    fn send_scale(&self, surface: &WlSurface, scale: f64) {
        with_states(surface, |states| {
            send_surface_state(surface, states, scale.ceil() as i32, Transform::Normal);
            with_fractional_scale(states, |f| f.set_preferred_scale(scale));
        });
    }

    fn send_tree_scale(&self, win: WinId) {
        let scale = self.scale_of(win);
        let output = self.windows[&win].conf.as_ref().and_then(|c| self.outputs.get(&c.monitor));
        for s in tree(self.windows[&win].surface()) {
            self.send_scale(&s, scale);
            for (o, _) in self.outputs.values() {
                if output.is_some_and(|(on, _)| on == o) {
                    o.enter(&s);
                } else if output.is_some() {
                    o.leave(&s);
                }
            }
        }
    }

    // ---- Events from Windows ----

    pub fn host_event(&mut self, m: ToCompositor) {
        use ToCompositor::{AudioDevice, AudioRecorded, AudioTiming};
        // Far too much.
        if !matches!(m, AudioRecorded { .. } | AudioTiming { .. } | AudioDevice { .. }) {
            tracing::trace!(?m, "from host");
        }
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now();
        let pointer = self.seat.get_pointer().unwrap();
        let keyboard = self.seat.get_keyboard().unwrap();
        match m {
            ToCompositor::Hello { .. } => {}
            ToCompositor::SharedMemoryReady => {
                self.arena_ready = self.arena.is_some();
                tracing::info!("pixels go through shared memory");
            }
            ToCompositor::TrayClick { id, button, x, y } => {
                if let Some(tray) = &self.tray {
                    tray.click(id, button, x, y);
                }
            }
            ToCompositor::TrayChosen { id, entry } => {
                if let Some(tray) = &self.tray {
                    tray.chosen(id, entry);
                }
            }
            ToCompositor::NotificationInvoked { id, action } => {
                // The application may use it to show its window.
                let old = Duration::from_secs(60);
                self.activation.retain_tokens(|_, data| data.timestamp.elapsed() < old);
                let token = self.activation.create_external_token(None).0.to_string();
                if let Some(n) = &self.notifications {
                    n.invoked(id, action, token);
                }
            }
            ToCompositor::NotificationClosed { id, reason } => {
                if let Some(n) = &self.notifications {
                    n.closed(id, reason);
                }
            }
            ToCompositor::Monitors(m) => self.update_outputs(m),
            ToCompositor::Configure(c) => self.configure(c),
            ToCompositor::Presented { win, serial } => {
                if let Some(range) = self.ranges.remove(&(win, serial)) {
                    if let Some(a) = &mut self.arena {
                        a.free(range);
                    }
                }
                if let Some(w) = self.windows.get_mut(&win) {
                    if w.in_flight == Some(serial) {
                        w.in_flight = None;
                    }
                    for cb in w.callbacks.drain(..) {
                        cb.done(time);
                    }
                }
                self.update_window(win);
            }
            ToCompositor::CloseRequest { win } => {
                if let Some(Window { role: Role::Toplevel(t), .. }) = self.windows.get(&win) {
                    t.send_close();
                }
            }
            ToCompositor::DismissPopups => self.dismiss_popups(),
            ToCompositor::PointerMotion { win, x, y } => {
                if !self.pointer_locked() {
                    self.pointer_motion(win, (x, y));
                }
            }
            // While it is locked, only something else can have come in front of it.
            ToCompositor::PointerLeave if self.pointer_locked() => {}
            ToCompositor::PointerLeave => self.pointer_leave(),
            ToCompositor::PointerRelative { dx, dy } => {
                if self.constraint.is_some() {
                    self.pointer_moved_by((dx as f64, dy as f64));
                    pointer.frame(self);
                }
            }
            ToCompositor::DragEnter { win, x, y, contents } => self.windows_drag_enter(win, (x, y), contents),
            ToCompositor::DragLeave => {
                self.pointer_leave();
                pointer.unset_grab(self, serial, time);
                pointer.frame(self);
            }
            ToCompositor::DragDrop => {
                pointer.unset_grab(self, serial, time);
                pointer.frame(self);
            }
            ToCompositor::PointerButton { code, pressed } => {
                let state = if pressed { ButtonState::Pressed } else { ButtonState::Released };
                pointer.button(self, &ButtonEvent { serial, time, button: code, state });
                pointer.frame(self);
                if pressed {
                    self.last_click = Some(self.pointer);
                    self.sync_text_input();
                }
            }
            ToCompositor::PointerAxis { horizontal, vertical } => {
                let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
                for (axis, v) in [(Axis::Horizontal, horizontal), (Axis::Vertical, vertical)] {
                    if v != 0 {
                        frame = frame.value(axis, v as f64 / 120. * 15.).v120(axis, v);
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            ToCompositor::Digitizers { touch, pen } => self.digitizers_changed(touch, pen),
            ToCompositor::Touch { win, id, x, y, phase } => self.finger(win, id, (x, y), phase),
            ToCompositor::TouchCancel => self.touch_cancel(),
            ToCompositor::Pen { win, state } => self.pen(win, state),
            ToCompositor::PenLeave => self.pen_leave(),
            ToCompositor::KeyboardFocus { win, caps, num } => {
                if let Some(win) = win {
                    self.update_direct_input(win);
                }
                self.focus = win;
                if win.is_none() {
                    self.dismiss_popups();
                    self.update_keyboard_focus();
                    // Releases will go to other Windows applications.
                    for key in keyboard.pressed_keys() {
                        keyboard.input::<(), _>(self, key, KeyState::Released, serial, time, |_, _, _| {
                            FilterResult::Forward
                        });
                    }
                } else {
                    keyboard.set_modifier_state(ModifiersState {
                        caps_lock: caps,
                        num_lock: num,
                        ..Default::default()
                    });
                    self.update_keyboard_focus();
                }
            }
            ToCompositor::Key { code, pressed } => {
                let state = if pressed { KeyState::Pressed } else { KeyState::Released };
                let key = (code as u32 + 8).into();
                keyboard.input::<(), _>(self, key, state, serial, time, |_, _, _| FilterResult::Forward);
            }
            ToCompositor::Keymap { keys, repeat_delay, repeat_rate } => {
                keyboard.change_repeat_info(repeat_rate, repeat_delay);
                self.set_layout(keys);
            }
            ToCompositor::ImePreedit { text, cursor } => self.text_inputs.preedit(text, cursor),
            ToCompositor::ImeCommit { text } => {
                let taken = self.text_inputs.commit(&text)
                    || self.focused_x11().is_some() && self.xwayland.as_ref().is_some_and(|x| x.commit(&text));
                if !taken {
                    self.type_text(&text);
                }
            }
            ToCompositor::ClipboardChanged { kinds } => self.windows_clipboard_changed(kinds),
            ToCompositor::ClipboardContents { id, contents } => self.windows_contents(id, contents),
            ToCompositor::AudioDevice { id, open } => {
                if let Some(audio) = &self.audio {
                    let _ = audio.send(audio::Event::Device { id, open });
                }
            }
            ToCompositor::AudioTiming { id, reserve_us, latency_us } => {
                if let Some(audio) = &self.audio {
                    let _ = audio.send(audio::Event::Timing { id, reserve_us, latency_us });
                }
            }
            ToCompositor::AudioRecorded { pcm } => {
                if let Some(audio) = &self.audio {
                    let _ = audio.send(audio::Event::Recorded(pcm));
                }
            }
        }
    }

    /// Finds out what is at a position in the client area of a window.
    pub fn hit(&self, win: WinId, (mut x, mut y): (f64, f64), held: bool) -> Option<Hit> {
        let mut w = self.windows.get(&win)?;
        let at = |w: &Window, x, y| (x + w.crop.x as f64, y + w.crop.y as f64);
        if !held {
            // Windows reports the window that has the capture. A menu that opened
            // since then gets the pointer nevertheless, see `grab`.
            let (ox, oy) = self.origin_of(w);
            let hit = self.grabs.iter().rev().filter_map(|g| self.windows.get(g)).find_map(|g| {
                let (gx, gy) = self.origin_of(g);
                let (x, y) = (x + (ox - gx) as f64, y + (oy - gy) as f64);
                let hit = g.created && self.toplevel_of(g.id) == self.toplevel_of(win);
                (hit && scene::surface_at(g.surface(), at(g, x, y)).is_some()).then_some((g, x, y))
            });
            (w, x, y) = hit.unwrap_or((w, x, y));
        }
        let mut under = scene::surface_at(w.surface(), at(w, x, y));
        // The shadow around a popup takes no input; what is below it does.
        let (mut below, mut bx, mut by) = (w, x, y);
        while let (false, None, Role::Popup { .. }) = (held, &under, &below.role) {
            (bx, by) = (bx + below.origin.0 as f64, by + below.origin.1 as f64);
            let Some(parent) = self.parent_of(below).and_then(|p| self.windows.get(&p)) else { break };
            below = parent;
            under = scene::surface_at(below.surface(), at(below, bx, by));
        }
        if under.is_some() {
            (w, x, y) = (below, bx, by);
        }
        Some(Hit { win: w.id, at: at(w, x, y), under })
    }

    pub fn pointer_motion(&mut self, win: WinId, at: (f64, f64)) {
        let pointer = self.seat.get_pointer().unwrap();
        // While a button is held, positions stay relative to where it went down.
        let held = pointer.is_grabbed() && !self.drag.active;
        let Some(Hit { win, at, under }) = self.hit(win, at, held) else { return };
        // The host reports the movements of the mouse itself only if it has to.
        let known = self.constraint.is_none() && self.pointer.0 == win && pointer.current_focus().is_some();
        let from = pointer.current_location();
        self.pointer_offset = under.as_ref().map(|u| u.1).unwrap_or_default();
        let under = under.map(|(s, (ox, oy))| (s, (ox as f64, oy as f64).into()));
        self.pointer = (win, (at.0 as i32, at.1 as i32));
        let event = MotionEvent { location: at.into(), serial: SERIAL_COUNTER.next_serial(), time: self.now() };
        pointer.motion(self, under, &event);
        if known {
            self.pointer_moved_by((at.0 - from.x, at.1 - from.y));
        }
        pointer.frame(self);
    }

    /// For what follows from a click, other than the click itself.
    pub fn clicked(&mut self, win: WinId, at: (f64, f64)) {
        if let Some(hit) = self.hit(win, at, false) {
            self.last_click = Some((hit.win, (hit.at.0 as i32, hit.at.1 as i32)));
            self.sync_text_input();
        }
    }

    fn pointer_moved_by(&mut self, (dx, dy): (f64, f64)) {
        if (dx, dy) == (0., 0.) {
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        let focus = pointer.current_focus().map(|s| (s, Default::default()));
        let (delta, utime) = ((dx, dy).into(), self.start.elapsed().as_micros() as u64);
        pointer.relative_motion(self, focus, &RelativeMotionEvent { delta, delta_unaccel: delta, utime });
    }

    /// Position of a window's client area within that of its toplevel.
    pub fn origin_of<'a>(&'a self, mut w: &'a Window) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        while let Role::Popup { .. } = w.role {
            (x, y) = (x + w.origin.0, y + w.origin.1);
            let Some(parent) = self.parent_of(w).and_then(|p| self.windows.get(&p)) else { break };
            w = parent;
        }
        (x, y)
    }

    fn pointer_leave(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let location = pointer.current_location();
        let event = MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: self.now() };
        pointer.motion(self, None, &event);
        pointer.frame(self);
    }

    fn update_outputs(&mut self, monitors: Vec<Monitor>) {
        self.outputs.retain(|id, (_, global)| {
            let keep = monitors.iter().any(|m| m.id == *id);
            if !keep {
                self.dh.disable_global::<App>(global.clone());
            }
            keep
        });
        for m in monitors {
            let (output, _) = self.outputs.entry(m.id).or_insert_with(|| {
                let output = Output::new(
                    m.name.clone(),
                    PhysicalProperties {
                        size: (0, 0).into(),
                        subpixel: Subpixel::Unknown,
                        make: "Windows".into(),
                        model: m.name.clone(),
                    },
                );
                let global = output.create_global::<App>(&self.dh);
                (output, global)
            });
            let mode = OutputMode { size: (m.rect.w, m.rect.h).into(), refresh: m.refresh_mhz };
            let scale =
                Scale::Custom { advertised_integer: m.scale.ceil() as i32, fractional: m.scale };
            let at = ((m.rect.x as f64 / m.scale) as i32, (m.rect.y as f64 / m.scale) as i32);
            output.change_current_state(Some(mode), None, Some(scale), Some(at.into()));
            output.set_preferred(mode);
            if m.primary {
                self.default_scale = m.scale;
            }
        }
    }

    fn configure(&mut self, c: Configure) {
        let id = c.win;
        let Some(w) = self.windows.get_mut(&id) else { return };
        let Role::Toplevel(t) = &w.role else { return };
        let moved = w.conf.as_ref().is_none_or(|o| (o.scale, o.monitor) != (c.scale, c.monitor));
        t.with_pending_state(|s| {
            s.size = (c.size != (0, 0)).then(|| c.size.into());
            s.bounds = Some((c.bounds.w, c.bounds.h).into());
            for (on, state) in [
                (c.maximized, XdgState::Maximized),
                (c.fullscreen, XdgState::Fullscreen),
                (c.resizing, XdgState::Resizing),
                (c.activated, XdgState::Activated),
            ] {
                if on {
                    s.states.set(state);
                } else {
                    s.states.unset(state);
                }
            }
        });
        let seq = c.seq;
        let sent = if t.is_initial_configure_sent() { t.send_pending_configure() } else { Some(t.send_configure()) };
        w.conf = Some(c);
        match sent {
            Some(serial) => w.sent.push_back((serial, seq)),
            // Nothing changed for the client, so it is as up to date as it was.
            None => match w.sent.back_mut() {
                Some((_, s)) => *s = seq,
                None => {
                    w.acked = seq;
                    w.committed = seq;
                }
            },
        }
        if moved {
            self.send_tree_scale(id);
        }
    }

    /// Popups with a grab get the keyboard, although Windows keeps its focus
    /// on the toplevel. This waits until they are mapped.
    fn update_keyboard_focus(&mut self) {
        let target = self.focus.and_then(|top| {
            let popup = self.grabs.iter().rev().find(|g| {
                self.windows.get(g).is_some_and(|w| w.created) && self.toplevel_of(**g) == Some(top)
            });
            self.windows.get(popup.unwrap_or(&top)).map(|w| w.surface().clone())
        });
        let keyboard = self.seat.get_keyboard().unwrap();
        if keyboard.current_focus() != target {
            keyboard.set_focus(self, target, SERIAL_COUNTER.next_serial());
        }
    }

    pub fn toplevel_of(&self, id: WinId) -> Option<WinId> {
        let mut w = self.windows.get(&id)?;
        while let Role::Popup { .. } = w.role {
            w = self.windows.get(&self.parent_of(w)?)?;
        }
        Some(w.id)
    }

    fn dismiss_popups(&mut self) {
        for id in self.grabs.drain(..).rev() {
            if let Some(Window { role: Role::Popup { surface, .. }, .. }) = self.windows.get(&id) {
                surface.send_popup_done();
            }
        }
        self.update_keyboard_focus();
    }

    pub fn sync_text_input(&mut self) {
        let field = self
            .text_inputs
            .field()
            .and_then(|(surface, cursor)| {
                Some(TextField { win: self.window_of(surface)?, cursor, inline: true })
            })
            .or_else(|| self.x11_text_field());
        if field != self.text_field {
            self.text_field = field;
            self.host.send(ToHost::TextInput(field));
        }
    }

    fn focused_x11(&self) -> Option<WinId> {
        let surface = self.keyboard_focus.as_ref()?;
        self.window_of(surface).filter(|_| self.is_x11(surface))
    }

    /// X11 windows always get the input method, as there is no telling whether
    /// they expect text. Only those that use XIM say where.
    fn x11_text_field(&self) -> Option<TextField> {
        const LINE: i32 = 18;
        let win = self.focused_x11()?;
        let w = &self.windows[&win];
        let (x, y) = match (self.xwayland.as_ref()?.spot, self.last_click) {
            (Some((x, y)), _) => {
                let scale = self.scale_of(win);
                ((x as f64 / scale) as i32, (y as f64 / scale) as i32 - LINE * 4 / 5)
            }
            (None, Some((clicked, (x, y)))) if clicked == win => (x, y - LINE / 2),
            _ => (w.crop.x + 8, w.crop.y + w.crop.h - LINE - 8),
        };
        Some(TextField { win, cursor: Rect { x, y, w: 1, h: LINE }, inline: false })
    }

    // ---- Surface updates ----

    fn popup_position(&self, positioner: &PositionerState, parent: WinId) -> Rectangle<i32, smithay::utils::Logical> {
        // Position of the parent's window geometry within the toplevel's.
        let (mut x, mut y, mut at) = (0, 0, parent);
        while let Some(Window { role: Role::Popup { surface, .. }, .. }) = self.windows.get(&at) {
            let loc = surface.with_pending_state(|s| s.geometry.loc);
            (x, y) = (x + loc.x, y + loc.y);
            let Some(p) = self.parent_of(&self.windows[&at]) else { break };
            at = p;
        }
        let Some(b) = self.windows.get(&at).and_then(|w| w.conf.as_ref()).map(|c| c.bounds) else {
            return positioner.get_geometry();
        };
        positioner.get_unconstrained_geometry(Rectangle::new((b.x - x, b.y - y).into(), (b.w, b.h).into()))
    }

    /// Offset between the parent's and the popup's client areas. Client areas
    /// begin at `crop`, positions in the protocol refer to window geometry.
    fn popup_origin(&self, w: &Window, parent: &Window) -> (i32, i32) {
        let Role::Popup { surface, .. } = &w.role else { return (0, 0) };
        let loc = surface.with_pending_state(|s| s.geometry.loc);
        let own = scene::window_geometry(w.surface());
        let theirs = scene::window_geometry(parent.surface());
        (
            theirs.x - parent.crop.x + loc.x - own.x + w.crop.x,
            theirs.y - parent.crop.y + loc.y - own.y + w.crop.y,
        )
    }

    fn commit_window(&mut self, id: WinId) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        w.dirty = true;
        w.committed = w.acked;
        let new_icon = w.new_icon.take().map(|icon| w.own_icon = icon).is_some() && w.created;
        let surface = w.surface().clone();
        scene::take_buffers(&surface);
        let mapped = scene::has_content(&surface);
        match &w.role {
            Role::Toplevel(t) if !mapped => {
                if w.mapped && scene::was_unmapped(&surface) {
                    // A null buffer unmaps; the client may map the window again later.
                    t.reset_initial_configure_sent();
                    self.host.send(ToHost::Destroy { win: id });
                    (w.created, w.mapped, w.conf, w.in_flight) = (false, false, None, None);
                    w.sent.clear();
                    return;
                }
                if !w.created {
                    w.created = true;
                    let t = t.clone();
                    let parent = self.parent_of(&self.windows[&id]);
                    self.host.send(ToHost::CreateToplevel { win: id, parent });
                    self.send_title(&t, id);
                    self.send_app_id(&t, id);
                    self.update_icon(id);
                    self.update_direct_input(id);
                }
            }
            Role::Popup { surface: popup, positioner, .. } if !mapped => {
                if !popup.is_initial_configure_sent() {
                    let (popup, positioner) = (popup.clone(), *positioner);
                    if let Some(parent) = self.parent_of(&self.windows[&id]) {
                        let geometry = self.popup_position(&positioner, parent);
                        popup.with_pending_state(|s| s.geometry = geometry);
                    }
                    let _ = popup.send_configure();
                } else if w.created && scene::was_unmapped(&surface) {
                    w.created = false;
                    self.host.send(ToHost::Destroy { win: id });
                }
            }
            _ => self.update_window(id),
        }
        if new_icon {
            self.update_icon(id);
        }
    }

    /// Sends a window's current contents to Windows unless a previous scene is
    /// still on its way, in which case `Presented` triggers this again.
    fn update_window(&mut self, id: WinId) {
        let Some(w) = self.windows.get(&id) else { return };
        if !w.dirty || w.in_flight.is_some() || !scene::has_content(w.surface()) {
            return;
        }
        let surface = w.surface().clone();
        let serial = u32::from(SERIAL_COUNTER.next_serial());
        let (nodes, pixels) = scene::collect(&surface, self.arena.as_mut().filter(|_| self.arena_ready));
        let geometry = scene::window_geometry(&surface);

        if let Role::Popup { .. } = w.role {
            // Show the whole surface: it includes the client's drop shadow.
            let crop = scene::extent(&surface);
            self.windows.get_mut(&id).unwrap().crop = crop;
            let w = &self.windows[&id];
            let Some(parent) = self.parent_of(w).and_then(|p| self.windows.get(&p)) else {
                self.discard(pixels);
                return;
            };
            let (x, y) = self.popup_origin(w, parent);
            let parent = parent.id;
            let w = self.windows.get_mut(&id).unwrap();
            if !w.created {
                w.created = true;
                self.host.send(ToHost::CreatePopup { win: id, parent, x, y });
            } else if w.origin != (x, y) {
                self.host.send(ToHost::MovePopup { win: id, x, y });
            }
            w.origin = (x, y);
            self.update_direct_input(id);
        } else {
            // A client that insets its geometry draws its own shadow, and so
            // its own title bar; others would be left with no frame at all.
            let own_frame = geometry != scene::extent(&surface);
            let limits = with_states(&surface, |s| {
                let mut state = s.cached_state.get::<SurfaceCachedState>();
                let c = state.current();
                ((c.min_size.w, c.min_size.h), (c.max_size.w, c.max_size.h))
            });
            let force = self.force_native;
            let w = self.windows.get_mut(&id).unwrap();
            if w.decoration.is_none() && own_frame {
                w.decoration = Some(false);
            }
            let native = force || w.decoration.unwrap_or(true);
            if w.native != native {
                w.native = native;
                self.host.send(ToHost::NativeFrame { win: id, native });
            }
            if w.limits != limits {
                w.limits = limits;
                self.host.send(ToHost::SizeLimits { win: id, min: limits.0, max: limits.1 });
            }
            w.crop = geometry;
        }

        let callbacks = scene::take_callbacks(&surface);
        let w = self.windows.get_mut(&id).unwrap();
        w.callbacks.extend(callbacks);
        w.dirty = false;
        w.in_flight = Some(serial);
        w.mapped = true;
        let (shm, payload) = match pixels {
            scene::Pixels::Shared { offset, len } => {
                self.ranges.insert((id, serial), offset);
                (Some((offset as u64, len as u64)), Vec::new())
            }
            scene::Pixels::Inline(p) => (None, p),
        };
        let m = ToHost::Scene { win: id, serial, acked: w.committed, crop: w.crop, nodes, shm };
        let popup = matches!(w.role, Role::Popup { .. });
        self.host.send_with(m, payload);
        if popup {
            self.update_keyboard_focus();
        }
    }

    fn discard(&mut self, pixels: scene::Pixels) {
        if let (scene::Pixels::Shared { offset, .. }, Some(a)) = (pixels, &mut self.arena) {
            a.free(offset);
        }
    }

    fn send_title(&self, t: &ToplevelSurface, win: WinId) {
        let title = with_states(t.wl_surface(), |s| {
            s.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().title.clone())
        });
        if let Some(title) = title {
            self.host.send(ToHost::Title { win, title });
        }
    }

    fn send_app_id(&self, t: &ToplevelSurface, win: WinId) {
        let app_id = with_states(t.wl_surface(), |s| {
            s.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone())
        });
        if let Some(app_id) = app_id {
            self.host.send(ToHost::AppId { win, app_id });
        }
    }

    fn created(&self, surface: &WlSurface) -> Option<WinId> {
        let id = *self.by_surface.get(&surface.id())?;
        self.windows[&id].created.then_some(id)
    }

    fn request_state(&mut self, t: &ToplevelSurface, req: StateRequest) {
        let Some(id) = self.by_surface.get(&t.wl_surface().id()).copied() else { return };
        let w = self.windows.get_mut(&id).unwrap();
        if !w.created {
            // Requested before the first commit.
            w.created = true;
            let parent = self.parent_of(&self.windows[&id]);
            self.host.send(ToHost::CreateToplevel { win: id, parent });
            self.send_title(t, id);
            self.send_app_id(t, id);
            self.update_direct_input(id);
        }
        self.host.send(ToHost::State { win: id, req });
    }

    fn update_cursor_surface(&mut self) {
        let Some(s) = self.cursor_surface.clone() else { return };
        if let Some(m) = scene::cursor_image(&s) {
            self.host.send_with(m.0, m.1);
        }
    }

    fn finish_loose_callbacks(&mut self, surface: &WlSurface) {
        let first = self.loose_callbacks.is_empty();
        self.loose_callbacks.extend(scene::take_callbacks(surface));
        if first && !self.loose_callbacks.is_empty() {
            let timer = Timer::from_duration(Duration::from_millis(16));
            let _ = self.loop_handle.insert_source(timer, |_, _, app| {
                let time = app.now();
                app.loose_callbacks.drain(..).for_each(|cb| cb.done(time));
                TimeoutAction::Drop
            });
        }
    }
}

fn tree(root: &WlSurface) -> Vec<WlSurface> {
    let mut all = Vec::new();
    with_surface_tree_upward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |s, _, _| all.push(s.clone()),
        |_, _, _| true,
    );
    all
}

impl CompositorHandler for App {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().0
    }
    fn commit(&mut self, surface: &WlSurface) {
        if is_sync_subsurface(surface) {
            return; // Takes effect with the parent's commit.
        }
        if let Some(id) = self.window_of(surface) {
            self.commit_window(id);
            // GTK may ask for a callback before the first contents, and draw
            // nothing until it comes. `Presented` cannot trigger that one.
            if self.windows.get(&id).is_some_and(|w| !scene::has_content(w.surface())) {
                self.finish_loose_callbacks(surface);
            }
            return;
        }
        scene::take_buffers(surface);
        if self.cursor_surface.as_ref() == Some(surface) {
            self.update_cursor_surface();
        }
        self.drag_icon_committed(surface);
        self.finish_loose_callbacks(surface);
    }
    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) {
        let scale = self.window_of(parent).map_or(self.default_scale, |w| self.scale_of(w));
        self.send_scale(surface, scale);
    }
    fn destroyed(&mut self, surface: &WlSurface) {
        if let Some(surf) = scene::surface_id(surface) {
            self.host.send(ToHost::DropSurface { surf });
        }
        if self.cursor_surface.as_ref() == Some(surface) {
            self.cursor_surface = None;
        }
    }
}

impl BufferHandler for App {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}
impl ShmHandler for App {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl XdgShellHandler for App {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }
    fn new_toplevel(&mut self, t: ToplevelSurface) {
        self.send_scale(t.wl_surface(), self.default_scale);
        self.add_window(Role::Toplevel(t));
    }
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let parent = surface.get_parent_surface().and_then(|p| self.window_of(&p));
        let scale = parent.map_or(self.default_scale, |p| self.scale_of(p));
        self.send_scale(surface.wl_surface(), scale);
        self.add_window(Role::Popup { surface, positioner, grabbed: false });
    }
    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        let Some(id) = self.by_surface.get(&surface.wl_surface().id()).copied() else { return };
        if let Some(parent) = self.parent_of(&self.windows[&id]) {
            let geometry = self.popup_position(&positioner, parent);
            surface.with_pending_state(|s| s.geometry = geometry);
        }
        surface.send_repositioned(token);
        let w = self.windows.get_mut(&id).unwrap();
        if let Role::Popup { positioner: p, .. } = &mut w.role {
            *p = positioner;
        }
        w.dirty = true;
        self.update_window(id);
    }
    fn grab(&mut self, surface: PopupSurface, _: WlSeat, _: Serial) {
        let Some(id) = self.by_surface.get(&surface.wl_surface().id()).copied() else { return };
        if let Role::Popup { grabbed, .. } = &mut self.windows.get_mut(&id).unwrap().role {
            if !std::mem::replace(grabbed, true) {
                self.grabs.push(id);
            }
        }
        // The button that opened a menu may still be down, to be released on an
        // item. It must not tie the pointer to the surface it was pressed on.
        let pointer = self.seat.get_pointer().unwrap();
        if pointer.is_grabbed() && !self.drag.active {
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), self.now());
            pointer.frame(self);
        }
        self.update_keyboard_focus();
    }
    fn toplevel_destroyed(&mut self, t: ToplevelSurface) {
        self.remove_window(t.wl_surface());
    }
    fn popup_destroyed(&mut self, p: PopupSurface) {
        self.remove_window(p.wl_surface());
    }
    fn ack_configure(&mut self, surface: WlSurface, configure: XdgConfigure) {
        let XdgConfigure::Toplevel(c) = configure else { return };
        let Some(w) = self.by_surface.get(&surface.id()).and_then(|id| self.windows.get_mut(id)) else {
            return;
        };
        while let Some((serial, seq)) = w.sent.front().copied() {
            if serial > c.serial {
                break;
            }
            w.sent.pop_front();
            w.acked = seq;
        }
    }
    fn title_changed(&mut self, t: ToplevelSurface) {
        if let Some(id) = self.created(t.wl_surface()) {
            self.send_title(&t, id);
        }
    }
    fn app_id_changed(&mut self, t: ToplevelSurface) {
        if let Some(id) = self.created(t.wl_surface()) {
            self.send_app_id(&t, id);
            self.update_icon(id);
        }
    }
    fn move_request(&mut self, t: ToplevelSurface, _: WlSeat, _: Serial) {
        if let Some(id) = self.created(t.wl_surface()) {
            self.host.send(ToHost::StartMove { win: id });
        }
    }
    fn resize_request(&mut self, t: ToplevelSurface, _: WlSeat, _: Serial, edge: ResizeEdge) {
        if let Some(id) = self.created(t.wl_surface()) {
            self.host.send(ToHost::StartResize { win: id, edge: edge as u32 });
        }
    }
    fn maximize_request(&mut self, t: ToplevelSurface) {
        self.request_state(&t, StateRequest::Maximize);
    }
    fn unmaximize_request(&mut self, t: ToplevelSurface) {
        self.request_state(&t, StateRequest::Unmaximize);
    }
    fn fullscreen_request(&mut self, t: ToplevelSurface, _: Option<WlOutput>) {
        self.request_state(&t, StateRequest::Fullscreen);
    }
    fn unfullscreen_request(&mut self, t: ToplevelSurface) {
        self.request_state(&t, StateRequest::Unfullscreen);
    }
    fn minimize_request(&mut self, t: ToplevelSurface) {
        self.request_state(&t, StateRequest::Minimize);
    }
}

impl App {
    fn negotiated(&mut self, surface: &WlSurface, server_side: bool) {
        let Some(id) = self.by_surface.get(&surface.id()).copied() else { return };
        let w = self.windows.get_mut(&id).unwrap();
        if w.decoration.replace(server_side) != Some(server_side) {
            w.dirty = true;
            // The client may have nothing new to draw.
            self.update_window(id);
        }
    }
}

impl App {
    pub fn is_x11(&self, surface: &WlSurface) -> bool {
        let pid = surface.client().and_then(|c| c.get_credentials(&self.dh).ok()).map(|c| c.pid);
        self.xwayland.as_ref().zip(pid).is_some_and(|(x, pid)| x.is_satellite(pid))
    }

    fn decorate(&mut self, t: ToplevelSurface, mode: XdgMode) {
        t.with_pending_state(|s| s.decoration_mode = Some(mode));
        self.negotiated(t.wl_surface(), mode == XdgMode::ServerSide);
        if t.is_initial_configure_sent() {
            t.send_pending_configure();
        }
    }
}

/// Windows draws the frame, unless the application asks to do so itself. Those that
/// ask, such as Chromium with its tabs in the title bar, do not stop when told
/// otherwise, and there would be two title bars.
impl XdgDecorationHandler for App {
    fn new_decoration(&mut self, t: ToplevelSurface) {
        self.decorate(t, XdgMode::ServerSide);
    }
    fn request_mode(&mut self, t: ToplevelSurface, mode: XdgMode) {
        // X11 windows without a frame, such as splash screens, never get one.
        let forced = self.force_native && !self.is_x11(t.wl_surface());
        let mode = if forced { XdgMode::ServerSide } else { mode };
        self.decorate(t, mode);
    }
    fn unset_mode(&mut self, t: ToplevelSurface) {
        self.decorate(t, XdgMode::ServerSide);
    }
}

/// Used by GTK. Here the client has the last word: windows with a header bar
/// ask for client-side decoration, and would show two title bars otherwise.
impl KdeDecorationHandler for App {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde
    }
    fn request_mode(&mut self, surface: &WlSurface, d: &OrgKdeKwinServerDecoration, mode: WEnum<KdeMode>) {
        if let WEnum::Value(mode) = mode {
            self.negotiated(surface, mode == KdeMode::Server);
            d.mode(mode);
        }
    }
}

impl SeatHandler for App {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        self.replace_dead_selection();
        set_data_device_focus(&self.dh, seat, focused.and_then(|s| s.client()));
        set_primary_focus(&self.dh, seat, focused.and_then(|s| s.client()));
        self.text_inputs.set_focus(focused.cloned());
        self.keyboard_focus = focused.cloned();
        if let Some(x) = &mut self.xwayland {
            x.spot = None; // The next application will report its own.
        }
        self.sync_text_input();
    }
    fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_surface = None;
        match image {
            CursorImageStatus::Hidden => self.host.send(ToHost::CursorShape(None)),
            CursorImageStatus::Named(icon) => {
                self.host.send(ToHost::CursorShape(Some(icon.name().into())));
            }
            CursorImageStatus::Surface(s) => {
                self.cursor_surface = Some(s);
                self.update_cursor_surface();
            }
        }
    }
}
impl SelectionHandler for App {
    type SelectionUserData = ();
    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, seat: Seat<Self>) {
        if ty == SelectionTarget::Clipboard {
            let focus = seat.get_keyboard().and_then(|k| k.current_focus());
            self.client_copied(source, focus.and_then(|s| s.client()));
        }
    }
    fn send_selection(&mut self, _: SelectionTarget, mime: String, fd: OwnedFd, seat: Seat<Self>, _: &()) {
        self.paste_from_windows(mime, fd, seat);
    }
}
impl DataDeviceHandler for App {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
    fn action_choice(&mut self, available: DndAction, preferred: DndAction) -> DndAction {
        let chosen = default_action_chooser(available, preferred);
        self.drag_action(chosen);
        chosen
    }
}
/// Select to copy, middle click to paste. Windows has no equivalent.
impl PrimarySelectionHandler for App {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary
    }
}
impl XdgActivationHandler for App {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation
    }
    /// Windows has its own rules against stealing the focus.
    fn request_activation(&mut self, _: XdgActivationToken, _: XdgActivationTokenData, surface: WlSurface) {
        if let Some(win) = self.created(&surface) {
            self.host.send(ToHost::Activate { win });
        }
    }
}
impl OutputHandler for App {}
impl FractionalScaleHandler for App {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.window_of(&surface).map_or(self.default_scale, |w| self.scale_of(w));
        self.send_scale(&surface, scale);
    }
}

delegate_compositor!(App);
delegate_shm!(App);
delegate_xdg_shell!(App);
delegate_xdg_decoration!(App);
delegate_kde_decoration!(App);
delegate_seat!(App);
delegate_data_device!(App);
delegate_primary_selection!(App);
delegate_xdg_activation!(App);
delegate_output!(App);
delegate_fractional_scale!(App);
delegate_viewporter!(App);
delegate_cursor_shape!(App);
