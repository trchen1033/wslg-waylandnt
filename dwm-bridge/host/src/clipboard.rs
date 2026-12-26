//! The Windows clipboard.

use crate::data;
use bridge_proto::{Contents, Kind};
use std::time::Duration;
use windows::core::Result;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;

struct Open;
impl Open {
    /// Another application may hold the clipboard for a moment.
    fn new(owner: HWND) -> Result<Self> {
        let mut result = Ok(());
        for _ in 0..10 {
            result = unsafe { OpenClipboard(Some(owner)) };
            if result.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        result.map(|_| Open)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

#[allow(dead_code)] // Not used by wltest.
pub fn kinds() -> Vec<Kind> {
    let has = |format: u16| unsafe { IsClipboardFormatAvailable(format as u32) }.is_ok();
    Kind::ALL.into_iter().filter(|k| data::formats(*k).into_iter().any(has)).collect()
}

/// See `data::finish`.
pub fn read(owner: HWND, kind: Kind) -> Result<Contents> {
    let _open = Open::new(owner)?;
    // SAFETY: the memory stays valid while the clipboard is open.
    Ok(unsafe { data::decode(&[kind], |format| Some(HGLOBAL(GetClipboardData(format as u32).ok()?.0))) })
}

pub fn write(owner: HWND, contents: &Contents) -> Result<()> {
    let all = data::encode(contents)?;
    let _open = Open::new(owner)?;
    unsafe {
        EmptyClipboard()?;
        for (format, memory) in all {
            SetClipboardData(format as u32, Some(HANDLE(memory.handle().0)))?;
            memory.given_away();
        }
    }
    Ok(())
}
