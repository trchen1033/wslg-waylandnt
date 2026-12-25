//! Maps each wl_surface to a DirectComposition visual. Nothing is composited
//! here: DWM blends the visuals together with the rest of the desktop.

use bridge_proto::{to_physical, Node, Rect, SurfId};
use std::{cell::RefCell, collections::HashMap};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, HWND, POINT, RECT};
use windows::Win32::Graphics::{
    Direct3D::*, Direct3D11::*, DirectComposition::*, Dxgi::Common::*, Dxgi::IDXGIDevice,
};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows_numerics::Matrix3x2;

struct Surf {
    content: IDCompositionSurface,
    visual: IDCompositionVisual2,
    size: (i32, i32),
    alpha: bool,
}

pub struct Gfx {
    ctx: ID3D11DeviceContext,
    dev: IDCompositionDesktopDevice,
    surfs: RefCell<HashMap<SurfId, Surf>>,
}

/// The visual tree of one HWND.
pub struct Target {
    _target: IDCompositionTarget,
    root: IDCompositionVisual2,
    /// Solid fill shown only while the window is larger than its contents.
    background: IDCompositionVisual2,
    background_on: RefCell<bool>,
    order: RefCell<Vec<SurfId>>,
}

impl Gfx {
    pub fn new() -> Result<Self> {
        unsafe {
            let create = |driver| {
                let (mut dev, mut ctx) = (None, None);
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )?;
                Ok::<_, windows::core::Error>((dev.unwrap(), ctx.unwrap()))
            };
            let (d3d, ctx): (ID3D11Device, ID3D11DeviceContext) =
                create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
            let dev = DCompositionCreateDevice2(&d3d.cast::<IDXGIDevice>()?)?;
            Ok(Gfx { ctx, dev, surfs: Default::default() })
        }
    }

    pub fn target(&self, hwnd: HWND, dark: bool) -> Result<Target> {
        unsafe {
            let target = self.dev.CreateTargetForHwnd(hwnd, true)?;
            let root = self.dev.CreateVisual()?;
            root.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            target.SetRoot(&root)?;
            let background = self.dev.CreateVisual()?;
            let fill = self.new_content(1, 1, false)?;
            let color: [u8; 4] = if dark { [32, 32, 32, 255] } else { [243, 243, 243, 255] };
            self.upload(&fill, Rect { x: 0, y: 0, w: 1, h: 1 }, &color)?;
            background.SetContent(&fill)?;
            background.SetTransform2(&Matrix3x2 { M11: 32768., M22: 32768., ..Default::default() })?;
            Ok(Target {
                _target: target,
                root,
                background,
                background_on: RefCell::new(false),
                order: Default::default(),
            })
        }
    }

    unsafe fn new_content(&self, w: i32, h: i32, alpha: bool) -> Result<IDCompositionSurface> {
        self.dev.CreateSurface(
            w as u32,
            h as u32,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            if alpha { DXGI_ALPHA_MODE_PREMULTIPLIED } else { DXGI_ALPHA_MODE_IGNORE },
        )
    }

    unsafe fn upload(&self, to: &IDCompositionSurface, r: Rect, pixels: &[u8]) -> Result<()> {
        let rect = RECT { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h };
        // The returned texture is a shared atlas; `at` is where our rect lives in it.
        let mut at = POINT::default();
        let tex: ID3D11Texture2D = to.BeginDraw(Some(&rect), &mut at)?;
        let region = D3D11_BOX {
            left: at.x as u32,
            top: at.y as u32,
            front: 0,
            right: (at.x + r.w) as u32,
            bottom: (at.y + r.h) as u32,
            back: 1,
        };
        self.ctx.UpdateSubresource(&tex, 0, Some(&region), pixels.as_ptr().cast(), r.w as u32 * 4, 0);
        to.EndDraw()
    }

    /// Applies a scene. Everything becomes visible at once in `commit`.
    pub fn apply(&self, t: &Target, crop: Rect, scale: f64, nodes: &[Node], payload: &[u8]) -> Result<()> {
        let mut surfs = self.surfs.borrow_mut();
        let mut rest = payload;
        for n in nodes {
            let stale = surfs.get(&n.surf).is_none_or(|s| s.size != n.buf || s.alpha != n.alpha);
            unsafe {
                if stale {
                    let content = self.new_content(n.buf.0, n.buf.1, n.alpha)?;
                    let visual = match surfs.remove(&n.surf) {
                        Some(s) => s.visual,
                        None => self.dev.CreateVisual()?,
                    };
                    visual.SetContent(&content)?;
                    surfs.insert(n.surf, Surf { content, visual, size: n.buf, alpha: n.alpha });
                }
                let s = &surfs[&n.surf];
                for &d in &n.damage {
                    let len = (d.w * d.h * 4) as usize;
                    let Some((pixels, tail)) = rest.split_at_checked(len) else { return Ok(()) };
                    self.upload(&s.content, d, pixels)?;
                    rest = tail;
                }
                // Buffers the client rendered for this exact scale map 1:1 to
                // physical pixels, so DWM does no filtering.
                let [sx, sy, sw, sh] = n.src;
                let zoom = |dst: i32, src: f64| (to_physical(dst, scale) as f64 / src) as f32;
                let (zx, zy) = (zoom(n.dst.w, sw), zoom(n.dst.h, sh));
                s.visual.SetTransform2(&Matrix3x2 {
                    M11: zx,
                    M12: 0.,
                    M21: 0.,
                    M22: zy,
                    M31: to_physical(n.dst.x - crop.x, scale) as f32 - sx as f32 * zx,
                    M32: to_physical(n.dst.y - crop.y, scale) as f32 - sy as f32 * zy,
                })?;
                if n.src == [0., 0., n.buf.0 as f64, n.buf.1 as f64] {
                    s.visual.SetClip(None)?;
                } else {
                    s.visual.SetClip2(&D2D_RECT_F {
                        left: sx as f32,
                        top: sy as f32,
                        right: (sx + sw) as f32,
                        bottom: (sy + sh) as f32,
                    })?;
                }
            }
        }
        let order: Vec<SurfId> = nodes.iter().map(|n| n.surf).collect();
        if *t.order.borrow() != order {
            unsafe {
                t.root.RemoveAllVisuals()?;
                *t.background_on.borrow_mut() = false;
                for id in &order {
                    // With no reference visual, `true` appends on top.
                    t.root.AddVisual(&surfs[id].visual, false, None)?;
                }
            }
            *t.order.borrow_mut() = order;
        }
        Ok(())
    }

    pub fn show_background(&self, t: &Target, on: bool) -> Result<()> {
        if *t.background_on.borrow() != on {
            unsafe {
                if on {
                    t.root.AddVisual(&t.background, true, None)?;
                } else {
                    t.root.RemoveVisual(&t.background)?;
                }
            }
            *t.background_on.borrow_mut() = on;
        }
        Ok(())
    }

    pub fn drop_surface(&self, id: SurfId) {
        self.surfs.borrow_mut().remove(&id);
    }

    pub fn commit(&self) -> Result<()> {
        unsafe { self.dev.Commit() }
    }
}
