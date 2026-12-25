//! Clipboard formats, which drag and drop uses as well.

use bridge_proto::Contents;
use windows::core::{Error, Result};
use windows::Win32::{
    Foundation::{GlobalFree, HGLOBAL},
    System::{
        Memory::*,
        Ole::{CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::{DragQueryFileW, DROPFILES, HDROP},
};

pub const TEXT: u16 = CF_UNICODETEXT.0;
pub const FILES: u16 = CF_HDROP.0;

/// Longer texts are not transferred.
const MAX_UNITS: usize = 16 << 20;

/// Memory in the form in which Windows passes data between programs.
pub struct Global(HGLOBAL);

impl Global {
    fn new(bytes: &[u8]) -> Result<Self> {
        unsafe {
            let memory = Global(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let ptr = GlobalLock(memory.0) as *mut u8;
            if ptr.is_null() {
                return Err(Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = GlobalUnlock(memory.0);
            Ok(memory)
        }
    }

    pub fn handle(&self) -> HGLOBAL {
        self.0
    }

    /// To be called when Windows has taken ownership.
    pub fn given_away(self) {
        std::mem::forget(self);
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(Some(self.0)) };
    }
}

/// What to give to Windows, with the number of each format.
pub fn encode(contents: &Contents) -> Result<Vec<(u16, Global)>> {
    let mut all = Vec::new();
    let bytes = |units: &mut dyn Iterator<Item = u16>| units.flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    if !contents.files.is_empty() {
        // A header, and names that each end with a zero, with another one at the end.
        let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
        // SAFETY: a packed structure of numbers.
        let header = unsafe {
            std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
        };
        let mut names = contents.files.iter().flat_map(|f| f.encode_utf16().chain([0])).chain([0]);
        all.push((FILES, Global::new(&[header, &bytes(&mut names)].concat())?));
    }
    if let Some(text) = &contents.text {
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        all.push((TEXT, Global::new(&bytes(&mut text.encode_utf16().chain([0])))?));
    }
    Ok(all)
}

/// # Safety
/// `get` must return memory with contents of the format that it is asked for.
pub unsafe fn decode(mut get: impl FnMut(u16) -> Option<HGLOBAL>) -> Contents {
    let files = get(FILES).map(|memory| {
        let drop = HDROP(memory.0);
        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
        let name = |i| unsafe {
            let mut units = vec![0; DragQueryFileW(drop, i, None) as usize + 1];
            let len = DragQueryFileW(drop, i, Some(&mut units)) as usize;
            String::from_utf16_lossy(&units[..len])
        };
        (0..count).map(name).collect()
    });
    let text = get(TEXT).and_then(|memory| unsafe {
        let ptr = GlobalLock(memory) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(ptr, GlobalSize(memory) / 2);
        let len = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        let text = (len <= MAX_UNITS).then(|| String::from_utf16_lossy(&units[..len]).replace("\r\n", "\n"));
        let _ = GlobalUnlock(memory);
        text
    });
    Contents { text, files: files.unwrap_or_default() }
}
