//! Conversion of pictures, by the Windows Imaging Component.

use windows::core::{Result, GUID};
use windows::Win32::{
    Foundation::{E_FAIL, E_INVALIDARG},
    Graphics::Imaging::*,
    System::Com::{
        CoCreateInstance, StructuredStorage::CreateStreamOnHGlobal, CLSCTX_INPROC_SERVER, STREAM_SEEK_END,
        STREAM_SEEK_SET,
    },
    UI::Shell::SHCreateMemStream,
};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Pixels of a larger one would not fit into what one can allocate for them.
const MAX_PIXELS: usize = 1 << 28;

pub fn is_png(file: &[u8]) -> bool {
    file.starts_with(PNG_SIGNATURE)
}

fn factory() -> Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

fn open(factory: &IWICImagingFactory, file: &[u8], format: &GUID) -> Result<IWICBitmapSource> {
    unsafe {
        let stream = SHCreateMemStream(Some(file)).ok_or(E_FAIL)?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        WICConvertBitmapSource(format, &decoder.GetFrame(0)?)
    }
}

/// Without transparency, which screenshots and the like would only have by mistake.
pub fn to_png(file: &[u8]) -> Result<Vec<u8>> {
    let factory = factory()?;
    encode(&factory, &open(&factory, file, &GUID_WICPixelFormat24bppBGR)?)
}

/// From a square in premultiplied BGRA.
#[allow(dead_code)] // Not used by wltest.
pub fn pixels_to_png(size: u32, pixels: &[u8]) -> Result<Vec<u8>> {
    let factory = factory()?;
    unsafe {
        let bitmap = factory.CreateBitmapFromMemory(size, size, &GUID_WICPixelFormat32bppPBGRA, size * 4, pixels)?;
        encode(&factory, &WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &bitmap)?)
    }
}

fn encode(factory: &IWICImagingFactory, source: &IWICBitmapSource) -> Result<Vec<u8>> {
    unsafe {
        let stream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or(E_FAIL)?;
        frame.Initialize(None)?;
        frame.WriteSource(source, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
        let mut size = 0;
        stream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut png = vec![0u8; size as usize];
        stream.Read(png.as_mut_ptr().cast(), size as u32, None).ok()?;
        Ok(png)
    }
}

/// What goes on the clipboard for programs that do not know PNG. Few of them know
/// transparency either, so the background becomes white.
pub fn to_dib(file: &[u8]) -> Result<Vec<u8>> {
    let source = open(&factory()?, file, &GUID_WICPixelFormat32bppPBGRA)?;
    let (mut w, mut h) = (0, 0);
    unsafe { source.GetSize(&mut w, &mut h)? };
    let (row, rows) = (w as usize * 4, h as usize);
    if row == 0 || rows == 0 || row / 4 * rows > MAX_PIXELS {
        return Err(E_INVALIDARG.into());
    }
    let mut pixels = vec![0; row * rows];
    // Not all at once, since the size is a 32 bit number.
    for (y, line) in pixels.chunks_exact_mut(row).enumerate() {
        let rect = WICRect { X: 0, Y: y as i32, Width: w as i32, Height: 1 };
        unsafe { source.CopyPixels(&rect, row as u32, line)? };
    }
    for p in pixels.chunks_exact_mut(4) {
        let white = 255 - p[3];
        p[..3].iter_mut().for_each(|c| *c = c.saturating_add(white));
        p[3] = 255;
    }
    let mut dib = Vec::with_capacity(40 + pixels.len());
    dib.extend([40, w, h].iter().flat_map(|v| v.to_le_bytes()));
    dib.extend([1u16, 32].iter().flat_map(|v| v.to_le_bytes()));
    dib.extend([0, pixels.len() as u32, 0, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()));
    // From the bottom up. Not everything can read the other way round.
    pixels.chunks_exact(row).rev().for_each(|line| dib.extend(line));
    Ok(dib)
}

/// Adds the header that makes a file of it.
pub fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    let long = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().unwrap()));
    let (header, bits, compression, colors) = (long(0)?, long(12)? >> 16, long(16)?, long(32)?);
    const BITFIELDS: u32 = 3;
    let masks = if header == 40 && compression == BITFIELDS { 12 } else { 0 };
    let colors = if colors == 0 && bits <= 8 { 1 << bits } else { colors.min(256) };
    let start = 14 + header.checked_add(masks + colors * 4)?;
    let mut file = b"BM".to_vec();
    file.extend([14 + dib.len() as u32, 0, start].iter().flat_map(|v| v.to_le_bytes()));
    file.extend(dib);
    Some(file)
}
