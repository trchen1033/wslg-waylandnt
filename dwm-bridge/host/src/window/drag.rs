//! Drag and drop through OLE.
//!
//! A drag from a Linux application becomes an ordinary OLE drag, also while it
//! is above our own windows: there it is reported as pointer motion, and the
//! compositor does the rest. See also `ToHost::StartDrag`.

use super::*;
use std::mem::ManuallyDrop;
use windows::core::{implement, Interface, Ref, Result};
use windows::Win32::System::{
    Com::{
        CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0,
        TYMED_HGLOBAL,
    },
    Ole::*,
    SystemServices::MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Shell::{
    CLSID_DragDropHelper, IDragSourceHelper, IDropTargetHelper, SHCreateDataObject, SHDoDragDrop, SHDRAGIMAGE,
};

/// How long to wait for the application's opinion when a drag enters a window.
/// Later on, the last answer counts.
const ANSWER_TIME: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct Drag {
    /// Shows the picture that Windows applications attach to what they drag.
    helper: OnceCell<Option<IDropTargetHelper>>,
    /// Whether the application under the pointer accepts.
    answer: Cell<Option<bool>>,
    /// A Linux application is dragging.
    own: Cell<bool>,
    /// The mouse buttons that it believes to be held.
    held: RefCell<Vec<u32>>,
    /// Position of the last report.
    at: Cell<(i32, i32)>,
}

impl Drag {
    pub fn is_own(&self) -> bool {
        self.own.get()
    }
    pub fn answer(&self, accepted: bool) {
        self.answer.set(Some(accepted));
    }
}

#[implement(IDropTarget)]
struct DropTarget {
    app: &'static App,
    win: WinId,
}

pub fn register(app: &'static App, w: &Win) -> Result<()> {
    let target: IDropTarget = DropTarget { app, win: w.id }.into();
    unsafe { RegisterDragDrop(w.hwnd, &target) }
}

pub fn revoke(w: &Win) {
    let _ = unsafe { RevokeDragDrop(w.hwnd) };
}

impl DropTarget {
    /// The pointer in Wayland coordinates.
    fn position(&self, w: &Win, p: &POINTL) -> (f64, f64) {
        self.app.drag.at.set((p.x, p.y));
        let (o, s) = (w.client_origin(), w.scale.get());
        ((p.x - o.x) as f64 / s, (p.y - o.y) as f64 / s)
    }

    fn effect(&self, allowed: DROPEFFECT) -> DROPEFFECT {
        match self.app.drag.answer.get() {
            // The source might delete the original after anything else.
            Some(true) => allowed & DROPEFFECT_COPY,
            _ => DROPEFFECT_NONE,
        }
    }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(&self, source: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let (app, drag) = (self.app, &self.app.drag);
        let allowed = unsafe { std::mem::replace(&mut *effect, DROPEFFECT_NONE) };
        let (Some(w), Some(source)) = (app.win(self.win), source.as_ref()) else { return Ok(()) };
        let (x, y) = self.position(&w, p);
        drag.answer.set(None);
        if drag.is_own() {
            app.send(ToCompositor::PointerMotion { win: w.id, x, y });
        } else {
            app.send(ToCompositor::DragEnter { win: w.id, x, y, contents: read(source) });
        }
        // GTK only answers to motion. Others may change their mind from no to yes,
        // as Wayland has two separate requests for this.
        app.send(ToCompositor::PointerMotion { win: w.id, x, y });
        let deadline = Instant::now() + ANSWER_TIME;
        while drag.answer.get() != Some(true) {
            match app.inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok((m, payload)) => app.handle(m, payload),
                Err(_) => break,
            }
        }
        let result = self.effect(allowed);
        unsafe { *effect = result };
        if let Some(h) = app.drag_helper() {
            let _ = unsafe { h.DragEnter(w.hwnd, source, &POINT { x: p.x, y: p.y }, result) };
        }
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // Also called while nothing moves.
        if self.app.drag.at.get() != (p.x, p.y) {
            self.motion(p);
        }
        let result = self.effect(unsafe { *effect });
        unsafe { *effect = result };
        if let Some(h) = self.app.drag_helper() {
            let _ = unsafe { h.DragOver(&POINT { x: p.x, y: p.y }, result) };
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        let own = self.app.drag.is_own();
        self.app.send(if own { ToCompositor::PointerLeave } else { ToCompositor::DragLeave });
        if let Some(h) = self.app.drag_helper() {
            let _ = unsafe { h.DragLeave() };
        }
        Ok(())
    }

    fn Drop(&self, source: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.motion(p);
        // The end of our own drag is reported by `start_drag`.
        if !self.app.drag.is_own() {
            self.app.send(ToCompositor::DragDrop);
        }
        let result = self.effect(unsafe { *effect });
        unsafe { *effect = result };
        if let (Some(h), Some(source)) = (self.app.drag_helper(), source.as_ref()) {
            let _ = unsafe { h.Drop(source, &POINT { x: p.x, y: p.y }, result) };
        }
        Ok(())
    }
}

impl DropTarget {
    fn motion(&self, p: &POINTL) {
        if let Some(w) = self.app.win(self.win) {
            let (x, y) = self.position(&w, p);
            self.app.send(ToCompositor::PointerMotion { win: w.id, x, y });
        }
    }
}

impl App {
    fn drag_helper(&self) -> Option<&IDropTargetHelper> {
        let create = || unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok();
        self.drag.helper.get_or_init(create).as_ref()
    }

    /// Returns when the drag has ended. Messages are processed in the meantime.
    pub fn start_drag(&self, contents: &Contents, image: Option<((i32, i32), (i32, i32))>, pixels: &[u8]) -> Result<()> {
        let test = self.test_hooks.get();
        // Without the button, Windows would drop at once.
        if self.drag.is_own() || self.buttons.borrow().is_empty() || !(test || left_button_held()) {
            return Ok(());
        }
        let source: IDataObject = unsafe { SHCreateDataObject(None, None, None::<&IDataObject>)? };
        for (format, memory) in data::encode(contents)? {
            let medium = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: memory.handle() },
                pUnkForRelease: ManuallyDrop::new(None),
            };
            unsafe { source.SetData(&format_of(format), &medium, true)? };
            memory.given_away();
        }
        if let Some((size, hot)) = image {
            // Without a picture it works just as well.
            if let Err(e) = self.attach_image(&source, size, hot, pixels) {
                eprintln!("wlhost: no picture for the drag: {e}");
            }
        }
        // Windows takes the mouse away from us, which must not look like a release.
        let held: Vec<u32> = self.buttons.borrow_mut().drain().collect();
        *self.drag.held.borrow_mut() = held;
        self.drag.own.set(true);
        self.pointer_inside.set(false);
        let _ = unsafe { ReleaseCapture() };
        // The application is asked again when Windows reports the first window.
        self.send(ToCompositor::PointerLeave);
        if test {
            // The mouse belongs to the user. Leave the data where the test can see
            // it, and let the test report the drag.
            return unsafe { OleSetClipboard(&source).and_then(|_| OleFlushClipboard()) };
        }
        let result = unsafe { SHDoDragDrop(None, &source, None::<&IDropSource>, DROPEFFECT_COPY) };
        self.finish_drag();
        result.map(|_| ())
    }

    /// Ends the drag for the compositor, where the pointer is: on the window that
    /// was the target, or outside if there was none or the drag was cancelled.
    fn finish_drag(&self) {
        self.drag.own.set(false);
        for code in self.drag.held.take() {
            self.send(ToCompositor::PointerButton { code, pressed: false });
        }
    }

    fn attach_image(&self, source: &IDataObject, (w, h): (i32, i32), hot: (i32, i32), pixels: &[u8]) -> Result<()> {
        if w <= 0 || h <= 0 || pixels.len() != w as usize * h as usize * 4 {
            return Err(E_INVALIDARG.into());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let Some(helper) = self.drag_helper() else { return Ok(()) };
        let helper: IDragSourceHelper = helper.cast()?;
        unsafe {
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            let image = SHDRAGIMAGE {
                sizeDragImage: SIZE { cx: w, cy: h },
                ptOffset: POINT { x: hot.0, y: hot.1 },
                hbmpDragImage: bitmap,
                crColorKey: COLORREF(u32::MAX), // CLR_NONE
            };
            // On success the bitmap belongs to Windows.
            helper.InitializeFromBitmap(&image, source).inspect_err(|_| {
                let _ = DeleteObject(bitmap.into());
            })
        }
    }

    /// Test hook: what OLE would do. A drag from Windows has the clipboard contents.
    pub fn test_drag(&'static self, w: &Win, step: usize, x: i32, y: i32) -> Result<bool> {
        let target: IDropTarget = DropTarget { app: self, win: w.id }.into();
        let o = w.client_origin();
        let p = POINTL { x: o.x + x, y: o.y + y };
        let keys = MODIFIERKEYS_FLAGS(1);
        let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        unsafe {
            match step {
                0 => target.DragEnter(&OleGetClipboard()?, keys, p, &mut effect)?,
                1 => target.DragOver(keys, p, &mut effect)?,
                2 => target.DragLeave()?,
                _ => {
                    // OLE does not drop where the last answer was no.
                    target.DragOver(keys, p, &mut effect)?;
                    if effect == DROPEFFECT_NONE {
                        target.DragLeave()?;
                    } else {
                        target.Drop(&OleGetClipboard()?, keys, p, &mut effect)?;
                    }
                    if self.drag.is_own() {
                        self.finish_drag();
                    }
                }
            }
        }
        Ok(step != 2 && effect == DROPEFFECT_COPY)
    }
}

fn left_button_held() -> bool {
    unsafe {
        // This function is about the physical buttons.
        let left = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(left.0 as i32) < 0
    }
}

fn format_of(format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

/// Read when the drag enters, not when it ends: Linux applications may ask early.
fn read(source: &IDataObject) -> Contents {
    let mut media = Vec::new();
    // SAFETY: the memory is released afterwards.
    let contents = unsafe {
        // A program that has files does not need to provide its pictures as well.
        let has_files = source.QueryGetData(&format_of(data::formats(Kind::Files)[0])).is_ok();
        let kinds: Vec<_> = Kind::ALL.into_iter().filter(|k| !(has_files && *k == Kind::Image)).collect();
        data::decode(&kinds, |format| {
            let medium = source.GetData(&format_of(format)).ok()?;
            let memory = (medium.tymed == TYMED_HGLOBAL.0 as u32).then(|| medium.u.hGlobal);
            media.push(medium);
            memory
        })
    };
    for mut medium in media {
        unsafe { ReleaseStgMedium(&mut medium) };
    }
    data::finish(contents)
}
