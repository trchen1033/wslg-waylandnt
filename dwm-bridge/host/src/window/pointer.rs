//! Keeps the pointer in place for games and the like.

use super::{hi, lo, App, Win};
use bridge_proto::{Rect, ToCompositor, WinId};
use std::cell::Cell;
use windows::Win32::{
    Foundation::{LPARAM, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::{Input::*, WindowsAndMessaging::*},
};

#[derive(Default)]
pub struct Pointer {
    constraint: Cell<Option<Constraint>>,
    raw: Cell<bool>,
    /// Last position from a device that only knows positions, as in remote sessions.
    absolute: Cell<Option<(i32, i32)>>,
}

#[derive(Clone, Copy)]
struct Constraint {
    win: WinId,
    /// None: at `at`, in physical pixels of the client area
    area: Option<Rect>,
    at: (i32, i32),
}

impl App {
    pub fn constrain_pointer(&self, win: WinId, area: Option<Rect>) {
        let Some(w) = self.win(win) else { return };
        let (origin, (width, height)) = (w.client_origin(), w.client_size());
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        let at = ((p.x - origin.x).clamp(0, (width - 1).max(0)), (p.y - origin.y).clamp(0, (height - 1).max(0)));
        self.pointer.constraint.set(Some(Constraint { win, area, at }));
        self.clip_pointer();
    }

    pub fn release_pointer(&self, to: Option<(WinId, f64, f64)>) {
        self.pointer.constraint.set(None);
        self.clip_pointer();
        let to = to.and_then(|(win, x, y)| Some((self.win(win)?, x, y)));
        if let Some((w, x, y)) = to.filter(|_| self.focus.get().is_some() && !self.test_hooks.get()) {
            let s = w.scale.get();
            let mut p = POINT { x: (x * s).round() as i32, y: (y * s).round() as i32 };
            unsafe {
                let _ = ClientToScreen(w.hwnd, &mut p);
                let _ = SetCursorPos(p.x, p.y);
            }
        }
        // It was not told while the pointer was locked.
        if !self.pointer_inside.get() {
            self.send(ToCompositor::PointerLeave);
        }
    }

    /// Windows forgets this when another window gets the focus, and does not know when ours
    /// has moved.
    pub fn clip_pointer(&self) {
        let area = self.pointer_area();
        // Tests must leave the real pointer alone.
        if self.test_hooks.get() || (area.is_none() && !self.pointer.raw.get()) {
            return;
        }
        self.pointer.raw.set(area.is_some());
        let device = RAWINPUTDEVICE {
            usUsagePage: 1, // generic desktop
            usUsage: 2,     // mouse
            dwFlags: if area.is_some() { Default::default() } else { RIDEV_REMOVE },
            ..Default::default()
        };
        if area.is_none() {
            self.pointer.absolute.set(None);
        }
        unsafe {
            let _ = ClipCursor(area.as_ref().map(|r| r as *const RECT));
            if let Err(e) = RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) {
                eprintln!("wlhost: no movements from the mouse: {e}");
            }
        }
    }

    fn pointer_area(&self) -> Option<RECT> {
        let c = self.pointer.constraint.get()?;
        self.focus.get()?;
        let w: &Win = &*self.win(c.win)?;
        let (origin, s) = (w.client_origin(), w.scale.get());
        let (x, y, width, height) = match c.area {
            Some(r) => {
                let edge = |v: i32| (v as f64 * s).round() as i32;
                (edge(r.x), edge(r.y), edge(r.x + r.w) - edge(r.x), edge(r.y + r.h) - edge(r.y))
            }
            None => (c.at.0, c.at.1, 1, 1),
        };
        let (left, top) = (origin.x + x, origin.y + y);
        Some(RECT { left, top, right: left + width.max(1), bottom: top + height.max(1) })
    }

    pub fn raw_input(&self, lp: LPARAM) {
        let mut input = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let header = size_of::<RAWINPUTHEADER>() as u32;
        let data = Some((&raw mut input).cast());
        let n = unsafe { GetRawInputData(HRAWINPUT(lp.0 as *mut _), RID_INPUT, data, &mut size, header) };
        if n == u32::MAX || input.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        // SAFETY: the type says that it is a mouse.
        let mouse = unsafe { input.data.mouse };
        const ABSOLUTE: u16 = 1;
        const VIRTUAL_DESKTOP: u16 = 2;
        let (x, y) = (mouse.lLastX, mouse.lLastY);
        if mouse.usFlags.0 & ABSOLUTE == 0 {
            return self.moved_by(x, y);
        }
        // From 0 to 65535 across the screen.
        let (width, height) = match mouse.usFlags.0 & VIRTUAL_DESKTOP {
            0 => (SM_CXSCREEN, SM_CYSCREEN),
            _ => (SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN),
        };
        let pixels = |v: i32, metric| (v as i64 * unsafe { GetSystemMetrics(metric) } as i64 / 65536) as i32;
        let now = (pixels(x, width), pixels(y, height));
        if let Some(before) = self.pointer.absolute.replace(Some(now)) {
            self.moved_by(now.0 - before.0, now.1 - before.1);
        }
    }

    fn moved_by(&self, dx: i32, dy: i32) {
        if self.pointer.constraint.get().is_some() && (dx, dy) != (0, 0) {
            self.send(ToCompositor::PointerRelative { dx, dy });
        }
    }

    pub fn test_pointer(&self, what: usize, lp: isize) -> isize {
        if what == 1 {
            self.moved_by(lo(lp), hi(lp));
        }
        self.pointer_area().map_or(0, |r| ((r.right - r.left) as isize) << 16 | (r.bottom - r.top) as isize)
    }
}
