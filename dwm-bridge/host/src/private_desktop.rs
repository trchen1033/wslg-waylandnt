//! Lets tests run in a window station of their own. Clipboards belong to window
//! stations, so the user's clipboard is out of reach from there.

use windows::core::{w, Result, PCWSTR};
use windows::Win32::System::StationsAndDesktops::*;

/// Must run before the process creates any window. Every process of a logon
/// session that calls this ends up in the same place.
pub fn enter() -> Result<()> {
    const ALL_ACCESS: u32 = 0x000F_037F;
    const DESKTOP_ALL_ACCESS: u32 = 0x000F_01FF;
    unsafe {
        let station = CreateWindowStationW(PCWSTR::null(), 0, ALL_ACCESS, None)?;
        SetProcessWindowStation(station)?;
        let desktop =
            CreateDesktopW(w!("dwm-bridge-test"), None, None, DESKTOP_CONTROL_FLAGS(0), DESKTOP_ALL_ACCESS, None)?;
        SetThreadDesktop(desktop)
    }
}
