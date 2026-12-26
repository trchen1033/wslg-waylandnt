//! Applications, mostly games, that lock the pointer in place or keep it in a part of
//! their window. That lasts as long as the window has the keyboard, so the user can get
//! out of it as from any Windows game, with Alt+Tab or the Windows key.

use crate::{scene, state::App};
use bridge_proto::{Rect, ToHost, WinId};
use smithay::{
    delegate_pointer_constraints, delegate_relative_pointer,
    input::pointer::PointerHandle,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point},
    wayland::{
        compositor::{RectangleKind, RegionAttributes},
        pointer_constraints::{with_pointer_constraint, PointerConstraint, PointerConstraintsHandler},
    },
};

pub struct Active {
    surface: WlSurface,
    win: WinId,
    /// Relative to the client area; None if the pointer is locked.
    area: Option<Rect>,
    /// Where an application that has locked the pointer wants it afterwards, on the surface.
    hint: Option<(f64, f64)>,
}

impl App {
    pub fn pointer_locked(&self) -> bool {
        self.constraint.as_ref().is_some_and(|c| c.area.is_none())
    }

    /// Called whenever something may have changed: an application can also end it without
    /// us being told.
    pub fn sync_constraint(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let focus = pointer.current_focus().filter(|s| s.is_alive() && !self.drag.active).and_then(|s| {
            let win = self.window_of(&s)?;
            (self.focus.is_some() && self.toplevel_of(win) == self.focus).then_some((s, win))
        });
        // First tell the previous one that it is over, if the pointer went elsewhere.
        let still_there = |c: &Active| focus.as_ref().is_some_and(|f| f.0 == c.surface);
        if let Some(old) = self.constraint.take_if(|c| !still_there(c)) {
            if old.surface.is_alive() {
                with_pointer_constraint(&old.surface, &pointer, |c| {
                    if let Some(c) = c.filter(|c| c.is_active()) {
                        c.deactivate();
                    }
                });
            }
            self.host.send(ToHost::ReleasePointer { to: None });
        }
        let Some((surface, win)) = focus else { return };

        let (ox, oy) = self.pointer_offset;
        let at = pointer.current_location() - Point::from((ox as f64, oy as f64));
        // Some(None) is a lock.
        let found = with_pointer_constraint(&surface, &pointer, |c| {
            let c = c?;
            let region = match &*c {
                PointerConstraint::Confined(c) => c.region().cloned(),
                PointerConstraint::Locked(c) => c.region().cloned(),
            };
            let locked = matches!(&*c, PointerConstraint::Locked(_));
            if !c.is_active() {
                if region.as_ref().is_some_and(|r| !r.contains(at.to_i32_floor())) {
                    return None;
                }
                c.activate();
            }
            Some((!locked).then_some(region))
        });
        let Some(crop) = self.windows.get(&win).map(|w| w.crop) else { return };
        let (dx, dy) = (ox - crop.x, oy - crop.y);
        let area = found.map(|region| {
            region.map(|region| {
                let (w, h) = scene::size_of(&surface);
                let r = bounds(region.as_ref(), w, h);
                Rect { x: r.x + dx, y: r.y + dy, ..r }
            })
        });
        if self.constraint.as_ref().map(|c| (c.win, c.area)) == area.map(|area| (win, area)) {
            return;
        }
        if let Some(old) = &self.constraint {
            let to = old.hint.map(|(x, y)| (win, x + dx as f64, y + dy as f64));
            if let Some((win, x, y)) = to {
                self.pointer_motion(win, (x, y));
            }
            if to.is_some() || area.is_none() {
                self.host.send(ToHost::ReleasePointer { to });
            }
        }
        self.constraint = area.map(|area| Active { surface, win, area, hint: None });
        if let Some(area) = area {
            self.host.send(ToHost::ConstrainPointer { win, area });
        }
    }
}

/// Windows can only use a rectangle.
fn bounds(region: Option<&RegionAttributes>, w: i32, h: i32) -> Rect {
    let all = Rect { x: 0, y: 0, w, h };
    let added = region.into_iter().flat_map(|r| &r.rects).filter(|(kind, _)| matches!(kind, RectangleKind::Add));
    let Some(sum) = added.map(|(_, r)| *r).reduce(|a, b| a.merge(b)) else { return all };
    let (left, top) = (sum.loc.x.max(0), sum.loc.y.max(0));
    let (right, bottom) = ((sum.loc.x + sum.size.w).min(w), (sum.loc.y + sum.size.h).min(h));
    if left >= right || top >= bottom {
        return all;
    }
    Rect { x: left, y: top, w: right - left, h: bottom - top }
}

impl PointerConstraintsHandler for App {
    fn new_constraint(&mut self, _: &WlSurface, _: &PointerHandle<Self>) {} // `sync_constraint` finds it.

    fn cursor_position_hint(&mut self, surface: &WlSurface, _: &PointerHandle<Self>, at: Point<f64, Logical>) {
        if let Some(c) = self.constraint.as_mut().filter(|c| c.surface == *surface && c.area.is_none()) {
            c.hint = Some((at.x, at.y));
        }
    }
}

delegate_pointer_constraints!(App);
delegate_relative_pointer!(App);

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Rectangle;

    #[test]
    fn region_is_cut_to_the_surface() {
        let region = |rects: &[(i32, i32, i32, i32)]| {
            let rect = |(x, y, w, h)| (RectangleKind::Add, Rectangle::new((x, y).into(), (w, h).into()));
            let region = RegionAttributes { rects: rects.iter().copied().map(rect).collect() };
            let r = bounds(Some(&region), 100, 50);
            (r.x, r.y, r.w, r.h)
        };
        assert_eq!(region(&[(10, 10, 20, 20), (50, 20, 100, 10)]), (10, 10, 90, 20));
        assert_eq!(region(&[(-5, 0, i32::MAX, 10)]), (0, 0, 100, 10));
        assert_eq!(region(&[(200, 0, 10, 10)]), (0, 0, 100, 50));
        assert_eq!(region(&[]), (0, 0, 100, 50));
    }
}
