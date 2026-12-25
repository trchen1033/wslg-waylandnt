//! Windows scancodes to evdev codes, and the active Windows layout as a table
//! from which the compositor builds an xkb keymap. Layouts therefore never have
//! to be configured on the Linux side.

use bridge_proto::{KeyEntry, Sym, ToCompositor};
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};

pub fn evdev_code(scancode: u32, extended: bool) -> Option<u16> {
    Some(match (extended, scancode) {
        (false, 0x45) => 119, // Pause
        (false, 0x54) => 99,  // Alt+PrintScreen
        (false, 1..=0x58) => scancode as u16,
        (false, 0x64..=0x6E) => (scancode - 0x64 + 183) as u16, // F13-F23
        (false, 0x76) => 194,
        (false, 0x70) => 93,
        (false, 0x73) => 89,
        (false, 0x79) => 92,
        (false, 0x7B) => 94,
        (false, 0x7D) => 124,
        (true, 0x1C) => 96,
        (true, 0x1D) => 97,
        (true, 0x35) => 98,
        (true, 0x37) => 99,
        (true, 0x38) => 100,
        (true, 0x45) => 69, // NumLock
        (true, 0x46) => 119,
        (true, 0x47) => 102,
        (true, 0x48) => 103,
        (true, 0x49) => 104,
        (true, 0x4B) => 105,
        (true, 0x4D) => 106,
        (true, 0x4F) => 107,
        (true, 0x50) => 108,
        (true, 0x51) => 109,
        (true, 0x52) => 110,
        (true, 0x53) => 111,
        (true, 0x5B) => 125,
        (true, 0x5C) => 126,
        (true, 0x5D) => 127,
        (true, 0x20) => 113,
        (true, 0x2E) => 114,
        (true, 0x30) => 115,
        (true, 0x19) => 163,
        (true, 0x22) => 164,
        (true, 0x10) => 165,
        (true, 0x24) => 166,
        _ => return None,
    })
}

/// Tells left from right for Shift, Ctrl and Alt.
pub fn sided(vk: VIRTUAL_KEY, scancode: u32, extended: bool) -> VIRTUAL_KEY {
    match vk {
        VK_SHIFT if scancode == 0x36 => VK_RSHIFT,
        VK_SHIFT => VK_LSHIFT,
        VK_CONTROL if extended => VK_RCONTROL,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU if extended => VK_RMENU,
        VK_MENU => VK_LMENU,
        _ => vk,
    }
}

fn sym(vk: u32, scancode: u32, shift: bool, altgr: bool, hkl: HKL) -> Sym {
    let mut keys = [0u8; 256];
    if shift {
        keys[VK_SHIFT.0 as usize] = 0x80;
    }
    if altgr {
        keys[VK_CONTROL.0 as usize] = 0x80;
        keys[VK_MENU.0 as usize] = 0x80;
    }
    let mut out = [0u16; 8];
    // Flag 4: leave the kernel's dead key state alone.
    let n = unsafe { ToUnicodeEx(vk, scancode, &keys, &mut out, 4, Some(hkl)) };
    let text = &out[..(n.unsigned_abs() as usize).min(out.len())];
    match char::decode_utf16(text.iter().copied()).next() {
        Some(Ok(c)) if n < 0 => Sym::Dead(c),
        Some(Ok(c)) if !c.is_control() => Sym::Char(c),
        _ => Sym::None,
    }
}

pub fn keymap() -> ToCompositor {
    let hkl = unsafe { GetKeyboardLayout(0) };
    let printable = (0x02..=0x0D)
        .chain(0x10..=0x1B)
        .chain(0x1E..=0x29)
        .chain(0x2B..=0x35)
        .chain([0x56, 0x73, 0x7D]);
    let keys = printable
        .filter_map(|sc| {
            let vk = unsafe { MapVirtualKeyExW(sc, MAPVK_VSC_TO_VK, Some(hkl)) };
            let level = |shift, altgr| sym(vk, sc, shift, altgr, hkl);
            let levels = [level(false, false), level(true, false), level(false, true), level(true, true)];
            (vk != 0 && levels[0] != Sym::None).then_some(KeyEntry { code: evdev_code(sc, false)?, levels })
        })
        .collect();
    let (mut delay, mut speed) = (1u32, 31u32);
    unsafe {
        let no_flags = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
        let _ = SystemParametersInfoW(SPI_GETKEYBOARDDELAY, 0, Some((&raw mut delay).cast()), no_flags);
        let _ = SystemParametersInfoW(SPI_GETKEYBOARDSPEED, 0, Some((&raw mut speed).cast()), no_flags);
    }
    ToCompositor::Keymap {
        keys,
        repeat_delay: 250 * (delay as i32 + 1),
        repeat_rate: (2.5 + speed as f64 * 27.5 / 31.).round() as i32,
    }
}

/// Windows reports AltGr as a synthetic left Ctrl followed by right Alt.
/// xkb has its own AltGr, so that Ctrl must not be forwarded.
pub fn is_altgr_ctrl(vk: u32, extended: bool, time: i32) -> bool {
    if vk != VK_CONTROL.0 as u32 || extended {
        return false;
    }
    let mut next = MSG::default();
    let found = unsafe { PeekMessageW(&mut next, None, WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE) };
    found.as_bool()
        && next.time == time as u32
        && next.wParam.0 == VK_MENU.0 as usize
        && next.lParam.0 & (1 << 24) != 0
}
