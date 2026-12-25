//! Exchange of text and files with the Windows clipboard.
//!
//! What is copied on Windows is only announced here, and fetched when a client
//! pastes. What a client copies goes to Windows at once, so that it outlives
//! the client.

use crate::{paths::Distro, state::App};
use bridge_proto::{Contents, ToHost};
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

pub const TEXT_TYPES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];
pub const URI_LIST: &str = "text/uri-list";
/// What GNOME's file manager wants to see on a clipboard.
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const MAX_TEXT: usize = 32 << 20;
/// How long the other end of a pipe may stall.
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Clipboard {
    results: channel::Sender<(u32, Contents)>,
    /// Number of the latest copy, on either side. Older results are dropped.
    generation: u32,
    windows_has_text: bool,
    windows_has_files: bool,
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
            windows_has_text: false,
            windows_has_files: false,
            source: None,
            pastes: HashMap::new(),
            next_paste: 0,
        };
        (clipboard, rx)
    }
}

impl App {
    pub fn windows_clipboard_changed(&mut self, has_text: bool, has_files: bool) {
        self.clipboard.generation += 1;
        self.clipboard.windows_has_text = has_text;
        self.clipboard.windows_has_files = has_files;
        self.clipboard.source = None;
        self.offer_windows_contents();
    }

    fn offer_windows_contents(&mut self) {
        let mut types = Vec::new();
        if self.clipboard.windows_has_files {
            types.extend([URI_LIST, GNOME_FILES]);
        }
        if self.clipboard.windows_has_text {
            types.extend(TEXT_TYPES);
        }
        if types.is_empty() {
            clear_data_device_selection::<App>(&self.dh, &self.seat);
        } else {
            let types = types.into_iter().map(String::from).collect();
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
        self.clipboard.windows_has_text = false;
        self.clipboard.windows_has_files = false;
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
            self.clipboard.windows_has_text = contents.text.is_some();
            self.clipboard.windows_has_files = !contents.files.is_empty();
            self.host.send(ToHost::ClipboardWrite(contents));
        }
    }

    pub fn paste_from_windows(&mut self, mime: String, fd: OwnedFd, _: Seat<App>) {
        let id = self.clipboard.next_paste;
        self.clipboard.next_paste = id.wrapping_add(1);
        self.clipboard.pastes.insert(id, (mime, fd));
        self.host.send(ToHost::ClipboardRead { id });
    }

    pub fn windows_contents(&mut self, id: u32, contents: Contents) {
        if let Some((mime, fd)) = self.clipboard.pastes.remove(&id) {
            send(encode(contents, &mime, &self.distro), fd);
        }
    }
}

/// The formats of a client that we ask for.
pub struct Formats {
    text: Option<&'static str>,
    files: bool,
}

impl Formats {
    pub fn among(offered: &[String]) -> Self {
        let has = |t: &str| offered.iter().any(|o| o == t);
        Formats { text: TEXT_TYPES.into_iter().find(|t| has(t)), files: has(URI_LIST) }
    }

    /// `ask` makes the client write one format to a pipe.
    pub fn request(self, mut ask: impl FnMut(String, OwnedFd) -> Result<()>) -> Result<Pending> {
        let mut pipe = |mime: &str| {
            let (reader, writer) = std::io::pipe()?;
            ask(mime.into(), writer.into())?;
            Ok::<_, Error>(reader)
        };
        Ok(Pending {
            files: self.files.then(|| pipe(URI_LIST)).transpose()?,
            text: self.text.map(&mut pipe).transpose()?,
        })
    }
}

/// Contents that a client is about to write.
pub struct Pending {
    files: Option<PipeReader>,
    text: Option<PipeReader>,
}

impl Pending {
    /// In the order of the requests, as the client may write one after the other.
    pub fn read(self, distro: &Distro, timeout: Duration) -> Contents {
        let read = |pipe: Option<PipeReader>| match read_all(pipe?.into(), timeout) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(e) => {
                tracing::warn!("an application does not hand over its data: {e}");
                None
            }
        };
        let uris = read(self.files);
        let files = uris.as_ref().map(|u| distro.files_from_uris(u)).unwrap_or_default();
        // Links to web pages are in such lists too.
        let text = read(self.text).or(uris.filter(|u| files.is_empty() && !u.is_empty()));
        Contents { text, files }
    }
}

/// Contents from Windows, in one of the formats that we offer.
pub fn encode(contents: Contents, mime: &str, distro: &Distro) -> Vec<u8> {
    match mime {
        URI_LIST => distro.uris(&contents.files).iter().map(|u| format!("{u}\r\n")).collect::<String>(),
        // Always a copy. Files that were cut on Windows stay there.
        GNOME_FILES => format!("copy\n{}", distro.uris(&contents.files).join("\n")),
        _ => contents.text.unwrap_or_default(),
    }
    .into_bytes()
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

fn read_all(fd: OwnedFd, timeout: Duration) -> Result<Vec<u8>> {
    let (mut file, mut all, mut buf) = (File::from(fd), Vec::new(), vec![0; 1 << 16]);
    loop {
        wait(&file, libc::POLLIN, timeout)?;
        match file.read(&mut buf)? {
            0 => return Ok(all),
            n => all.extend(&buf[..n]),
        }
        if all.len() > MAX_TEXT {
            return Err(Error::other("text is too long"));
        }
    }
}

fn write_all(fd: OwnedFd, mut text: &[u8]) -> Result<()> {
    // Non-blocking, or a large write would block however little room there is.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut file = File::from(fd);
    while !text.is_empty() {
        wait(&file, libc::POLLOUT, TIMEOUT)?;
        match file.write(text) {
            Ok(n) => text = &text[n..],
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
        assert!(read_all(r.into(), TIMEOUT).unwrap() == expected);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn writing_to_a_closed_pipe_fails() {
        let (r, w) = std::io::pipe().unwrap();
        drop(r);
        assert!(write_all(w.into(), b"x").is_err());
    }
}
