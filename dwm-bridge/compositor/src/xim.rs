//! An XIM server: how traditional X11 applications (Xlib, GTK 3, Java, Wine)
//! talk to an input method. They tell us where their text cursor is, and take
//! the finished text. Composition happens on Windows, so no key ever comes here.
//! Since it is a connection to Xwayland anyway, it also listens for the bell.
//!
//! Runs in its own thread. The compositor must not wait for Xwayland, which may
//! itself be waiting for the compositor.

use smithay::reexports::calloop::channel;
use std::{
    io::{pipe, PipeReader, PipeWriter, Read, Write},
    os::fd::AsRawFd,
    sync::mpsc,
};
use x11rb::{
    connection::Connection,
    protocol::{
        xkb::{self, ConnectionExt as _},
        xproto::*,
        Event,
    },
    rust_connection::RustConnection,
};
use xim::{
    x11rb::X11rbServer, InputStyle, Server, ServerError, ServerHandler, UserInputContext,
    XimConnections,
};

/// Clients find the server by XMODIFIERS=@im=NAME.
pub const NAME: &str = "dwm-bridge";

/// Where the focused input context has its text cursor: X11 pixels, relative to
/// the toplevel window, on the baseline. None if there is no such context.
pub type Spot = Option<(i32, i32)>;

pub enum FromX11 {
    Spot(Spot),
    Bell,
}

/// Sends text to the focused input context.
pub struct Xim {
    texts: mpsc::Sender<String>,
    wake: PipeWriter,
}

impl Xim {
    /// `display` may still be starting up.
    pub fn start(display: String) -> std::io::Result<(Self, channel::Channel<FromX11>)> {
        let (texts, rx) = mpsc::channel();
        let (wake_rx, wake) = pipe()?;
        let (events, events_rx) = channel::channel();
        std::thread::spawn(move || {
            if let Err(e) = run(&display, rx, wake_rx, events) {
                tracing::debug!("XIM server ended: {e}");
            }
        });
        Ok((Xim { texts, wake }, events_rx))
    }

    pub fn commit(&self, text: String) {
        let _ = self.texts.send(text);
        let _ = (&self.wake).write_all(&[0]);
    }
}

fn run(
    display: &str,
    texts: mpsc::Receiver<String>,
    mut wake: PipeReader,
    events: channel::Sender<FromX11>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (conn, screen) = RustConnection::connect(Some(display))?;
    let mut server = X11rbServer::init(&conn, screen, NAME, xim::ALL_LOCALES)?;
    let mut connections = XimConnections::new();
    let mut handler = Handler { conn: &conn, events, focused: None, last: None };
    tracing::debug!("XIM server is ready");
    conn.xkb_use_extension(1, 0)?;
    let (bell, none) = (xkb::EventType::BELL_NOTIFY, Default::default());
    let keyboard = xkb::ID::USE_CORE_KBD.into();
    conn.xkb_select_events(keyboard, none, bell, Default::default(), Default::default(), &Default::default())?;
    loop {
        while let Some(event) = conn.poll_for_event()? {
            if let Event::XkbBellNotify(_) = &event {
                let _ = handler.events.send(FromX11::Bell);
                continue;
            }
            if let Event::DestroyNotify(e) = &event {
                // The client may be gone without having said so.
                if handler.focused.as_ref().is_some_and(|f| f.window == e.window) {
                    handler.set_focused(None);
                }
            }
            // A misbehaving client must not end the service for the others.
            if let Err(e) = server.filter_event(&event, &mut connections, &mut handler) {
                tracing::debug!("XIM client: {e}");
            }
        }
        while let Ok(text) = texts.try_recv() {
            if let Some(f) = &handler.focused {
                server.commit(&f.ic, &text)?;
            }
        }
        conn.flush()?;

        let mut fds = [conn.stream().as_raw_fd(), wake.as_raw_fd()]
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if fds[1].revents != 0 && wake.read(&mut [0; 64])? == 0 {
            return Ok(()); // `Xim` was dropped.
        }
    }
}

struct Focused {
    /// Identifies the context when sending; the library does not let us keep the original.
    ic: xim::InputContext,
    window: Window,
}

struct Handler<'a> {
    conn: &'a RustConnection,
    events: channel::Sender<FromX11>,
    focused: Option<Focused>,
    last: Spot,
}

type Ic = UserInputContext<()>;

impl Handler<'_> {
    fn set_focused(&mut self, focused: Option<(Focused, (i32, i32))>) {
        let (focused, spot) = focused.unzip();
        self.focused = focused;
        // Focus is reported even if the spot is the same as before.
        if spot.is_some() || self.last.is_some() {
            self.last = spot;
            let _ = self.events.send(FromX11::Spot(spot));
        }
    }

    /// The spot relative to the toplevel that contains the window.
    fn locate(&self, window: Window, x: i16, y: i16) -> Result<(i32, i32), ServerError> {
        let mut top = window;
        loop {
            let tree = self.conn.query_tree(top)?.reply()?;
            if tree.parent == tree.root || tree.parent == x11rb::NONE {
                break;
            }
            top = tree.parent;
        }
        let at = self.conn.translate_coordinates(window, top, x, y)?.reply()?;
        Ok((at.dst_x.into(), at.dst_y.into()))
    }

    fn is_focused(&self, ic: &xim::InputContext) -> bool {
        self.focused.as_ref().is_some_and(|f| {
            (f.ic.client_win(), f.ic.input_method_id(), f.ic.input_context_id())
                == (ic.client_win(), ic.input_method_id(), ic.input_context_id())
        })
    }

    fn focus(&mut self, ic: &xim::InputContext) -> Result<(), ServerError> {
        let Some(window) = ic.app_focus_win().or(ic.app_win()).map(|w| w.get()) else { return Ok(()) };
        let spot = ic.preedit_spot();
        let at = self.locate(window, spot.x, spot.y)?;
        let events = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        self.conn.change_window_attributes(window, &events)?;
        let copy = xim::InputContext::new(
            ic.client_win(),
            ic.input_method_id(),
            ic.input_context_id(),
            ic.locale().into(),
        );
        self.set_focused(Some((Focused { ic: copy, window }, at)));
        Ok(())
    }
}

impl<S: Server> ServerHandler<S> for Handler<'_> {
    type InputStyleArray = [InputStyle; 4];
    type InputContextData = ();

    fn new_ic_data(&mut self, _: &mut S, _: InputStyle) -> Result<(), ServerError> {
        Ok(())
    }
    fn input_styles(&self) -> Self::InputStyleArray {
        [
            InputStyle::PREEDIT_POSITION | InputStyle::STATUS_NOTHING,
            InputStyle::PREEDIT_POSITION | InputStyle::STATUS_NONE,
            InputStyle::PREEDIT_NOTHING | InputStyle::STATUS_NOTHING,
            InputStyle::PREEDIT_NOTHING | InputStyle::STATUS_NONE,
        ]
    }
    /// No events: keys that get this far were not for the input method.
    fn filter_events(&self) -> u32 {
        0
    }
    fn handle_connect(&mut self, _: &mut S) -> Result<(), ServerError> {
        Ok(())
    }
    fn handle_create_ic(&mut self, server: &mut S, ic: &mut Ic) -> Result<(), ServerError> {
        server.set_event_mask(&ic.ic, 0, 0)
    }
    fn handle_destroy_ic(&mut self, _: &mut S, ic: Ic) -> Result<(), ServerError> {
        if self.is_focused(&ic.ic) {
            self.set_focused(None);
        }
        Ok(())
    }
    fn handle_reset_ic(&mut self, _: &mut S, _: &mut Ic) -> Result<String, ServerError> {
        Ok(String::new())
    }
    fn handle_set_focus(&mut self, _: &mut S, ic: &mut Ic) -> Result<(), ServerError> {
        self.focus(&ic.ic)
    }
    fn handle_unset_focus(&mut self, _: &mut S, ic: &mut Ic) -> Result<(), ServerError> {
        if self.is_focused(&ic.ic) {
            self.set_focused(None);
        }
        Ok(())
    }
    fn handle_set_ic_values(&mut self, _: &mut S, ic: &mut Ic) -> Result<(), ServerError> {
        if self.is_focused(&ic.ic) {
            self.focus(&ic.ic)?;
        }
        Ok(())
    }
    fn handle_forward_event(&mut self, _: &mut S, _: &mut Ic, _: &S::XEvent) -> Result<bool, ServerError> {
        Ok(false)
    }
}
