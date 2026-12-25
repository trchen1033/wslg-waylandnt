//! Starts wlhost.exe and exchanges messages with it over a Hyper-V socket.

use bridge_proto::{read_msg, write_msg, ToCompositor, ToHost, VERSION};
use smithay::reexports::calloop::channel;
use std::{
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufReader, Error, ErrorKind, Result, Write},
    mem::{size_of, zeroed},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
};

#[derive(Clone)]
pub struct Host {
    tx: mpsc::Sender<(ToHost, Vec<u8>)>,
}

/// Windows can run programs from the user's distro, but not from the system
/// distro. Returns the path of a copy that it can run.
pub fn copy_to_windows(exe: &Path) -> Result<PathBuf> {
    let profile = std::env::var("WSL2_USER_PROFILE").map_err(|_| Error::other("WSL2_USER_PROFILE is not set"))?;
    let out = Command::new("wslpath").args(["-u", &profile]).output()?;
    let profile = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || profile.is_empty() {
        return Err(Error::other("cannot find the Windows user profile"));
    }
    let dir = Path::new(&profile).join("AppData/Local/WSLg");
    std::fs::create_dir_all(&dir)?;
    let contents = std::fs::read(exe)?;
    // Another distro may be running a different version, which locks its file.
    let mut hasher = DefaultHasher::new();
    contents.hash(&mut hasher);
    let name = format!("wlhost-{:016x}.exe", hasher.finish());
    let copy = dir.join(&name);
    if std::fs::read(&copy).ok().as_ref() != Some(&contents) {
        let new = dir.join(format!("{name}.{}", std::process::id()));
        let result = std::fs::write(&new, &contents).and_then(|_| std::fs::rename(&new, &copy));
        if result.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        result?;
    }
    for old in std::fs::read_dir(&dir)?.flatten() {
        let old_name = old.file_name().to_string_lossy().into_owned();
        if old_name.starts_with("wlhost-") && old_name.ends_with(".exe") && old_name != name {
            let _ = std::fs::remove_file(old.path());
        }
    }
    Ok(copy)
}

impl Host {
    pub fn send(&self, m: ToHost) {
        self.send_with(m, Vec::new());
    }

    pub fn send_with(&self, m: ToHost, payload: Vec<u8>) {
        tracing::trace!(?m, "to host");
        let _ = self.tx.send((m, payload));
    }

    /// Events arrive on the returned channel, which closes when the host exits.
    pub fn start(exe: &Path, private_desktop: bool) -> Result<(Host, channel::Channel<ToCompositor>)> {
        let vm = Command::new("wslinfo").arg("--vm-id").output()?;
        let vm_id = String::from_utf8_lossy(&vm.stdout).trim().to_string();
        if !vm.status.success() || vm_id.is_empty() {
            return Err(Error::other("`wslinfo --vm-id` failed; a newer WSL is needed"));
        }
        let (listener, port) = vsock_listen()?;
        let token = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        // As the registered interpreter would, which the user's distro may have
        // unregistered.
        let mut child = Command::new("/init")
            .args([exe, Path::new("wlhost.exe")])
            .args([&vm_id, &port.to_string()])
            .args(private_desktop.then_some("--private-desktop"))
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| Error::other(format!("cannot start {}: {e}", exe.display())))?;
        child.stdin.take().unwrap().write_all(token.as_bytes())?;

        let socket = accept(&listener, 15_000)?;
        let mut writer = File::from(socket);
        let mut reader = BufReader::with_capacity(1 << 16, writer.try_clone()?);
        // The token proves that the peer is the process started above.
        match read_msg(&mut reader)?.0 {
            ToCompositor::Hello { version: VERSION, token: t } if t == token.trim() => {}
            _ => return Err(ErrorKind::PermissionDenied.into()),
        }
        let (tx, rx) = mpsc::channel::<(ToHost, Vec<u8>)>();
        std::thread::spawn(move || {
            for (m, payload) in rx {
                if write_msg(&mut writer, &m, &payload).is_err() {
                    break;
                }
            }
        });
        let (events, channel) = channel::channel();
        std::thread::spawn(move || {
            while let Ok((m, _)) = read_msg(&mut reader) {
                if events.send(m).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || child.wait());
        Ok((Host { tx }, channel))
    }
}

fn vsock_listen() -> Result<(OwnedFd, u32)> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_vm = zeroed();
        addr.svm_family = libc::AF_VSOCK as _;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = libc::VMADDR_PORT_ANY;
        let mut len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        if libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) < 0
            || libc::listen(fd.as_raw_fd(), 1) < 0
            || libc::getsockname(fd.as_raw_fd(), (&raw mut addr).cast(), &mut len) < 0
        {
            return Err(Error::last_os_error());
        }
        Ok((fd, addr.svm_port))
    }
}

fn accept(listener: &OwnedFd, timeout_ms: i32) -> Result<OwnedFd> {
    unsafe {
        let mut poll = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        match libc::poll(&mut poll, 1, timeout_ms) {
            0 => return Err(Error::new(ErrorKind::TimedOut, "wlhost.exe did not connect")),
            n if n < 0 => return Err(Error::last_os_error()),
            _ => {}
        }
        let mut addr: libc::sockaddr_vm = zeroed();
        let mut len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        let fd =
            libc::accept4(listener.as_raw_fd(), (&raw mut addr).cast(), &mut len, libc::SOCK_CLOEXEC);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        if addr.svm_cid != libc::VMADDR_CID_HOST {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(fd)
    }
}
