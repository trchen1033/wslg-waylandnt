//! Clipboard formats, which drag and drop uses as well.

use crate::image;
use bridge_proto::{Contents, Kind};
use windows::core::{w, Error, Result};
use windows::Win32::{
    Foundation::{GlobalFree, HGLOBAL},
    System::{
        DataExchange::RegisterClipboardFormatW,
        Memory::*,
        Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::{DragQueryFileW, DROPFILES, HDROP},
};

/// Longer texts are not transferred.
const MAX_UNITS: usize = 16 << 20;
const MAX_BYTES: usize = 32 << 20;
/// Enough for the pixels of an 8K screen, twice.
const MAX_IMAGE: usize = 256 << 20;

/// What Windows calls it, best first.
pub fn formats(kind: Kind) -> Vec<u16> {
    match kind {
        Kind::Text => vec![CF_UNICODETEXT.0],
        Kind::Files => vec![CF_HDROP.0],
        Kind::Html => vec![unsafe { RegisterClipboardFormatW(w!("HTML Format")) } as u16],
        Kind::Rtf => vec![unsafe { RegisterClipboardFormatW(w!("Rich Text Format")) } as u16],
        // Windows derives the second one from other formats for bitmaps.
        Kind::Image => vec![unsafe { RegisterClipboardFormatW(w!("PNG")) } as u16, CF_DIB.0],
    }
}

/// Memory in the form in which Windows passes data between programs.
pub struct Global(HGLOBAL);

impl Global {
    pub fn new(bytes: &[u8]) -> Result<Self> {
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
    let mut add = |kind, i: usize, bytes: &[u8]| {
        all.push((formats(kind)[i], Global::new(bytes)?));
        Ok::<_, Error>(())
    };
    if !contents.files.is_empty() {
        // A header, and names that each end with a zero, with another one at the end.
        let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
        // SAFETY: a packed structure of numbers.
        let header = unsafe {
            std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
        };
        let mut names = contents.files.iter().flat_map(|f| f.encode_utf16().chain([0])).chain([0]);
        add(Kind::Files, 0, &[header, &bytes(&mut names)].concat())?;
    }
    // Programs may take the first format that they know, so the richest ones come first.
    for (kind, data) in [(Kind::Html, &contents.html), (Kind::Rtf, &contents.rtf)] {
        if let Some(data) = data {
            add(kind, 0, &[data, &[0][..]].concat())?;
        }
    }
    if let Some(text) = &contents.text {
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        add(Kind::Text, 0, &bytes(&mut text.encode_utf16().chain([0])))?;
    }
    if let Some(file) = &contents.image {
        // The rest is still of use without it.
        let dib = image::to_dib(file).inspect_err(|e| eprintln!("wlhost: cannot convert a picture: {e}"));
        if image::is_png(file) {
            add(Kind::Image, 0, file)?;
        }
        if let Ok(dib) = dib {
            add(Kind::Image, 1, &dib)?;
        }
    }
    Ok(all)
}

/// The image may still need `finish`, which takes a while.
/// # Safety
/// `get` must return memory with contents of the format that it is asked for.
pub unsafe fn decode(kinds: &[Kind], mut get: impl FnMut(u16) -> Option<HGLOBAL>) -> Contents {
    let mut contents = Contents::default();
    for kind in kinds {
        let found = formats(*kind).into_iter().enumerate().find_map(|(i, format)| Some((i, get(format)?)));
        let Some((i, memory)) = found else { continue };
        match kind {
            Kind::Files => contents.files = files(HDROP(memory.0)),
            Kind::Text => {
                contents.text = copy(memory, MAX_BYTES + 2).and_then(|bytes| {
                    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                    let len = units.iter().position(|u| *u == 0).unwrap_or(units.len());
                    (len <= MAX_UNITS).then(|| String::from_utf16_lossy(&units[..len]).replace("\r\n", "\n"))
                });
            }
            Kind::Html | Kind::Rtf => {
                let data = copy(memory, MAX_BYTES).map(|mut bytes| {
                    bytes.truncate(bytes.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1));
                    bytes
                });
                *(if *kind == Kind::Html { &mut contents.html } else { &mut contents.rtf }) = data;
            }
            Kind::Image => {
                contents.image = copy(memory, MAX_IMAGE).and_then(|b| if i == 0 { Some(b) } else { image::dib_to_bmp(&b) });
            }
        }
    }
    contents
}

/// Makes a PNG file of the image.
pub fn finish(mut contents: Contents) -> Contents {
    contents.image = contents.image.and_then(|file| match image::is_png(&file) {
        true => Some(file),
        false => image::to_png(&file).inspect_err(|e| eprintln!("wlhost: cannot convert a picture: {e}")).ok(),
    });
    contents
}

fn files(drop: HDROP) -> Vec<String> {
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    let name = |i| unsafe {
        let mut units = vec![0; DragQueryFileW(drop, i, None) as usize + 1];
        let len = DragQueryFileW(drop, i, Some(&mut units)) as usize;
        String::from_utf16_lossy(&units[..len])
    };
    (0..count).map(name).collect()
}

/// None if it is larger than `max`, or cannot be read.
unsafe fn copy(memory: HGLOBAL, max: usize) -> Option<Vec<u8>> {
    let ptr = GlobalLock(memory) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let len = GlobalSize(memory);
    let bytes = (len <= max).then(|| std::slice::from_raw_parts(ptr, len).to_vec());
    let _ = GlobalUnlock(memory);
    bytes
}
