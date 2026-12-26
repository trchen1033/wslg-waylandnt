//! Touch screens and pens, for applications that can handle them. For all others these
//! messages go to `DefWindowProc`, and come back as those of a mouse.

use super::{hi, lo, App, Win, HTCAPTION};
use bridge_proto::{PenState, ToCompositor, TouchPhase, WinId};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
};
use windows::Win32::{
    Foundation::*,
    UI::{Input::Pointer::*, WindowsAndMessaging::*},
};

pub const WM_TABLET_QUERYSYSTEMGESTURESTATUS: u32 = 0x02cc;
/// No waiting for a long press, and no circles around the pen.
const PLAIN_PEN: isize = 0x1 | 0x8 | 0x10 | 0x10000;
/// More would only be old news.
const MAX_HISTORY: usize = 64;

#[derive(Default)]
pub struct Touch {
    reported: Cell<(bool, bool)>,
    /// The finger or pen that went down first, and where it is on the screen.
    contact: Cell<Option<(u32, POINT)>>,
    /// All that are down.
    down: RefCell<HashSet<u32>>,
    /// The window that it moves, and which part of it was touched.
    moving: Cell<Option<(WinId, POINT)>>,
}

impl App {
    /// Tells the compositor what this computer has, if that is news.
    pub fn send_digitizers(&self) {
        if self.test_hooks.get() {
            return;
        }
        let have = unsafe { GetSystemMetrics(SM_DIGITIZER) } as u32;
        let has = |kinds| have & NID_READY != 0 && have & kinds != 0;
        self.report_digitizers(
            has(NID_INTEGRATED_TOUCH | NID_EXTERNAL_TOUCH),
            has(NID_INTEGRATED_PEN | NID_EXTERNAL_PEN),
        );
    }

    fn report_digitizers(&self, touch: bool, pen: bool) {
        if self.touch.reported.replace((touch, pen)) != (touch, pen) {
            self.send(ToCompositor::Digitizers { touch, pen });
        }
    }

    pub fn pointer_message(&self, w: &Win, msg: u32, wp: WPARAM) -> Option<LRESULT> {
        let id = wp.0 as u32 & 0xffff;
        if msg == WM_POINTERACTIVATE {
            return (!w.toplevel).then_some(LRESULT(PA_NOACTIVATE as isize));
        }
        if msg == WM_TABLET_QUERYSYSTEMGESTURESTATUS {
            return w.direct_input.get().1.then_some(LRESULT(PLAIN_PEN));
        }
        let mut kind = POINTER_INPUT_TYPE::default();
        unsafe { GetPointerType(id, &mut kind) }.ok()?;
        match kind {
            PT_TOUCH if w.direct_input.get().0 => self.finger(w, msg, id),
            PT_PEN if w.direct_input.get().1 => self.pen(w, msg, id),
            _ => None,
        }
    }

    fn finger(&self, w: &Win, msg: u32, id: u32) -> Option<LRESULT> {
        const DONE: Option<LRESULT> = Some(LRESULT(0));
        if msg == WM_POINTERCAPTURECHANGED {
            if self.lost(id) {
                self.send(ToCompositor::TouchCancel);
            }
            return DONE;
        }
        let mut info = POINTER_INFO::default();
        unsafe { GetPointerInfo(id, &mut info) }.ok()?;
        let phase = match msg {
            WM_POINTERDOWN => TouchPhase::Down,
            WM_POINTERUP => TouchPhase::Up,
            WM_POINTERUPDATE => TouchPhase::Move,
            _ => return DONE,
        };
        if self.contact(id, phase, info.ptPixelLocation) {
            return DONE;
        }
        if info.pointerFlags.contains(POINTER_FLAG_CANCELED) {
            self.send(ToCompositor::TouchCancel);
            return DONE;
        }
        let (x, y) = position(w, info.ptPixelLocation.x as f64, info.ptPixelLocation.y as f64);
        self.send(ToCompositor::Touch { win: w.id, id, x, y, phase });
        DONE
    }

    fn pen(&self, w: &Win, msg: u32, id: u32) -> Option<LRESULT> {
        const DONE: Option<LRESULT> = Some(LRESULT(0));
        let mut info = POINTER_PEN_INFO::default();
        if msg == WM_POINTERCAPTURECHANGED && !self.touch.down.borrow().contains(&id) {
            return DONE;
        }
        if matches!(msg, WM_POINTERLEAVE | WM_POINTERCAPTURECHANGED)
            || unsafe { GetPointerPenInfo(id, &mut info) }.is_err()
        {
            self.lost(id);
            self.send(ToCompositor::PenLeave);
            return DONE;
        }
        let phase = match msg {
            WM_POINTERDOWN => TouchPhase::Down,
            WM_POINTERUP => TouchPhase::Up,
            _ => TouchPhase::Move,
        };
        if self.contact(id, phase, info.pointerInfo.ptPixelLocation) {
            return DONE;
        }
        // Pens are faster than messages. The newest state comes first.
        let mut count = (info.pointerInfo.historyCount as usize).min(MAX_HISTORY) as u32;
        let mut states = vec![POINTER_PEN_INFO::default(); count as usize];
        let known = msg == WM_POINTERUPDATE
            && count > 1
            && unsafe { GetPointerPenInfoHistory(id, &mut count, Some(states.as_mut_ptr())) }.is_ok();
        if known {
            states.truncate(count as usize);
        } else {
            states = vec![info];
        }
        for info in states.iter().rev() {
            self.send(ToCompositor::Pen { win: w.id, state: pen_state(w, info) });
        }
        DONE
    }

    /// Returns whether it was down. This also comes after it was lifted.
    fn lost(&self, id: u32) -> bool {
        if self.touch.contact.get().is_some_and(|c| c.0 == id) {
            self.touch.contact.set(None);
            self.touch.moving.set(None);
        }
        self.touch.down.borrow_mut().remove(&id)
    }

    /// Keeps track of the first finger, or the pen. Returns whether it moves a window.
    fn contact(&self, id: u32, phase: TouchPhase, at: POINT) -> bool {
        let t = &self.touch;
        match phase {
            TouchPhase::Down => drop(t.down.borrow_mut().insert(id)),
            TouchPhase::Up => drop(t.down.borrow_mut().remove(&id)),
            TouchPhase::Move => {}
        }
        let current = t.contact.get().is_some_and(|c| c.0 == id);
        match phase {
            TouchPhase::Down if t.contact.get().is_none() => t.contact.set(Some((id, at))),
            TouchPhase::Move if current => t.contact.set(Some((id, at))),
            TouchPhase::Up if current => t.contact.set(None),
            _ => {}
        }
        let Some((win, grip)) = t.moving.get() else { return false };
        if current {
            if let Some(w) = self.win(win) {
                let (x, y) = (at.x - grip.x, at.y - grip.y);
                let _ = unsafe { SetWindowPos(w.hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
            }
            if phase == TouchPhase::Up {
                t.moving.set(None);
            }
        }
        true
    }

    /// Windows itself only moves windows with the mouse once an application has asked for
    /// touch input. Returns whether this is about a finger or a pen.
    pub fn move_by_touch(&self, w: &Win, hit: u32) -> bool {
        let Some((_, at)) = self.touch.contact.get() else { return false };
        let mut r = RECT::default();
        if hit == HTCAPTION && w.floating() && unsafe { GetWindowRect(w.hwnd, &mut r) }.is_ok() {
            self.touch.moving.set(Some((w.id, POINT { x: at.x - r.left, y: at.y - r.top })));
            self.send(ToCompositor::TouchCancel);
            self.send(ToCompositor::PenLeave);
        }
        true
    }

    /// wParam: what, number of the finger, contact, button, eraser and pressure
    pub fn test_touch(&self, w: &Win, wp: usize, lp: isize) {
        let direct = w.direct_input.get();
        let (win, x, y) = (w.id, lo(lp) as f64 / w.scale.get(), hi(lp) as f64 / w.scale.get());
        let id = (wp >> 8 & 0xff) as u32;
        let phase = [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up].get(wp & 0xff);
        let bit = |n: usize| wp >> n & 1 != 0;
        match (wp & 0xff, phase) {
            (_, Some(phase)) if direct.0 => self.send(ToCompositor::Touch { win, id, x, y, phase: *phase }),
            (3, _) => self.send(ToCompositor::TouchCancel),
            (4, _) if direct.1 => {
                let (contact, barrel, eraser) = (bit(16), bit(17), bit(18));
                let pressure = (wp >> 32) as f64 / 1024.;
                let state = PenState { x, y, pressure, tilt: (30., -10.), contact, barrel, eraser };
                self.send(ToCompositor::Pen { win, state });
            }
            (5, _) => self.send(ToCompositor::PenLeave),
            (6, _) => self.report_digitizers(lp & 1 != 0, lp & 2 != 0),
            _ => {}
        }
    }
}

/// From physical pixels on the screen, or parts of them, to the client area.
fn position(w: &Win, x: f64, y: f64) -> (f64, f64) {
    let (origin, s) = (w.client_origin(), w.scale.get());
    ((x - origin.x as f64) / s, (y - origin.y as f64) / s)
}

fn pen_state(w: &Win, info: &POINTER_PEN_INFO) -> PenState {
    let p = &info.pointerInfo;
    let contact = p.pointerFlags.contains(POINTER_FLAG_INCONTACT);
    let known = |mask| info.penMask & mask != 0;
    // Pens are more precise than the screen, which matters for thin lines.
    let (mut device, mut screen) = (RECT::default(), RECT::default());
    let exact = unsafe { GetPointerDeviceRects(p.sourceDevice, &mut device, &mut screen) }.is_ok()
        && device.right > device.left
        && device.bottom > device.top;
    let (x, y) = if exact {
        let part = |v: i32, from: i32, to: i32| (v - from) as f64 / (to - from) as f64;
        let at = p.ptHimetricLocation;
        (
            screen.left as f64 + part(at.x, device.left, device.right) * (screen.right - screen.left) as f64,
            screen.top as f64 + part(at.y, device.top, device.bottom) * (screen.bottom - screen.top) as f64,
        )
    } else {
        (p.ptPixelLocation.x as f64, p.ptPixelLocation.y as f64)
    };
    let (x, y) = position(w, x, y);
    PenState {
        x,
        y,
        pressure: match (contact, known(PEN_MASK_PRESSURE)) {
            (true, true) => info.pressure as f64 / 1024.,
            (contact, _) => contact as u8 as f64,
        },
        tilt: (
            if known(PEN_MASK_TILT_X) { info.tiltX as f64 } else { 0. },
            if known(PEN_MASK_TILT_Y) { info.tiltY as f64 } else { 0. },
        ),
        contact,
        barrel: info.penFlags & PEN_FLAG_BARREL != 0,
        eraser: info.penFlags & (PEN_FLAG_INVERTED | PEN_FLAG_ERASER) != 0,
    }
}
