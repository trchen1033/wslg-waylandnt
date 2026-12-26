//! Touch screens and pens. Most applications for Linux know how to use a touch screen, and
//! those for drawing a pen, which tells them pressure and tilt. For the others Windows
//! pretends that it was a mouse, as it does for old Windows applications.

use crate::state::App;
use bridge_proto::{PenState, ToHost, TouchPhase, WinId};
use smithay::{
    backend::input::{ButtonState, TabletToolCapabilities, TabletToolDescriptor, TabletToolType, TouchSlot},
    delegate_tablet_manager,
    input::{
        pointer::CursorImageStatus,
        touch::{DownEvent, MotionEvent, UpEvent},
        SeatHandler,
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{protocol::wl_surface::WlSurface, Resource},
    },
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::tablet_manager::{TabletDescriptor, TabletHandle, TabletSeatHandler, TabletSeatTrait, TabletToolHandle},
};
use std::{collections::BTreeMap, time::Duration};

/// The buttons on the side of a pen.
const BTN_STYLUS: u32 = 0x14b;

type Focus = Option<(WlSurface, Point<f64, Logical>)>;

#[derive(Default)]
pub struct Touch {
    /// What this computer has.
    screen: bool,
    pen: bool,
    /// Windows numbers fingers consecutively, but some clients expect small numbers.
    fingers: BTreeMap<u32, Finger>,
    tablet: Option<TabletHandle>,
    active: Option<ActivePen>,
}

struct Finger {
    slot: u32,
    last: Point<f64, Logical>,
}

struct ActivePen {
    tool: TabletToolHandle,
    last: PenState,
    focus: Focus,
}

impl Touch {
    pub fn in_use(&self) -> bool {
        !self.fingers.is_empty()
    }
}

impl App {
    pub fn digitizers_changed(&mut self, screen: bool, pen: bool) {
        if screen != self.touch.screen {
            self.touch.fingers.clear();
            if screen {
                self.seat.add_touch();
            } else {
                self.seat.remove_touch();
            }
        }
        if pen != self.touch.pen {
            self.pen_leave();
            let seat = self.seat.tablet_seat();
            let description = TabletDescriptor { name: "Windows pen".into(), usb_id: None, syspath: None };
            if pen {
                self.touch.tablet = Some(seat.add_tablet::<App>(&self.dh, &description));
            } else {
                self.touch.tablet = None;
                seat.clear_tools();
                seat.remove_tablet(&description);
            }
        }
        (self.touch.screen, self.touch.pen) = (screen, pen);
        tracing::debug!(screen, pen, "touch input");
        self.update_all_direct_input();
        // Applications that are running need a moment to react.
        let later = Timer::from_duration(Duration::from_secs(1));
        let _ = self.loop_handle.insert_source(later, |_, _, app| {
            app.update_all_direct_input();
            TimeoutAction::Drop
        });
    }

    fn update_all_direct_input(&mut self) {
        for win in self.windows.keys().copied().collect::<Vec<_>>() {
            self.update_direct_input(win);
        }
    }

    /// Tells Windows whether an application can do without a mouse.
    pub fn update_direct_input(&mut self, win: WinId) {
        let Some(w) = self.windows.get(&win).filter(|w| w.created) else { return };
        let Some(client) = w.surface().client() else { return };
        let (mut touch, mut pen) = (false, false);
        if self.touch.screen || self.touch.pen {
            let _ = self.dh.backend_handle().with_all_objects_for(client.id(), |id| match id.interface().name {
                "wl_touch" => touch = true,
                "zwp_tablet_seat_v2" => pen = true,
                _ => {}
            });
        }
        let direct = (touch && self.touch.screen, pen && self.touch.pen);
        let w = self.windows.get_mut(&win).unwrap();
        if w.direct_input != direct {
            w.direct_input = direct;
            self.host.send(ToHost::DirectInput { win, touch: direct.0, pen: direct.1 });
        }
    }

    /// The same as for the pointer, but relative to the toplevel, as fingers may be on it and
    /// its popups at the same time.
    fn touched(&self, win: WinId, at: (f64, f64)) -> Option<(Point<f64, Logical>, Focus)> {
        let hit = self.hit(win, at, false)?;
        let w = self.windows.get(&hit.win)?;
        let (x, y) = self.origin_of(w);
        let base = Point::from(((x - w.crop.x) as f64, (y - w.crop.y) as f64));
        let focus = hit.under.map(|(s, (x, y))| (s, Point::from((x as f64, y as f64)) + base));
        Some((Point::from(hit.at) + base, focus))
    }

    pub fn finger(&mut self, win: WinId, id: u32, at: (f64, f64), phase: TouchPhase) {
        let Some(touch) = self.seat.get_touch() else { return };
        let time = self.now();
        match phase {
            TouchPhase::Down => {
                let Some((location, focus)) = self.touched(win, at) else { return };
                let taken: Vec<_> = self.touch.fingers.values().map(|f| f.slot).collect();
                let slot = (0..).find(|s| !taken.contains(s)).unwrap();
                self.touch.fingers.insert(id, Finger { slot, last: location });
                let serial = SERIAL_COUNTER.next_serial();
                touch.down(self, focus, &DownEvent { slot: Some(slot).into(), location, serial, time });
                self.clicked(win, at);
            }
            TouchPhase::Move => {
                let Some((location, focus)) = self.touched(win, at) else { return };
                let Some(finger) = self.touch.fingers.get_mut(&id) else { return };
                finger.last = location;
                let slot = TouchSlot::from(Some(finger.slot));
                touch.motion(self, focus, &MotionEvent { slot, location, time });
            }
            TouchPhase::Up => {
                let Some(slot) = self.touch.fingers.remove(&id).map(|f| TouchSlot::from(Some(f.slot))) else { return };
                touch.up(self, &UpEvent { slot, serial: SERIAL_COUNTER.next_serial(), time });
            }
        }
        touch.frame(self);
    }

    pub fn touch_cancel(&mut self) {
        if let Some(touch) = self.seat.get_touch().filter(|_| self.touch.in_use()) {
            let time = self.now();
            for finger in std::mem::take(&mut self.touch.fingers).into_values() {
                // Smithay does not pass on `cancel` if nothing is new.
                touch.motion(self, None, &MotionEvent { slot: Some(finger.slot).into(), location: finger.last, time });
            }
            touch.cancel(self);
        }
    }

    /// Windows reports states, from which we find out what has happened.
    pub fn pen(&mut self, win: WinId, state: PenState) {
        let Some(tablet) = self.touch.tablet.clone() else { return };
        if self.touch.active.as_ref().is_some_and(|p| p.last.eraser != state.eraser) {
            self.pen_leave(); // It was turned around.
        }
        let Some((location, focus)) = self.touched(win, (state.x, state.y)) else { return };
        let (time, dh) = (self.now(), self.dh.clone());
        let mut active = self.touch.active.take().unwrap_or_else(|| {
            let description = TabletToolDescriptor {
                tool_type: if state.eraser { TabletToolType::Eraser } else { TabletToolType::Pen },
                hardware_serial: 0,
                hardware_id_wacom: 0,
                capabilities: TabletToolCapabilities::PRESSURE | TabletToolCapabilities::TILT,
            };
            let tool = self.seat.tablet_seat().add_tool::<App>(self, &dh, &description);
            ActivePen { tool, last: PenState { eraser: state.eraser, ..Default::default() }, focus: None }
        });
        let ActivePen { tool, last, focus: old } = &mut active;
        // A line belongs to where it began.
        let drawing = last.contact || last.barrel;
        let focus = if drawing { old.clone() } else { focus };
        let motion = || tool.motion(location, focus.clone(), &tablet, SERIAL_COUNTER.next_serial(), time);
        if focus.as_ref().map(|f| &f.0) != old.as_ref().map(|f| &f.0) {
            motion(); // This only announces the pen.
        }
        tool.pressure(state.pressure);
        tool.tilt(state.tilt);
        motion();
        match (last.contact, state.contact) {
            (false, true) => tool.tip_down(SERIAL_COUNTER.next_serial(), time),
            (true, false) => tool.tip_up(time),
            _ => {}
        }
        if last.barrel != state.barrel {
            let button = if state.barrel { ButtonState::Pressed } else { ButtonState::Released };
            tool.button(BTN_STYLUS, button, SERIAL_COUNTER.next_serial(), time);
        }
        let click = state.contact && !last.contact;
        let at = (state.x, state.y);
        (active.last, active.focus) = (state, focus);
        self.touch.active = Some(active);
        if click {
            self.clicked(win, at);
        }
    }

    pub fn pen_leave(&mut self) {
        if let Some(pen) = self.touch.active.take() {
            if pen.last.barrel {
                pen.tool.button(BTN_STYLUS, ButtonState::Released, SERIAL_COUNTER.next_serial(), self.now());
            }
            pen.tool.proximity_out(self.now());
        }
    }
}

impl TabletSeatHandler for App {
    fn tablet_tool_image(&mut self, _: &TabletToolDescriptor, image: CursorImageStatus) {
        let seat = self.seat.clone();
        self.cursor_image(&seat, image);
    }
}

delegate_tablet_manager!(App);
