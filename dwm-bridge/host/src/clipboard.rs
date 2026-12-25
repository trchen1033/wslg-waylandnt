//! Text and files on the Windows clipboard.

use crate::data;
use bridge_proto::Contents;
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
pub fn has_text() -> bool {
    unsafe { IsClipboardFormatAvailable(data::TEXT as u32) }.is_ok()
}

#[allow(dead_code)] // Not used by wltest.
pub fn has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(data::FILES as u32) }.is_ok()
}

pub fn read(owner: HWND) -> Result<Contents> {
    let _open = Open::new(owner)?;
    // SAFETY: the memory stays valid while the clipboard is open.
    Ok(unsafe { data::decode(|format| Some(HGLOBAL(GetClipboardData(format as u32).ok()?.0))) })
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
