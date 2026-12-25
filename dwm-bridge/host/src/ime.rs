//! Bridges Windows input methods (through IMM32, which modern TSF input
//! methods also serve) to zwp_text_input_v3.

use bridge_proto::{to_physical, ImeMode, Rect, ToCompositor};
use std::cell::{Cell, RefCell};
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient, LOGFONTW};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::{Input::Ime::*, WindowsAndMessaging::*};

pub struct Ime {
    pub mode: Cell<ImeMode>,
    /// Text cursor in screen pixels while a text field is active.
    caret: Cell<Option<RECT>>,
    owner: Cell<HWND>,
    has_caret: Cell<bool>,
    preedit: RefCell<String>,
}

impl Default for Ime {
    fn default() -> Self {
        Ime {
            mode: Cell::new(ImeMode::OverTheSpot),
            caret: Default::default(),
            owner: Default::default(),
            has_caret: Default::default(),
            preedit: Default::default(),
        }
    }
}

struct Context(HWND, HIMC);
impl Context {
    fn get(hwnd: HWND) -> Option<Self> {
        let himc = unsafe { ImmGetContext(hwnd) };
        (!himc.is_invalid()).then_some(Context(hwnd, himc))
    }
    fn string(&self, what: IME_COMPOSITION_STRING) -> String {
        unsafe {
            let bytes = ImmGetCompositionStringW(self.1, what, None, 0).max(0);
            let mut buf = vec![0u16; bytes as usize / 2];
            ImmGetCompositionStringW(self.1, what, Some(buf.as_mut_ptr().cast()), bytes as u32);
            String::from_utf16_lossy(&buf)
        }
    }
}
impl Drop for Context {
    fn drop(&mut self) {
        let _ = unsafe { ImmReleaseContext(self.0, self.1) };
    }
}

impl Ime {
    /// `text_win` holds the text field, `focus` is the window with Win32 focus.
    /// They differ when the field is inside a popup, which never takes focus.
    pub fn set_caret(&self, focus: HWND, field: Option<(HWND, Rect, Rect, f64)>) {
        let caret = field.map(|(text_win, r, crop, scale)| {
            let mut p = POINT { x: to_physical(r.x - crop.x, scale), y: to_physical(r.y - crop.y, scale) };
            let _ = unsafe { ClientToScreen(text_win, &mut p) };
            RECT {
                left: p.x,
                top: p.y,
                right: p.x + to_physical(r.w, scale).max(1),
                bottom: p.y + to_physical(r.h, scale).max(1),
            }
        });
        let was_on = self.caret.replace(caret).is_some() && self.owner.get() == focus;
        unsafe {
            if caret.is_some() && !was_on {
                self.disable();
                self.owner.set(focus);
                let _ = ImmAssociateContextEx(focus, HIMC::default(), IACE_DEFAULT);
            } else if caret.is_none() {
                self.disable();
            }
        }
        self.place();
    }

    fn disable(&self) {
        let owner = self.owner.replace(HWND::default());
        if !owner.is_invalid() {
            unsafe {
                if let Some(c) = Context::get(owner) {
                    let _ = ImmNotifyIME(c.1, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                }
                ImmAssociateContext(owner, HIMC::default());
                if self.has_caret.replace(false) {
                    let _ = DestroyCaret();
                }
            }
        }
        self.preedit.borrow_mut().clear();
    }

    /// New windows start without an IME, so that applications which do not use
    /// text-input (games, for example) get plain key events.
    pub fn detach(hwnd: HWND) {
        unsafe { ImmAssociateContext(hwnd, HIMC::default()) };
    }

    pub fn place(&self) {
        let (Some(screen), hwnd) = (self.caret.get(), self.owner.get()) else { return };
        let Some(c) = Context::get(hwnd) else { return };
        unsafe {
            let (mut a, mut b) =
                (POINT { x: screen.left, y: screen.top }, POINT { x: screen.right, y: screen.bottom });
            let _ = ScreenToClient(hwnd, &mut a);
            let _ = ScreenToClient(hwnd, &mut b);
            let area = RECT { left: a.x, top: a.y, right: b.x, bottom: b.y };
            // The protocol only tells the height of the text cursor, which is that
            // of a line. Common Latin fonts have an em of 85 to 87% of it.
            let em = ((b.y - a.y) as f64 * 0.86).round() as i32;
            let font = LOGFONTW { lfHeight: -em.max(12), ..Default::default() };
            let _ = ImmSetCompositionFontW(c.1, &font);
            let form = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: a, rcArea: area };
            let _ = ImmSetCompositionWindow(c.1, &form);
            // Keep the candidate list off the line being typed.
            let form = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_EXCLUDE, ptCurrentPos: a, rcArea: area };
            let _ = ImmSetCandidateWindow(c.1, &form);
            // Some input methods follow the system caret instead. It is never shown.
            if self.has_caret.replace(false) {
                let _ = DestroyCaret();
            }
            if CreateCaret(hwnd, None, (b.x - a.x).max(1), b.y - a.y).is_ok() {
                self.has_caret.set(true);
                let _ = SetCaretPos(a.x, a.y);
            }
        }
    }

    /// Handles WM_IME_*. Returns None for messages that are not its business.
    pub fn message(
        &self,
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        send: &dyn Fn(ToCompositor),
    ) -> Option<LRESULT> {
        let inline = self.mode.get() == ImeMode::Inline;
        let default = |lp| Some(unsafe { DefWindowProcW(hwnd, msg, wp, lp) });
        match msg {
            WM_IME_SETCONTEXT => {
                let hide = if inline { ISC_SHOWUICOMPOSITIONWINDOW as isize } else { 0 };
                default(LPARAM(lp.0 & !hide))
            }
            WM_IME_STARTCOMPOSITION => {
                self.place();
                if inline { Some(LRESULT(0)) } else { default(lp) }
            }
            WM_IME_COMPOSITION => {
                let flags = IME_COMPOSITION_STRING(lp.0 as u32);
                let c = Context::get(hwnd)?;
                if flags.contains(GCS_RESULTSTR) {
                    let text = c.string(GCS_RESULTSTR);
                    if !text.is_empty() {
                        self.preedit.borrow_mut().clear();
                        send(ToCompositor::ImeCommit { text });
                    }
                }
                if inline {
                    let text = if flags.contains(GCS_COMPSTR) { c.string(GCS_COMPSTR) } else { String::new() };
                    let units = unsafe { ImmGetCompositionStringW(c.1, GCS_CURSORPOS, None, 0) };
                    self.send_preedit(text, units, send);
                    return Some(LRESULT(0));
                }
                drop(c);
                // The default handler would deliver the result a second time as WM_IME_CHAR.
                let rest = flags & !GCS_RESULTSTR;
                if rest.0 == 0 && lp.0 != 0 {
                    return Some(LRESULT(0));
                }
                default(LPARAM(rest.0 as isize))
            }
            WM_IME_ENDCOMPOSITION => {
                if inline {
                    self.send_preedit(String::new(), 0, send);
                    return Some(LRESULT(0));
                }
                default(lp)
            }
            WM_IME_CHAR => Some(LRESULT(0)),
            _ => None,
        }
    }

    fn send_preedit(&self, text: String, utf16_cursor: i32, send: &dyn Fn(ToCompositor)) {
        if *self.preedit.borrow() == text && text.is_empty() {
            return;
        }
        *self.preedit.borrow_mut() = text.clone();
        let cursor = utf8_offset(&text, utf16_cursor.max(0) as usize) as i32;
        send(ToCompositor::ImePreedit { text, cursor });
    }

    /// Drives the real IMM composition machinery without a keyboard.
    pub fn test_compose(&self, hwnd: HWND, text: &str, finish: bool) -> bool {
        let Some(c) = Context::get(hwnd) else { return false };
        let units: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            // USER32 does this when a window gets the real focus, which test
            // windows avoid taking. Without it IMM sends no messages.
            type SetActive = unsafe extern "system" fn(HWND, HIMC, BOOL) -> BOOL;
            if let Ok(imm) = GetModuleHandleW(w!("imm32.dll")) {
                if let Some(f) = GetProcAddress(imm, s!("ImmSetActiveContext")) {
                    let _ = std::mem::transmute::<_, SetActive>(f)(hwnd, c.1, true.into());
                }
            }
            let ok = ImmSetCompositionStringW(
                c.1,
                SCS_SETSTR,
                Some(units.as_ptr().cast()),
                units.len() as u32 * 2,
                None,
                0,
            );
            if finish {
                let _ = ImmNotifyIME(c.1, NI_COMPOSITIONSTR, CPS_COMPLETE, 0);
            }
            ok.as_bool()
        }
    }
}

fn utf8_offset(s: &str, utf16: usize) -> usize {
    let mut seen = 0;
    for (i, c) in s.char_indices() {
        if seen >= utf16 {
            return i;
        }
        seen += c.len_utf16();
    }
    s.len()
}
