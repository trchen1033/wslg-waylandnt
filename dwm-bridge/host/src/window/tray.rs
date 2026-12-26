//! Icons of applications in the notification area of the taskbar, and their menus.

use super::{icon, registry_flag, wndproc, App, Error, WM_TEST_TOAST, WM_TRAY};
use bridge_proto::{MenuEntry, ToCompositor, TrayButton};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};
use windows::core::{w, HSTRING};
use windows::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
};

/// The same as NIN_SELECT, with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

#[derive(Default)]
pub struct Tray {
    /// Invisible. Gets the clicks, and the messages for all top-level windows.
    pub window: Cell<HWND>,
    /// Message that Explorer sends when it has started again.
    taskbar_created: Cell<u32>,
    items: RefCell<HashMap<u16, Item>>,
    menu_open: Cell<bool>,
}

struct Item {
    tooltip: String,
    images: icon::Images,
    symbolic: bool,
    handle: HICON,
}

impl App {
    fn tray_window(&self) -> Result<HWND, Error> {
        if self.tray.window.get().is_invalid() {
            let class = w!("WlBridgeTray");
            unsafe {
                let instance = GetModuleHandleW(None)?.into();
                RegisterClassExW(&WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                });
                let style = (WS_EX_TOOLWINDOW, WS_POPUP);
                let window = CreateWindowExW(style.0, class, None, style.1, 0, 0, 0, 0, None, None, Some(instance), None)?;
                self.tray.window.set(window);
                self.tray.taskbar_created.set(RegisterWindowMessageW(w!("TaskbarCreated")));
            }
        }
        Ok(self.tray.window.get())
    }

    pub fn tray_item(&self, id: u16, tooltip: String, images: icon::Images, symbolic: bool) -> Result<(), Error> {
        self.tray_window()?;
        let handle = Default::default();
        let old = self.tray.items.borrow_mut().insert(id, Item { tooltip, images, symbolic, handle });
        self.show_tray_item(id);
        // Only now is the old icon no longer in use.
        old.map(|o| icon::destroy([o.handle]));
        Ok(())
    }

    pub fn tray_remove(&self, id: u16) {
        if let Some(item) = self.tray.items.borrow_mut().remove(&id) {
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.tray_data(id)) };
            icon::destroy([item.handle]);
        }
    }

    /// Windows would only notice when the mouse moves over them.
    pub fn tray_clear(&self) {
        let ids: Vec<u16> = self.tray.items.borrow().keys().copied().collect();
        ids.into_iter().for_each(|id| self.tray_remove(id));
    }

    fn tray_data(&self, id: u16) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.tray.window.get(),
            uID: id as u32,
            ..Default::default()
        }
    }

    /// Makes the icon for the present scale and colors.
    fn show_tray_item(&self, id: u16) {
        let mut data = self.tray_data(id);
        let mut items = self.tray.items.borrow_mut();
        let Some(item) = items.get_mut(&id) else { return };
        let icon = unsafe {
            let dpi = match FindWindowW(w!("Shell_TrayWnd"), None) {
                Ok(taskbar) => GetDpiForWindow(taskbar),
                Err(_) => GetDpiForSystem(),
            };
            let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(1) as usize;
            let mut pixels = icon::pixels(&item.images, size);
            if let Some(pixels) = pixels.as_mut().filter(|_| item.symbolic) {
                // Premultiplied, so this is black or white.
                let light = registry_flag(w!("SystemUsesLightTheme"));
                for p in pixels.chunks_exact_mut(4) {
                    let color = if light { 0 } else { p[3] };
                    p[..3].fill(color);
                }
            }
            icon::make(pixels, size)
        };
        let old = std::mem::replace(&mut item.handle, icon);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = match icon.is_invalid() {
            true => unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default(),
            false => icon,
        };
        let mut tip: Vec<u16> = item.tooltip.encode_utf16().take(data.szTip.len() - 1).collect();
        // Not half of a character.
        tip.pop_if(|last| (0xd800..0xdc00).contains(last));
        data.szTip[..tip.len()].copy_from_slice(&tip);
        drop(items);
        unsafe {
            if !Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() {
                // Without a taskbar this fails too. `TaskbarCreated` is the next chance.
                let _ = Shell_NotifyIconW(NIM_ADD, &data);
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
        }
        icon::destroy([old]);
    }

    pub fn tray_message(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if msg == WM_TRAY {
            let id = (lp.0 >> 16) as u16;
            let button = match lp.0 as u32 & 0xffff {
                NIN_SELECT | NIN_KEYSELECT => TrayButton::Left,
                WM_MBUTTONUP => TrayButton::Middle,
                WM_CONTEXTMENU => TrayButton::Right,
                _ => return Some(LRESULT(0)),
            };
            let (x, y) = (super::lo(wp.0 as isize), super::hi(wp.0 as isize));
            self.send(ToCompositor::TrayClick { id, button, x, y });
            return Some(LRESULT(0));
        }
        if msg == WM_TEST_TOAST && self.test_hooks.get() {
            self.toasts.test(wp.0 as u32, lp.0, &self.out);
            return Some(LRESULT(0));
        }
        if msg == self.tray.taskbar_created.get() || msg == WM_SETTINGCHANGE || msg == WM_DISPLAYCHANGE {
            let ids: Vec<u16> = self.tray.items.borrow().keys().copied().collect();
            ids.into_iter().for_each(|id| self.show_tray_item(id));
        }
        None
    }

    pub fn tray_menu(&self, id: u16, x: i32, y: i32, entries: &[MenuEntry]) -> Result<(), Error> {
        let window = self.tray_window()?;
        // Other messages, such as this one, are still handled while a menu is open.
        if self.tray.menu_open.get() {
            return Ok(());
        }
        let mut ids = Vec::new();
        let menu = build_menu(entries, &mut ids)?;
        self.tray.menu_open.set(true);
        let chosen = unsafe {
            // Otherwise a click elsewhere would not close the menu.
            if !self.no_activate.get() {
                let _ = SetForegroundWindow(window);
            }
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
            let chosen = TrackPopupMenuEx(menu, flags.0, x, y, window, None);
            let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            chosen.0
        };
        self.tray.menu_open.set(false);
        if let Some(entry) = (chosen as usize).checked_sub(1).and_then(|i| ids.get(i).copied()) {
            self.send(ToCompositor::TrayChosen { id, entry });
        }
        Ok(())
    }
}

/// Windows gets the position in `ids`, plus one, since zero means that nothing was chosen.
fn build_menu(entries: &[MenuEntry], ids: &mut Vec<i32>) -> Result<HMENU, Error> {
    unsafe {
        let menu = CreatePopupMenu()?;
        for (position, e) in entries.iter().enumerate() {
            if e.separator {
                AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
                continue;
            }
            let state = if e.enabled { MF_ENABLED } else { MF_GRAYED };
            let label = HSTRING::from(&e.label);
            if let Some(entries) = &e.submenu {
                // Destroyed together with this menu.
                let submenu = build_menu(entries, ids)?;
                AppendMenuW(menu, MF_POPUP | state, submenu.0 as usize, &label)?;
                continue;
            }
            ids.push(e.id);
            AppendMenuW(menu, MF_STRING | state, ids.len(), &label)?;
            let info = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_STATE,
                fType: if e.radio { MFT_RADIOCHECK } else { MFT_STRING },
                fState: (if e.checked { MFS_CHECKED } else { MFS_UNCHECKED })
                    | (if e.enabled { MFS_ENABLED } else { MFS_GRAYED }),
                ..Default::default()
            };
            SetMenuItemInfoW(menu, position as u32, true, &info)?;
        }
        Ok(menu)
    }
}
