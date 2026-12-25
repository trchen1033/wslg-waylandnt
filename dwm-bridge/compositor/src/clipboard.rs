//! Text exchange with the Windows clipboard.
//!
//! Text copied on Windows is only announced here, and fetched when a client
//! pastes. Text copied by a client goes to Windows at once, so that it outlives
//! the client.

use crate::state::App;
use bridge_proto::ToHost;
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
    io::{Error, ErrorKind, Read, Result, Write},
    os::fd::{AsRawFd, OwnedFd},
    time::Duration,
};

const TEXT_TYPES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];
const MAX_TEXT: usize = 32 << 20;
/// How long the other end of a pipe may stall.
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Clipboard {
    results: channel::Sender<(u32, String)>,
    /// Number of the latest copy, on either side. Older results are dropped.
    generation: u32,
    windows_has_text: bool,
    /// The client whose selection is current.
    source: Option<Client>,
    /// Pastes waiting for Windows.
    pastes: HashMap<u32, OwnedFd>,
    next_paste: u32,
}

impl Clipboard {
    /// Texts read from clients arrive on the channel, for `text_copied`.
    pub fn new() -> (Self, channel::Channel<(u32, String)>) {
        let (results, rx) = channel::channel();
        let clipboard = Clipboard {
            results,
            generation: 0,
            windows_has_text: false,
            source: None,
            pastes: HashMap::new(),
            next_paste: 0,
        };
        (clipboard, rx)
    }
}

impl App {
    pub fn windows_clipboard_changed(&mut self, has_text: bool) {
        self.clipboard.generation += 1;
        self.clipboard.windows_has_text = has_text;
        self.clipboard.source = None;
        self.offer_windows_text();
    }

    fn offer_windows_text(&mut self) {
        if self.clipboard.windows_has_text {
            let types = TEXT_TYPES.map(String::from).to_vec();
            set_data_device_selection::<App>(&self.dh, &self.seat, types, ());
        } else {
            clear_data_device_selection::<App>(&self.dh, &self.seat);
        }
    }

    /// A client's selection ends with the client. Windows still has the text.
    pub fn replace_dead_selection(&mut self) {
        let dead = |c: &Client| self.dh.backend_handle().get_client_data(c.id()).is_err();
        if self.clipboard.source.as_ref().is_some_and(dead) {
            self.clipboard.source = None;
            self.offer_windows_text();
        }
    }

    pub fn client_copied(&mut self, source: Option<SelectionSource>, client: Option<Client>) {
        self.clipboard.generation += 1;
        self.clipboard.source = client;
        let Some(source) = source else { return };
        let offered = source.mime_types();
        let Some(mime) = TEXT_TYPES.iter().find(|t| offered.iter().any(|o| o == *t)) else {
            self.clipboard.windows_has_text = false;
            return;
        };
        let generation = self.clipboard.generation;
        // The selection only takes effect after this handler returns.
        self.loop_handle.insert_idle(move |app| {
            if let Err(e) = app.fetch(generation, mime) {
                tracing::warn!("cannot read the selection: {e}");
            }
        });
    }

    fn fetch(&mut self, generation: u32, mime: &str) -> Result<()> {
        let (reader, writer) = std::io::pipe()?;
        request_data_device_client_selection::<App>(&self.seat, mime.into(), writer.into())
            .map_err(Error::other)?;
        let results = self.clipboard.results.clone();
        std::thread::spawn(move || match read_all(OwnedFd::from(reader)) {
            Ok(bytes) => {
                let _ = results.send((generation, String::from_utf8_lossy(&bytes).into_owned()));
            }
            Err(e) => tracing::warn!("cannot read the selection: {e}"),
        });
        Ok(())
    }

    pub fn text_copied(&mut self, generation: u32, text: String) {
        if generation == self.clipboard.generation {
            self.clipboard.windows_has_text = true;
            self.host.send_with(ToHost::ClipboardWrite, text.into_bytes());
        }
    }

    pub fn paste_from_windows(&mut self, fd: OwnedFd, _: Seat<App>) {
        let id = self.clipboard.next_paste;
        self.clipboard.next_paste = id.wrapping_add(1);
        self.clipboard.pastes.insert(id, fd);
        self.host.send(ToHost::ClipboardRead { id });
    }

    pub fn windows_text(&mut self, id: u32, text: String) {
        if let Some(fd) = self.clipboard.pastes.remove(&id) {
            std::thread::spawn(move || {
                if let Err(e) = write_all(fd, text.as_bytes()) {
                    tracing::debug!("paste not completed: {e}");
                }
            });
        }
    }
}

fn wait(fd: &impl AsRawFd, events: i16) -> Result<()> {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
    match unsafe { libc::poll(&mut poll, 1, TIMEOUT.as_millis() as i32) } {
        0 => Err(ErrorKind::TimedOut.into()),
        n if n < 0 => Err(Error::last_os_error()),
        _ => Ok(()),
    }
}

fn read_all(fd: OwnedFd) -> Result<Vec<u8>> {
    let (mut file, mut all, mut buf) = (File::from(fd), Vec::new(), vec![0; 1 << 16]);
    loop {
        wait(&file, libc::POLLIN)?;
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
        wait(&file, libc::POLLOUT)?;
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
        assert!(read_all(r.into()).unwrap() == expected);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn writing_to_a_closed_pipe_fails() {
        let (r, w) = std::io::pipe().unwrap();
        drop(r);
        assert!(write_all(w.into(), b"x").is_err());
    }
}
