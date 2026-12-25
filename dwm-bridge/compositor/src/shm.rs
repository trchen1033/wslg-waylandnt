//! The pixel arena: memory mapped into both this VM and the Windows host.

use std::{
    collections::BTreeMap,
    io::{Error, ErrorKind, Result},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::PermissionsExt, net::UnixListener, net::UnixStream},
    },
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const ARENA_SIZE: usize = 128 << 20;

/// Where the bridge and the section helper find each other. Removed when dropped.
pub struct HandshakeDir(String);

impl HandshakeDir {
    pub fn create(path: String) -> Result<Self> {
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &str {
        &self.0
    }
}

impl Drop for HandshakeDir {
    fn drop(&mut self) {
        remove_dir(&self.0);
    }
}

/// Another thread may still be adding files, which makes this fail. Once it is gone,
/// they cannot be added any more.
fn remove_dir(path: &str) {
    for _ in 0..100 {
        match std::fs::remove_dir_all(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(1)),
            _ => break,
        }
    }
}

pub struct Arena {
    ptr: *mut u8,
    pub name: String,
    /// Offset to length of the ranges in use.
    used: BTreeMap<usize, usize>,
    /// The helper deletes the section file once this closes.
    _keepalive: UnixStream,
}
unsafe impl Send for Arena {}

impl Arena {
    pub const SIZE: u64 = ARENA_SIZE as u64;

    /// Takes a few hundred milliseconds; call it off the main thread. Removes
    /// `dir`, the path of a [`HandshakeDir`], as soon as it isn't needed any more.
    pub fn create(helper: &Path, dir: &str, in_system_distro: bool) -> Result<Self> {
        let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let name = format!("{{{}}}", uuid.trim());
        let result = Self::create_in(dir, &name, helper, in_system_distro);
        remove_dir(dir);
        let (fd, keepalive) = result?;
        let ptr = unsafe {
            let prot = libc::PROT_READ | libc::PROT_WRITE;
            let p = libc::mmap(std::ptr::null_mut(), ARENA_SIZE, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if p == libc::MAP_FAILED {
                return Err(Error::last_os_error());
            }
            // First access to each page is slow, so get that over with now.
            std::ptr::write_bytes(p.cast::<u8>(), 0, ARENA_SIZE);
            p.cast()
        };
        Ok(Arena { ptr, name, used: BTreeMap::new(), _keepalive: keepalive })
    }

    fn create_in(
        dir: &str,
        name: &str,
        helper: &Path,
        in_system_distro: bool,
    ) -> Result<(OwnedFd, UnixStream)> {
        let (exe, socket) = (format!("{dir}/helper"), format!("{dir}/socket"));
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, PermissionsExt::from_mode(0o666))?;
        listener.set_nonblocking(true)?;
        let mut cmd = if in_system_distro {
            Command::new(helper)
        } else {
            std::fs::copy(helper, &exe)?;
            let mut cmd = Command::new("/mnt/c/Windows/System32/wsl.exe");
            if let Ok(distro) = std::env::var("WSL_DISTRO_NAME") {
                cmd.args(["-d", &distro]);
            }
            cmd.args(["--system", "--", &exe]).current_dir("/mnt/c");
            cmd
        };
        cmd.args([&socket, name, &ARENA_SIZE.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            if let Some(status) = child.try_wait()? {
                return Err(Error::other(format!("section helper failed: {status}")));
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err(ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        std::thread::spawn(move || child.wait());
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok((receive_fd(&stream)?, stream))
    }

    pub fn alloc(&mut self, len: usize) -> Option<usize> {
        let offset = first_fit(&self.used, len, ARENA_SIZE)?;
        self.used.insert(offset, len);
        Some(offset)
    }

    pub fn free(&mut self, offset: usize) {
        self.used.remove(&offset);
    }

    /// Start of a range from `alloc`, valid for the length it was given.
    pub fn at(&mut self, offset: usize) -> *mut u8 {
        unsafe { self.ptr.add(offset) }
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), ARENA_SIZE) };
    }
}

fn first_fit(used: &BTreeMap<usize, usize>, len: usize, size: usize) -> Option<usize> {
    let mut at = 0;
    for (&start, &l) in used {
        if start - at >= len {
            return Some(at);
        }
        at = (start + l).next_multiple_of(64);
    }
    (at <= size && size - at >= len).then_some(at)
}

fn receive_fd(stream: &UnixStream) -> Result<OwnedFd> {
    unsafe {
        let mut byte = [0u8];
        let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
        let mut control = [0u64; 4];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        if libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) < 0 {
            return Err(Error::last_os_error());
        }
        let head = libc::CMSG_FIRSTHDR(&msg);
        if head.is_null() || (*head).cmsg_type != libc::SCM_RIGHTS {
            return Err(Error::other("section helper sent no descriptor"));
        }
        Ok(OwnedFd::from_raw_fd(libc::CMSG_DATA(head).cast::<i32>().read_unaligned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_dir_is_removed_while_files_are_added() {
        let path = std::env::temp_dir().join(format!("handshake-{}", std::process::id()));
        for _ in 0..200 {
            let dir = HandshakeDir::create(path.to_str().unwrap().into()).unwrap();
            let file = path.clone();
            let adding = std::thread::spawn(move || {
                (0..20).for_each(|i| drop(std::fs::write(file.join(i.to_string()), "")));
            });
            drop(dir);
            adding.join().unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn allocator_reuses_gaps() {
        let mut used = BTreeMap::new();
        let mut add = |used: &mut BTreeMap<_, _>, len| {
            let at = first_fit(used, len, 1024)?;
            used.insert(at, len);
            Some(at)
        };
        assert_eq!(add(&mut used, 100), Some(0));
        assert_eq!(add(&mut used, 100), Some(128));
        assert_eq!(add(&mut used, 700), Some(256));
        assert_eq!(add(&mut used, 100), None);
        used.remove(&128);
        assert_eq!(add(&mut used, 100), Some(128));
    }
}
