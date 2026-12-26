//! Exchange of data with the Windows clipboard.
//!
//! What is copied on Windows is only announced here, and fetched when a client
//! pastes. What a client copies goes to Windows at once, so that it outlives
//! the client.

use crate::{html, paths::Distro, state::App};
use bridge_proto::{Contents, Kind, ToHost};
use smithay::{
    input::Seat,
    reexports::{calloop::channel, wayland_server::Client},
    wayland::selection::{
        data_device::{
            clear_data_device_selection, request_data_device_client_selection, set_data_device_selection,
        },
        SelectionSource,
    },
};
use std::{
    collections::HashMap,
    fs::File,
    io::{Error, ErrorKind, PipeReader, Read, Result, Write},
    os::fd::{AsRawFd, OwnedFd},
    time::Duration,
};

const URI_LIST: &str = "text/uri-list";
/// What GNOME's file manager wants to see on a clipboard.
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const MAX_TEXT: usize = 32 << 20;
const MAX_IMAGE: usize = 128 << 20;

/// What Linux applications call it, best first.
pub fn types(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Text => &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"],
        Kind::Files => &[URI_LIST, GNOME_FILES],
        Kind::Html => &["text/html"],
        Kind::Rtf => &["text/rtf", "application/rtf", "text/richtext"],
        Kind::Image => &["image/png"],
    }
}

/// Windows can read these too.
const OTHER_IMAGES: [&str; 3] = ["image/bmp", "image/tiff", "image/jpeg"];
/// How long the other end of a pipe may stall.
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Clipboard {
    results: channel::Sender<(u32, Contents)>,
    /// Number of the latest copy, on either side. Older results are dropped.
    generation: u32,
    /// What Windows has.
    windows: Vec<Kind>,
    /// The client whose selection is current.
    source: Option<Client>,
    /// Pastes waiting for Windows, with the format they want.
    pastes: HashMap<u32, (String, OwnedFd)>,
    next_paste: u32,
}

impl Clipboard {
    /// Contents read from clients arrive on the channel, for `contents_copied`.
    pub fn new() -> (Self, channel::Channel<(u32, Contents)>) {
        let (results, rx) = channel::channel();
        let clipboard = Clipboard {
            results,
            generation: 0,
            windows: Vec::new(),
            source: None,
            pastes: HashMap::new(),
            next_paste: 0,
        };
        (clipboard, rx)
    }
}

impl App {
    pub fn windows_clipboard_changed(&mut self, kinds: Vec<Kind>) {
        self.clipboard.generation += 1;
        self.clipboard.windows = kinds;
        self.clipboard.source = None;
        self.offer_windows_contents();
    }

    fn offer_windows_contents(&mut self) {
        let types: Vec<_> =
            self.clipboard.windows.iter().flat_map(|k| types(*k)).map(|t| t.to_string()).collect();
        if types.is_empty() {
            clear_data_device_selection::<App>(&self.dh, &self.seat);
        } else {
            set_data_device_selection::<App>(&self.dh, &self.seat, types, ());
        }
    }

    /// A client's selection ends with the client. Windows still has the contents.
    pub fn replace_dead_selection(&mut self) {
        let dead = |c: &Client| self.dh.backend_handle().get_client_data(c.id()).is_err();
        if self.clipboard.source.as_ref().is_some_and(dead) {
            self.clipboard.source = None;
            self.offer_windows_contents();
        }
    }

    pub fn client_copied(&mut self, source: Option<SelectionSource>, client: Option<Client>) {
        self.clipboard.generation += 1;
        self.clipboard.source = client;
        let Some(source) = source else { return };
        let formats = Formats::among(&source.mime_types());
        self.clipboard.windows.clear();
        tracing::debug!(?formats, "copied");
        let generation = self.clipboard.generation;
        // The selection only takes effect after this handler returns.
        self.loop_handle.insert_idle(move |app| {
            if let Err(e) = app.fetch(generation, formats) {
                tracing::warn!("cannot read the selection: {e}");
            }
        });
    }

    fn fetch(&mut self, generation: u32, formats: Formats) -> Result<()> {
        let pending = formats.request(|mime, fd| {
            request_data_device_client_selection::<App>(&self.seat, mime, fd).map_err(Error::other)
        })?;
        let (results, distro) = (self.clipboard.results.clone(), self.distro.clone());
        std::thread::spawn(move || {
            let contents = pending.read(&distro, TIMEOUT);
            if !contents.is_empty() {
                let _ = results.send((generation, contents));
            }
        });
        Ok(())
    }

    pub fn contents_copied(&mut self, generation: u32, contents: Contents) {
        if generation == self.clipboard.generation {
            self.clipboard.windows = contents.kinds();
            self.host.send(ToHost::ClipboardWrite(contents));
        }
    }

    pub fn paste_from_windows(&mut self, mime: String, fd: OwnedFd, _: Seat<App>) {
        let Some(kind) = kind_of(&mime) else { return };
        let id = self.clipboard.next_paste;
        self.clipboard.next_paste = id.wrapping_add(1);
        self.clipboard.pastes.insert(id, (mime, fd));
        self.host.send(ToHost::ClipboardRead { id, kind });
    }

    pub fn windows_contents(&mut self, id: u32, contents: Contents) {
        if let Some((mime, fd)) = self.clipboard.pastes.remove(&id) {
            send(encode(contents, &mime, &self.distro), fd);
        }
    }
}

fn kind_of(mime: &str) -> Option<Kind> {
    Kind::ALL.into_iter().find(|k| types(*k).contains(&mime))
}

/// The formats of a client that we ask for.
#[derive(Debug)]
pub struct Formats(Vec<(Kind, String)>);

impl Formats {
    pub fn among(offered: &[String]) -> Self {
        let best = |kind| {
            let others = if kind == Kind::Image { &OTHER_IMAGES[..] } else { &[] };
            // Files are only read in one of the formats.
            let known = if kind == Kind::Files { &[URI_LIST][..] } else { types(kind) };
            let mime = known.iter().chain(others).find(|t| offered.iter().any(|o| o == *t))?;
            Some((kind, mime.to_string()))
        };
        Formats(Kind::ALL.into_iter().filter_map(best).collect())
    }

    /// `ask` makes the client write one format to a pipe.
    pub fn request(self, mut ask: impl FnMut(String, OwnedFd) -> Result<()>) -> Result<Pending> {
        let pipe = |(kind, mime)| {
            let (reader, writer) = std::io::pipe()?;
            ask(mime, writer.into())?;
            Ok((kind, reader))
        };
        self.0.into_iter().map(pipe).collect::<Result<_>>().map(Pending)
    }
}

/// Contents that a client is about to write.
pub struct Pending(Vec<(Kind, PipeReader)>);

impl Pending {
    /// In the order of the requests, as the client may write one after the other.
    pub fn read(self, distro: &Distro, timeout: Duration) -> Contents {
        let mut contents = Contents::default();
        let mut uris = None;
        for (kind, pipe) in self.0 {
            let max = if kind == Kind::Image { MAX_IMAGE } else { MAX_TEXT };
            let bytes = match read_all(pipe.into(), timeout, max) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::warn!("an application does not hand over its data ({kind:?}): {e}");
                    continue;
                }
            };
            let text = || String::from_utf8_lossy(&bytes).into_owned();
            match kind {
                Kind::Text => contents.text = Some(text()),
                Kind::Files => uris = Some(text()),
                // Some offer what they do not have.
                _ if bytes.is_empty() => {}
                Kind::Html => contents.html = Some(html::to_windows(&bytes)),
                Kind::Rtf => contents.rtf = Some(bytes),
                Kind::Image => contents.image = Some(bytes),
            }
        }
        contents.files = uris.as_ref().map(|u| distro.files_from_uris(u)).unwrap_or_default();
        // Links to web pages are in such lists too.
        let links = uris.filter(|u| contents.files.is_empty() && !u.is_empty());
        contents.text = contents.text.or(links);
        contents
    }
}

/// Contents from Windows, in one of the formats that we offer.
pub fn encode(contents: Contents, mime: &str, distro: &Distro) -> Vec<u8> {
    match kind_of(mime) {
        // Always a copy. Files that were cut on Windows stay there.
        Some(Kind::Files) if mime == GNOME_FILES => {
            format!("copy\n{}", distro.uris(&contents.files).join("\n")).into_bytes()
        }
        Some(Kind::Files) => distro.uris(&contents.files).iter().flat_map(|u| format!("{u}\r\n").into_bytes()).collect(),
        Some(Kind::Html) => contents.html.map(|h| html::from_windows(&h)).unwrap_or_default(),
        Some(Kind::Rtf) => contents.rtf.unwrap_or_default(),
        Some(Kind::Image) => contents.image.unwrap_or_default(),
        _ => contents.text.unwrap_or_default().into_bytes(),
    }
}

/// Writes to a client in the background.
pub fn send(bytes: Vec<u8>, fd: OwnedFd) {
    std::thread::spawn(move || {
        if let Err(e) = write_all(fd, &bytes) {
            tracing::debug!("paste not completed: {e}");
        }
    });
}

fn wait(fd: &impl AsRawFd, events: i16, timeout: Duration) -> Result<()> {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
    match unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) } {
        0 => Err(ErrorKind::TimedOut.into()),
        n if n < 0 => Err(Error::last_os_error()),
        _ => Ok(()),
    }
}

fn read_all(fd: OwnedFd, timeout: Duration, max: usize) -> Result<Vec<u8>> {
    let (mut file, mut all, mut buf) = (File::from(fd), Vec::new(), vec![0; 1 << 16]);
    loop {
        wait(&file, libc::POLLIN, timeout)?;
        match file.read(&mut buf)? {
            0 => return Ok(all),
            n => all.extend(&buf[..n]),
        }
        if all.len() > max {
            return Err(Error::other("too long"));
        }
    }
}

fn write_all(fd: OwnedFd, mut bytes: &[u8]) -> Result<()> {
    // Non-blocking, or a large write would block however little room there is.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut file = File::from(fd);
    while !bytes.is_empty() {
        wait(&file, libc::POLLOUT, TIMEOUT)?;
        match file.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_text_passes_through_a_pipe() {
        let (r, w) = std::io::pipe().unwrap();
        let text = vec![b'x'; 1 << 20];
        let expected = text.clone();
        let writer = std::thread::spawn(move || write_all(w.into(), &text));
        assert!(read_all(r.into(), TIMEOUT, MAX_TEXT).unwrap() == expected);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn writing_to_a_closed_pipe_fails() {
        let (r, w) = std::io::pipe().unwrap();
        drop(r);
        assert!(write_all(w.into(), b"x").is_err());
    }
}
