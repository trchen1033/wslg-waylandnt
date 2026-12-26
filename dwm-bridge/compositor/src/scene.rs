//! Reads the state of surface trees: which buffer goes where, and which of its
//! pixels changed. No pixel is ever blended or converted here.

use crate::shm::Arena;
use bridge_proto::{Node, Rect, SurfId, ToHost};
use smithay::{
    input::pointer::CursorImageSurfaceData,
    reexports::wayland_server::protocol::{
        wl_buffer::WlBuffer, wl_callback::WlCallback, wl_shm::Format, wl_surface::WlSurface,
    },
    wayland::{
        compositor::{
            with_states, with_surface_tree_downward, with_surface_tree_upward, BufferAssignment, Damage,
            SubsurfaceCachedState, SurfaceAttributes, SurfaceData, TraversalAction,
        },
        shell::xdg::SurfaceCachedState,
        shm::with_buffer_contents,
        viewporter::{ensure_viewport_valid, ViewportCachedState},
    },
};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicU32, Ordering},
};

/// Beyond this many rectangles, their bounding box is sent instead.
const MAX_DAMAGE_RECTS: usize = 16;

pub enum Pixels {
    Shared { offset: usize, len: usize },
    Inline(Vec<u8>),
}

struct Surf {
    id: SurfId,
    /// Set until its pixels have been copied, then released.
    buffer: Option<WlBuffer>,
    /// Buffer size in pixels; None while nothing is attached.
    size: Option<(i32, i32)>,
    alpha: bool,
    /// Size and format of what the host has.
    sent: Option<((i32, i32), bool)>,
    /// In buffer pixels.
    damage: Vec<Rect>,
    /// Surface size and source rectangle, from buffer scale and viewport.
    dst: (i32, i32),
    src: [f64; 4],
    unmapped: bool,
}

impl Surf {
    fn new() -> RefCell<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        RefCell::new(Surf {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            buffer: None,
            size: None,
            alpha: true,
            sent: None,
            damage: Vec::new(),
            dst: (0, 0),
            src: [0.; 4],
            unmapped: false,
        })
    }
}

fn surf(states: &SurfaceData) -> &RefCell<Surf> {
    states.data_map.get_or_insert(Surf::new)
}

pub fn surface_id(surface: &WlSurface) -> Option<SurfId> {
    with_states(surface, |s| s.data_map.get::<RefCell<Surf>>().map(|d| d.borrow().id))
}

pub fn has_content(surface: &WlSurface) -> bool {
    with_states(surface, |s| surf(s).borrow().size.is_some())
}

/// Whether the last buffer change removed the contents. Clears the flag.
pub fn was_unmapped(surface: &WlSurface) -> bool {
    with_states(surface, |s| std::mem::take(&mut surf(s).borrow_mut().unmapped))
}

fn offset(states: &SurfaceData, parent: &(i32, i32)) -> (i32, i32) {
    if states.role != Some("subsurface") {
        return *parent;
    }
    let at = states.cached_state.get::<SubsurfaceCachedState>().current().location;
    (parent.0 + at.x, parent.1 + at.y)
}

/// Visits mapped surfaces bottom to top with their position in the tree.
fn visit(root: &WlSurface, mut f: impl FnMut(&WlSurface, &SurfaceData, (i32, i32))) {
    with_surface_tree_upward(
        root,
        (0, 0),
        |_, states, parent| match surf(states).borrow().size {
            Some(_) => TraversalAction::DoChildren(offset(states, parent)),
            None => TraversalAction::SkipChildren,
        },
        |s, states, parent| {
            if surf(states).borrow().size.is_some() {
                f(s, states, offset(states, parent));
            }
        },
        |_, _, _| true,
    );
}

/// Moves newly committed buffers and damage of a whole tree into our state.
pub fn take_buffers(root: &WlSurface) {
    with_surface_tree_upward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| take_buffer(states),
        |_, _, _| true,
    );
}

fn take_buffer(states: &SurfaceData) {
    let mut d = surf(states).borrow_mut();
    let mut guard = states.cached_state.get::<SurfaceAttributes>();
    let attrs = guard.current();
    match attrs.buffer.take() {
        Some(BufferAssignment::NewBuffer(b)) => {
            // SAFETY of the pointer is not a concern: only metadata is used.
            match with_buffer_contents(&b, |_, _, data| data) {
                Ok(data) => {
                    let size = (data.width, data.height);
                    if d.size != Some(size) {
                        d.damage.clear();
                    }
                    d.size = Some(size);
                    d.alpha = data.format != Format::Xrgb8888;
                    d.unmapped = false;
                    if let Some(old) = d.buffer.replace(b) {
                        old.release();
                    }
                }
                Err(e) => tracing::warn!("unusable buffer: {e}"),
            }
        }
        Some(BufferAssignment::Removed) => {
            if let Some(old) = d.buffer.take() {
                old.release();
            }
            d.size = None;
            d.sent = None;
            d.damage.clear();
            d.unmapped = true;
        }
        None => {}
    }
    let Some((w, h)) = d.size else {
        attrs.damage.clear();
        return;
    };
    let scale = attrs.buffer_scale.max(1);
    let logical = (w / scale, h / scale);
    let valid = ensure_viewport_valid(states, logical.into());
    let mut view = states.cached_state.get::<ViewportCachedState>();
    let view = view.current();
    d.src = match view.src.filter(|_| valid) {
        Some(r) => [r.loc.x, r.loc.y, r.size.w, r.size.h].map(|v| v * scale as f64),
        None => [0., 0., w as f64, h as f64],
    };
    d.dst = view.size().map_or(logical, |s| (s.w, s.h));

    let [sx, sy, sw, sh] = d.src;
    let (kx, ky) = (sw / d.dst.0.max(1) as f64, sh / d.dst.1.max(1) as f64);
    for damage in attrs.damage.drain(..) {
        let r = match damage {
            Damage::Buffer(r) => clip(r.loc.x, r.loc.y, r.size.w, r.size.h, (w, h)),
            Damage::Surface(r) => {
                // Round outward, with a pixel to spare for filtering clients.
                let (x, y) = (r.loc.x as f64 * kx + sx, r.loc.y as f64 * ky + sy);
                let (x2, y2) = (x + r.size.w as f64 * kx, y + r.size.h as f64 * ky);
                let (x, y) = (x.floor().max(0.) as i32, y.floor().max(0.) as i32);
                let (x2, y2) = (x2.ceil().min(w as f64) as i32, y2.ceil().min(h as f64) as i32);
                clip(x - 1, y - 1, x2 - x + 2, y2 - y + 2, (w, h))
            }
        };
        d.damage.extend(r);
    }
    simplify(&mut d.damage);
}

fn clip(x: i32, y: i32, w: i32, h: i32, (bw, bh): (i32, i32)) -> Option<Rect> {
    let (x1, y1) = (x.max(0), y.max(0));
    let (x2, y2) = (x.saturating_add(w).min(bw), y.saturating_add(h).min(bh));
    (x2 > x1 && y2 > y1).then_some(Rect { x: x1, y: y1, w: x2 - x1, h: y2 - y1 })
}

fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    let (x2, y2) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
    Rect { x, y, w: x2 - x, h: y2 - y }
}

fn simplify(damage: &mut Vec<Rect>) {
    let contains = |a: &Rect, b: &Rect| union(*a, *b) == *a;
    let mut kept: Vec<Rect> = Vec::new();
    for r in damage.drain(..) {
        if !kept.iter().any(|k| contains(k, &r)) {
            kept.retain(|k| !contains(&r, k));
            kept.push(r);
        }
    }
    let area = |r: &Rect| r.w as i64 * r.h as i64;
    if let Some(bounds) = kept.iter().copied().reduce(union) {
        if kept.len() > MAX_DAMAGE_RECTS || kept.iter().map(area).sum::<i64>() >= area(&bounds) {
            kept = vec![bounds];
        }
    }
    *damage = kept;
}

/// Describes the tree for the host, copies changed pixels out and releases the
/// client's buffers.
pub fn collect(root: &WlSurface, arena: Option<&mut Arena>) -> (Vec<Node>, Pixels) {
    let mut nodes = Vec::new();
    let mut buffers = Vec::new();
    let mut total = 0;
    visit(root, |_, states, (x, y)| {
        let mut d = surf(states).borrow_mut();
        let buf = d.size.unwrap();
        let buffer = d.buffer.take();
        if buffer.is_some() && d.sent != Some((buf, d.alpha)) {
            d.damage = vec![Rect { x: 0, y: 0, w: buf.0, h: buf.1 }];
            d.sent = Some((buf, d.alpha));
        }
        // Damage without a new buffer has nothing to show.
        let damage = std::mem::take(&mut d.damage);
        let damage = if buffer.is_some() { damage } else { Vec::new() };
        total += damage.iter().map(|r| (r.w * r.h * 4) as usize).sum::<usize>();
        buffers.push(buffer);
        nodes.push(Node {
            surf: d.id,
            dst: Rect { x, y, w: d.dst.0, h: d.dst.1 },
            src: d.src,
            buf,
            alpha: d.alpha,
            damage,
        });
    });

    let mut inline = Vec::new();
    let shared = arena.filter(|_| total > 0).and_then(|a| {
        let offset = a.alloc(total)?;
        Some((offset, a.at(offset)))
    });
    let mut out = match shared {
        Some((_, ptr)) => ptr,
        None => {
            inline = vec![0u8; total];
            inline.as_mut_ptr()
        }
    };
    for (node, buffer) in nodes.iter().zip(buffers) {
        let Some(buffer) = buffer else { continue };
        for r in &node.damage {
            let _ = with_buffer_contents(&buffer, |pool, len, data| unsafe {
                copy_rect(pool, len, data.offset, data.stride, *r, out);
            });
            out = unsafe { out.add((r.w * r.h * 4) as usize) };
        }
        buffer.release();
    }
    let pixels = match shared {
        Some((offset, _)) => Pixels::Shared { offset, len: total },
        None => Pixels::Inline(inline),
    };
    (nodes, pixels)
}

/// Copies one rectangle out of a client's pool. Raw pointers throughout, as the
/// client may write to the pool at any time.
unsafe fn copy_rect(pool: *const u8, len: usize, offset: i32, stride: i32, r: Rect, mut out: *mut u8) {
    let row = r.w as usize * 4;
    for y in r.y..r.y + r.h {
        let start = offset as usize + y as usize * stride as usize + r.x as usize * 4;
        if start + row > len {
            return;
        }
        std::ptr::copy_nonoverlapping(pool.add(start), out, row);
        out = out.add(row);
    }
}

pub fn take_callbacks(root: &WlSurface) -> Vec<WlCallback> {
    let mut all = Vec::new();
    with_surface_tree_upward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            all.append(&mut states.cached_state.get::<SurfaceAttributes>().current().frame_callbacks);
        },
        |_, _, _| true,
    );
    all
}

/// Bounding box of a surface and its subsurfaces.
pub fn extent(root: &WlSurface) -> Rect {
    let mut all: Option<Rect> = None;
    visit(root, |_, states, (x, y)| {
        let (w, h) = surf(states).borrow().dst;
        let r = Rect { x, y, w, h };
        all = Some(all.map_or(r, |a| union(a, r)));
    });
    all.unwrap_or_default()
}

/// The window without client-drawn shadows.
pub fn window_geometry(root: &WlSurface) -> Rect {
    let extent = extent(root);
    let set = with_states(root, |s| s.cached_state.get::<SurfaceCachedState>().current().geometry);
    set.and_then(|g| {
        let (x, y) = (g.loc.x.max(extent.x), g.loc.y.max(extent.y));
        let x2 = (g.loc.x + g.size.w).min(extent.x + extent.w);
        let y2 = (g.loc.y + g.size.h).min(extent.y + extent.h);
        (x2 > x && y2 > y).then_some(Rect { x, y, w: x2 - x, h: y2 - y })
    })
    .unwrap_or(extent)
}

/// Topmost surface accepting input at a point, with its position in the tree.
pub fn surface_at(root: &WlSurface, at: (f64, f64)) -> Option<(WlSurface, (i32, i32))> {
    let found = RefCell::new(None);
    with_surface_tree_downward(
        root,
        (0, 0),
        |_, states, parent| match surf(states).borrow().size {
            Some(_) => TraversalAction::DoChildren(offset(states, parent)),
            None => TraversalAction::SkipChildren,
        },
        |s, states, parent| {
            let d = surf(states).borrow();
            if found.borrow().is_some() || d.size.is_none() {
                return;
            }
            let o = offset(states, parent);
            let (x, y) = ((at.0 - o.0 as f64).floor() as i32, (at.1 - o.1 as f64).floor() as i32);
            let inside = x >= 0 && y >= 0 && x < d.dst.0 && y < d.dst.1;
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            if inside && attrs.current().input_region.as_ref().is_none_or(|r| r.contains((x, y))) {
                *found.borrow_mut() = Some((s.clone(), o));
            }
        },
        |_, _, _| found.borrow().is_none(),
    );
    found.into_inner()
}

/// Zero if it is not on the screen.
pub fn size_of(surface: &WlSurface) -> (i32, i32) {
    with_states(surface, |states| surf(states).borrow().dst)
}

pub fn cursor_image(surface: &WlSurface) -> Option<(ToHost, Vec<u8>)> {
    let ((w, h), _, pixels) = image(surface)?;
    with_states(surface, |states| {
        let scale = states.cached_state.get::<SurfaceAttributes>().current().buffer_scale;
        let hot = states.data_map.get::<CursorImageSurfaceData>()?.lock().unwrap().hotspot;
        Some((ToHost::CursorImage { w, h, hot: (hot.x * scale, hot.y * scale) }, pixels))
    })
}

/// All pixels of a buffer, and its size.
pub fn buffer_pixels(buffer: &WlBuffer) -> Option<((i32, i32), Vec<u8>)> {
    with_buffer_contents(buffer, |pool, len, data| {
        let (w, h) = (data.width, data.height);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        // SAFETY: this is the pool, and there is room for all of the buffer.
        unsafe { copy_rect(pool, len, data.offset, data.stride, Rect { x: 0, y: 0, w, h }, pixels.as_mut_ptr()) };
        if data.format == Format::Xrgb8888 {
            pixels.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        }
        ((w, h), pixels)
    })
    .ok()
}

/// Size in pixels, pixels per logical pixel, and the pixels of a single surface.
pub fn image(surface: &WlSurface) -> Option<((i32, i32), f64, Vec<u8>)> {
    with_states(surface, |states| {
        let mut d = surf(states).borrow_mut();
        let (w, h) = d.size?;
        let buffer = d.buffer.take()?;
        let contents = buffer_pixels(&buffer);
        // Kept, as clients may switch back to a cursor without a new commit.
        d.buffer = Some(buffer);
        let (_, pixels) = contents?;
        Some(((w, h), w as f64 / d.dst.0.max(1) as f64, pixels))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn damage_is_clipped_and_merged() {
        assert_eq!(clip(-5, -5, i32::MAX, i32::MAX, (10, 20)), Some(r(0, 0, 10, 20)));
        assert_eq!(clip(10, 0, 5, 5, (10, 20)), None);
        let mut d = vec![r(0, 0, 10, 10), r(2, 2, 3, 3), r(50, 50, 5, 5)];
        simplify(&mut d);
        assert_eq!(d, [r(0, 0, 10, 10), r(50, 50, 5, 5)]);
        let mut d: Vec<_> = (0..40).map(|i| r(i * 10, i * 10, 1, 1)).collect();
        simplify(&mut d);
        assert_eq!(d, [r(0, 0, 391, 391)]);
    }

    #[test]
    fn copy_stays_inside_the_pool() {
        let pool: Vec<u8> = (0..64).collect();
        let mut out = [0xffu8; 16];
        unsafe { copy_rect(pool.as_ptr(), pool.len(), 0, 16, r(1, 1, 2, 2), out.as_mut_ptr()) };
        assert_eq!(out[..8], pool[20..28]);
        assert_eq!(out[8..], pool[36..44]);
        let mut out = [0xffu8; 16];
        unsafe { copy_rect(pool.as_ptr(), pool.len(), 0, 16, r(2, 3, 2, 2), out.as_mut_ptr()) };
        assert_eq!(out[8..], [0xff; 8]);
    }
}
