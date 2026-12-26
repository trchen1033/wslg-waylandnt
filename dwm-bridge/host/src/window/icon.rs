//! The icon of a window, in the title bar, the taskbar and the task switcher.

use super::{make_icon, Error, Win};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    UI::{HiDpi::GetSystemMetricsForDpi, WindowsAndMessaging::*},
};

/// Square images in premultiplied BGRA, by the length of their edges.
pub type Images = Rc<Vec<(usize, Vec<u8>)>>;

#[derive(Default)]
pub struct Icon {
    images: RefCell<Images>,
    /// What Windows uses at present: it does not copy them.
    handles: Cell<[HICON; 2]>,
}

/// Takes apart what the compositor has sent.
pub fn images(sizes: &[u32], mut payload: &[u8]) -> Result<Images, Error> {
    let mut images = Vec::new();
    for size in sizes.iter().map(|s| *s as usize) {
        let len = size.checked_mul(size).and_then(|n| n.checked_mul(4)).filter(|n| *n > 0);
        let (pixels, rest) = len.and_then(|n| payload.split_at_checked(n)).ok_or("bad icon")?;
        images.push((size, pixels.to_vec()));
        payload = rest;
    }
    images.sort_by_key(|(size, _)| *size);
    Ok(images.into())
}

impl Icon {
    pub fn images(&self) -> Images {
        self.images.borrow().clone()
    }

    pub fn set(&self, w: &Win, images: Images) {
        *self.images.borrow_mut() = images;
        self.refresh(w);
    }

    /// Makes icons for the present scale.
    pub fn refresh(&self, w: &Win) {
        let images = self.images();
        if images.is_empty() {
            return;
        }
        let dpi = (w.scale.get() * 96.).round() as u32;
        let new = [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)].map(|(which, metric)| {
            let size = unsafe { GetSystemMetricsForDpi(metric, dpi) }.max(1) as usize;
            let icon = make(pixels(&images, size), size);
            unsafe { SendMessageW(w.hwnd, WM_SETICON, Some(WPARAM(which as usize)), Some(LPARAM(icon.0 as isize))) };
            icon
        });
        destroy(self.handles.replace(new));
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        destroy(self.handles.get());
    }
}

/// In exactly this size, unless there is no image at all.
pub fn pixels(images: &Images, size: usize) -> Option<Vec<u8>> {
    let (have, pixels) = images.iter().find(|(s, _)| *s >= size).or(images.last())?;
    Some(if *have == size { pixels.clone() } else { resize(pixels, *have, size) })
}

pub fn make(pixels: Option<Vec<u8>>, size: usize) -> HICON {
    pixels.and_then(|p| make_icon(size as i32, size as i32, None, p).ok()).unwrap_or_default()
}

pub fn destroy<const N: usize>(icons: [HICON; N]) {
    for icon in icons.into_iter().filter(|i| !i.is_invalid()) {
        let _ = unsafe { DestroyIcon(icon) };
    }
}

/// Each new pixel is the average of the area that it covers.
fn resize(pixels: &[u8], from: usize, to: usize) -> Vec<u8> {
    let step = from as f32 / to as f32;
    // The old pixels below a new one, and how much of each.
    let covered: Vec<Vec<(usize, f32)>> = (0..to)
        .map(|i| {
            let (start, end) = (i as f32 * step, (i + 1) as f32 * step);
            (start as usize..from.min(end.ceil() as usize))
                .map(|p| (p, end.min((p + 1) as f32) - start.max(p as f32)))
                .collect()
        })
        .collect();
    let mut out = Vec::with_capacity(to * to * 4);
    for row in &covered {
        for column in &covered {
            let mut sum = [0f32; 4];
            for (y, wy) in row {
                for (x, wx) in column {
                    for (s, c) in sum.iter_mut().zip(&pixels[(y * from + x) * 4..]) {
                        *s += *c as f32 * wx * wy;
                    }
                }
            }
            out.extend(sum.map(|s| (s / (step * step)).round() as u8));
        }
    }
    out
}
