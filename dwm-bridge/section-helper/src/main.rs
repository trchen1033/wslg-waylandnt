//! Runs inside the WSLg system distro, the only place where WSL's shared
//! "wslg" filesystem is mounted. Creates one file there, passes its descriptor
//! to the compositor over a unix socket, and removes the file when the
//! compositor goes away. This avoids needing root in the user's distro.

use std::{
    ffi::CString,
    io::{Error, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
};

fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().collect();
    let [_, socket, name, size] = &args[..] else {
        return Err(Error::other("usage: section-helper <socket> <name> <size>"));
    };
    let size: i64 = size.parse().map_err(Error::other)?;
    let mut stream = UnixStream::connect(socket)?;
    let path = CString::new(format!("/mnt/shared_memory/{name}"))?;
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_EXCL, 0o600);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let sent = if libc::fallocate(fd, 0, 0, size) < 0 {
            Err(Error::last_os_error())
        } else {
            send_fd(&stream, fd)
        };
        libc::close(fd);
        if sent.is_ok() {
            // Blocks until the compositor exits, however that happens.
            let _ = stream.read(&mut [0]);
        }
        libc::unlink(path.as_ptr());
        sent
    }
}

unsafe fn send_fd(stream: &UnixStream, fd: i32) -> Result<(), Error> {
    let mut byte = [0u8];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let mut control = [0u64; 4];
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = libc::CMSG_SPACE(4) as _;
    let head = libc::CMSG_FIRSTHDR(&msg);
    (*head).cmsg_level = libc::SOL_SOCKET;
    (*head).cmsg_type = libc::SCM_RIGHTS;
    (*head).cmsg_len = libc::CMSG_LEN(4) as _;
    libc::CMSG_DATA(head).cast::<i32>().write_unaligned(fd);
    if libc::sendmsg(stream.as_raw_fd(), &msg, 0) < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}
