//! X11 applications, by way of xwayland-satellite. It runs Xwayland and shows
//! each X11 window to us as an ordinary Wayland window.
//!
//! Only the X11 socket exists at first. The satellite is started when something
//! connects to it, and again if it has exited in the meantime.

use crate::{state::App, xim::{FromX11, Spot, Xim}};
use bridge_proto::ToHost;
use smithay::reexports::calloop::{
    channel::{channel, Event},
    generic::Generic,
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions, Permissions},
    io::{Error, ErrorKind, Result, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};

/// WSLg mounts the first one read-only, from the second one.
const SOCKET_DIRS: [&str; 2] = ["/tmp/.X11-unix", "/mnt/wslg/.X11-unix"];

pub struct Xwayland {
    display: Display,
    program: PathBuf,
    wayland_display: OsString,
    source: RegistrationToken,
    pid: Option<u32>,
    xim: Option<Xim>,
    /// Text cursor of the focused application, if it uses XIM.
    pub spot: Spot,
}

/// An X11 display number that we own, with its socket.
struct Display {
    number: u32,
    listener: UnixListener,
    /// The socket and its lock, unless WSLGd takes care of them.
    files: Vec<PathBuf>,
}

impl Drop for Display {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = fs::remove_file(file);
        }
    }
}

impl Display {
    /// WSL mounts the socket of WSLg's display into the user's distro, where it
    /// cannot be replaced any more. WSLGd therefore keeps it open, so that it
    /// survives us, and passes it on.
    fn from_wslgd() -> Option<Self> {
        let fd = std::env::var("WSLG_X11_SOCKET_FD").ok()?.parse().ok()?;
        let number = std::env::var("DISPLAY").ok()?.trim_start_matches(':').parse().ok()?;
        // SAFETY: WSLGd opened it for us, and nothing else here knows about it.
        let listener = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            UnixListener::from_raw_fd(fd)
        };
        listener.set_nonblocking(true).ok()?;
        Some(Display { number, listener, files: Vec::new() })
    }

    /// :0 is left to WSLg.
    fn new() -> Result<Self> {
        let mut last = Error::from(ErrorKind::AddrInUse);
        for number in 1..100 {
            let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
            if !take_lock(&lock)? {
                continue;
            }
            match bind(number) {
                Ok((listener, socket)) => return Ok(Display { number, listener, files: vec![socket, lock] }),
                Err(e) => {
                    let _ = fs::remove_file(&lock);
                    last = e;
                    if last.kind() != ErrorKind::AddrInUse {
                        break;
                    }
                }
            }
        }
        Err(last)
    }
}

/// The usual X server convention: a file with the process ID.
fn take_lock(path: &Path) -> Result<bool> {
    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut f) => {
                writeln!(f, "{:10}", std::process::id())?;
                return Ok(true);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let owner = fs::read_to_string(path).ok().and_then(|s| s.trim().parse::<u32>().ok());
        let stale = owner.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists());
        if !stale || fs::remove_file(path).is_err() {
            return Ok(false);
        }
    }
    Ok(false)
}

fn bind(number: u32) -> Result<(UnixListener, PathBuf)> {
    let mut result = Err(ErrorKind::NotFound.into());
    for dir in SOCKET_DIRS {
        let path = Path::new(dir).join(format!("X{number}"));
        // Other distros share this directory, but not the lock files.
        match UnixStream::connect(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                let _ = fs::remove_file(&path); // Its server is gone.
            }
            _ => return Err(ErrorKind::AddrInUse.into()),
        }
        result = UnixListener::bind(&path).and_then(|l| {
            // X11 has no other access control here.
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
            l.set_nonblocking(true)?;
            Ok((l, path))
        });
        if result.is_ok() {
            break;
        }
    }
    result
}

/// The satellite from the command line, or else from PATH.
pub fn find(given: Option<PathBuf>) -> Option<PathBuf> {
    given.or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("xwayland-satellite"))
            .find(|p| p.is_file())
    })
}

impl Xwayland {
    pub fn new(
        program: PathBuf,
        wayland_display: OsString,
        handle: &LoopHandle<'static, App>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let display = Display::from_wslgd().map_or_else(Display::new, Ok)?;
        let source = Generic::new(display.listener.try_clone()?, Interest::READ, Mode::Level);
        let source = handle.insert_source(source, |_, _, app| {
            if let Err(e) = app.start_xwayland() {
                tracing::error!("cannot start xwayland-satellite: {e}");
                app.refuse_x11_clients();
                return Ok(PostAction::Continue);
            }
            // From here on Xwayland accepts the connections.
            Ok(PostAction::Disable)
        })?;
        Ok(Xwayland { display, program, wayland_display, source, pid: None, xim: None, spot: None })
    }

    pub fn environment(&self) -> Vec<(&'static str, String)> {
        vec![("DISPLAY", self.name()), ("XMODIFIERS", format!("@im={}", crate::xim::NAME))]
    }

    /// Value for the DISPLAY variable.
    pub fn name(&self) -> String {
        format!(":{}", self.display.number)
    }

    pub fn is_satellite(&self, pid: i32) -> bool {
        self.pid == Some(pid as u32)
    }

    /// Hands text to the focused application, if it uses XIM.
    pub fn commit(&self, text: &str) -> bool {
        match &self.xim {
            Some(xim) if self.spot.is_some() => xim.commit(text.into()),
            _ => return false,
        }
        true
    }

    pub fn stop(&mut self) {
        if let Some(pid) = self.pid.take() {
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
    }
}

impl App {
    fn start_xwayland(&mut self) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let Some(x) = &mut self.xwayland else { return Ok(()) };
        let fd = x.display.listener.as_raw_fd();
        let mut command = Command::new(&x.program);
        command
            .args([x.name(), "-listenfd".into(), fd.to_string()])
            .env("WAYLAND_DISPLAY", &x.wayland_display)
            .env_remove("DISPLAY");
        if x.display.files.is_empty() {
            // WSLg's display is for all users of the distro, not only the one that
            // happens to have the same ID as we do in the system distro.
            command.arg("-ac");
        }
        if std::env::var_os("RUST_LOG").is_none() {
            command.env("RUST_LOG", "warn");
        }
        // SAFETY: fcntl may be called between fork and exec.
        unsafe {
            command.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                -1 => Err(Error::last_os_error()),
                _ => Ok(()),
            });
        }
        // Connects before Xwayland runs, to be there when the first application
        // looks for an input method.
        let xim = Xim::start(x.name()).inspect_err(|e| tracing::warn!("no XIM server: {e}")).ok();
        let mut child = command.spawn()?;
        let (xim, events) = xim.unzip();
        x.xim = xim;
        x.pid = Some(child.id());
        tracing::info!("started xwayland-satellite for {}", x.name());
        if let Some(events) = events {
            self.loop_handle.insert_source(events, |event, _, app| match (event, &mut app.xwayland) {
                (Event::Msg(FromX11::Spot(spot)), Some(x)) => {
                    x.spot = spot;
                    app.sync_text_input();
                }
                (Event::Msg(FromX11::Bell), _) => app.host.send(ToHost::Bell),
                _ => {}
            })?;
        }
        let (tx, rx) = channel();
        std::thread::spawn(move || tx.send(child.wait()));
        self.loop_handle.insert_source(rx, |event, _, app| {
            if let Event::Msg(status) = event {
                app.xwayland_exited(status);
            }
        })?;
        Ok(())
    }

    fn xwayland_exited(&mut self, status: Result<std::process::ExitStatus>) {
        tracing::warn!("xwayland-satellite has exited: {status:?}");
        // Whoever is still waiting may be the reason; do not loop.
        self.refuse_x11_clients();
        let Some(x) = &mut self.xwayland else { return };
        (x.pid, x.xim, x.spot) = (None, None, None);
        let _ = self.loop_handle.enable(&x.source);
    }

    fn refuse_x11_clients(&self) {
        if let Some(x) = &self.xwayland {
            while x.display.listener.accept().is_ok() {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_are_exclusive_unless_stale() {
        let path = std::env::temp_dir().join(format!("dwm-bridge-lock-{}", std::process::id()));
        assert!(take_lock(&path).unwrap());
        assert!(!take_lock(&path).unwrap());
        // Larger than any process ID.
        writeln!(fs::File::create(&path).unwrap(), "{:10}", i32::MAX).unwrap();
        assert!(take_lock(&path).unwrap());
        fs::remove_file(&path).unwrap();
    }
}
