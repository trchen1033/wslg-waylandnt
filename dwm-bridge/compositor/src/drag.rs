//! Drag and drop. Smithay deals with the Wayland side, and Windows with the
//! pointer, as it does with the rest of the desktop.
//!
//! A drag that a client starts is handed to Windows, even if it ends in another
//! Linux window. We then hear of it only what happens above our windows, and
//! treat that like any other pointer motion. A drag from a Windows application
//! becomes one that is started by the compositor. Files are always copied: if we
//! got a move wrong, they could be lost.

use crate::{
    clipboard::{encode, send, types, Formats},
    scene,
    state::App,
};
use bridge_proto::{Contents, Kind, ToHost, WinId};
use smithay::{
    input::{pointer::GrabStartData, Seat},
    reexports::{
        calloop::channel,
        wayland_server::protocol::{
            wl_data_device_manager::DndAction, wl_data_source::WlDataSource, wl_surface::WlSurface,
        },
    },
    utils::SERIAL_COUNTER,
    wayland::{
        compositor::{with_states, SurfaceAttributes},
        selection::data_device::{
            start_dnd, with_source_metadata, ClientDndGrabHandler, ServerDndGrabHandler, SourceMetadata,
        },
    },
};
use std::{
    os::fd::{AsFd, OwnedFd},
    time::Duration,
};

/// Windows needs the data before the drag can begin. An application that takes
/// longer than this can only drag to other Linux applications.
const TIMEOUT: Duration = Duration::from_millis(500);
const BTN_LEFT: u32 = 0x110;

pub struct Drag {
    results: channel::Sender<(u32, Contents)>,
    /// Number of the latest drag of a client.
    generation: u32,
    /// The client's drag has not ended yet.
    pub active: bool,
    /// The picture that follows the pointer, and its position relative to it.
    icon: Option<(WlSurface, (i32, i32))>,
    /// What was last dragged in from Windows. Clients fetch it after the drop.
    from_windows: Contents,
    /// Answers of the client under the pointer.
    accepted: bool,
    action: bool,
}

impl Drag {
    /// The data of clients arrives on the channel, for `drag_ready`.
    pub fn new() -> (Self, channel::Channel<(u32, Contents)>) {
        let (results, rx) = channel::channel();
        let drag = Drag {
            results,
            generation: 0,
            active: false,
            icon: None,
            from_windows: Contents::default(),
            accepted: true,
            action: false,
        };
        (drag, rx)
    }
}

impl App {
    /// The data of a client's drag is here, so Windows can take over.
    pub fn drag_ready(&mut self, generation: u32, contents: Contents) {
        if !self.drag.active || generation != self.drag.generation {
            return; // The button was released in the meantime.
        }
        let image = self.drag.icon.as_ref().and_then(|(icon, offset)| {
            let (size, scale, pixels) = scene::image(icon)?;
            let at = |v: i32| (-v as f64 * scale) as i32;
            Some(((size, (at(offset.0), at(offset.1))), pixels))
        });
        let (image, pixels) = image.unzip();
        self.host.send_with(ToHost::StartDrag { contents, image }, pixels.unwrap_or_default());
    }

    /// Clients place the icon by moving its buffer.
    pub fn drag_icon_committed(&mut self, surface: &WlSurface) {
        let Some((_, offset)) = self.drag.icon.as_mut().filter(|(icon, _)| icon == surface) else { return };
        let delta = with_states(surface, |states| {
            states.cached_state.get::<SurfaceAttributes>().current().buffer_delta.take()
        });
        if let Some(d) = delta {
            *offset = (offset.0 + d.x, offset.1 + d.y);
        }
    }

    pub fn windows_drag_enter(&mut self, win: WinId, at: (f64, f64), contents: Contents) {
        let mut kinds = contents.kinds();
        if self.distro.uris(&contents.files).is_empty() {
            kinds.retain(|k| *k != Kind::Files);
        }
        let mime_types: Vec<_> = kinds.into_iter().flat_map(types).map(|t| t.to_string()).collect();
        self.drag.from_windows = contents;
        (self.drag.accepted, self.drag.action) = (true, false);
        if mime_types.is_empty() {
            return self.send_drag_feedback();
        }
        let source = SourceMetadata {
            mime_types,
            dnd_action: DndAction::Copy,
        };
        let start = GrabStartData { focus: None, button: BTN_LEFT, location: at.into() };
        let serial = SERIAL_COUNTER.next_serial();
        let (dh, seat) = (self.dh.clone(), self.seat.clone());
        start_dnd(&dh, &seat, self, serial, Some(start), None, source);
        self.pointer_motion(win, at);
    }

    /// The client under the pointer and the source have agreed on an action, or
    /// found that there is none.
    pub fn drag_action(&mut self, action: DndAction) {
        self.drag.action = !action.is_empty();
        self.send_drag_feedback();
    }

    fn send_drag_feedback(&self) {
        self.host.send(ToHost::DropFeedback { accepted: self.drag.accepted && self.drag.action });
    }
}

// Smithay holds locks on the seat and the pointer during these calls.

impl ClientDndGrabHandler for App {
    fn started(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>, _: Seat<Self>) {
        if self.touch.in_use() {
            return; // Windows can only continue what began with the mouse.
        }
        self.drag.generation += 1;
        self.drag.active = true;
        self.drag.accepted = true;
        self.drag.icon = icon.map(|i| (i, (0, 0)));
        // Without a source, or with one that cannot be copied, only Linux
        // applications may do something with it.
        let formats = source.as_ref().and_then(|s| {
            with_source_metadata(s, |m| m.dnd_action.contains(DndAction::Copy).then(|| Formats::among(&m.mime_types)))
                .ok()
                .flatten()
        });
        let pending = source.zip(formats).and_then(|(s, f)| {
            let ask = |mime, fd: OwnedFd| {
                s.send(mime, fd.as_fd());
                Ok(())
            };
            f.request(ask).inspect_err(|e| tracing::warn!("cannot read what is dragged: {e}")).ok()
        });
        let (generation, results, distro) =
            (self.drag.generation, self.drag.results.clone(), self.distro.clone());
        std::thread::spawn(move || {
            let contents = pending.map(|p| p.read(&distro, TIMEOUT)).unwrap_or_default();
            let _ = results.send((generation, contents));
        });
    }

    fn dropped(&mut self, _: Option<WlSurface>, _: bool, _: Seat<Self>) {
        self.drag.active = false;
        self.drag.icon = None;
    }
}

impl ServerDndGrabHandler for App {
    fn accept(&mut self, mime_type: Option<String>, _: Seat<Self>) {
        self.drag.accepted = mime_type.is_some();
        self.send_drag_feedback();
    }

    fn send(&mut self, mime_type: String, fd: OwnedFd, _: Seat<Self>) {
        send(encode(self.drag.from_windows.clone(), &mime_type, &self.distro), fd);
    }
}
