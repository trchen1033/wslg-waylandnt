//! Text on the Windows clipboard, with Linux line endings on our side.

use std::time::Duration;
use windows::core::Result;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT};

/// Longer texts are not transferred.
const MAX_UNITS: usize = 16 << 20;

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
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32) }.is_ok()
}

#[allow(dead_code)] // Not used by wltest.
pub fn read(owner: HWND) -> Result<String> {
    Ok(read_raw(owner)?.replace("\r\n", "\n"))
}

pub fn read_raw(owner: HWND) -> Result<String> {
    let _open = Open::new(owner)?;
    unsafe {
        let memory = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0 as u32)?.0);
        let ptr = GlobalLock(memory) as *const u16;
        if ptr.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let units = std::slice::from_raw_parts(ptr, GlobalSize(memory) / 2);
        let len = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        let text = if len <= MAX_UNITS { String::from_utf16_lossy(&units[..len]) } else { String::new() };
        let _ = GlobalUnlock(memory);
        Ok(text)
    }
}

pub fn write(owner: HWND, text: &str) -> Result<()> {
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let _open = Open::new(owner)?;
    unsafe {
        EmptyClipboard()?;
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let ptr = GlobalLock(memory) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
        let _ = GlobalUnlock(memory);
        // On success the memory belongs to Windows.
        if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(e);
        }
        Ok(())
    }
}
