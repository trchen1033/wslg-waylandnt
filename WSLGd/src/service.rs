// Copyright (c) Microsoft Corporation.
// Copyright (c) 2026 Tien-Ren Chen
// Licensed under the MIT license.
//
// Derived from WSLGd of Microsoft WSLg, https://github.com/microsoft/wslg

use crate::{error, info};
use nix::unistd::{Gid, User, getgrouplist, setgid, setgroups, setuid};
use std::{
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    thread::sleep,
    time::{Duration, Instant},
};

/// Give up on a program that exits more often than this in a minute.
const MAX_EXITS: usize = 10;

/// A program that should always run.
pub struct Service {
    program: &'static str,
    args: &'static [&'static str],
    /// Has to accept connections before the program can start.
    needs: Option<PathBuf>,
    /// Inherited by the program, which gets the number in this environment variable.
    passed: Option<(&'static str, OwnedFd)>,
}

impl Service {
    pub fn new(program: &'static str, args: &'static [&'static str]) -> Self {
        Service { program, args, needs: None, passed: None }
    }

    pub fn after(mut self, socket: &Path) -> Self {
        self.needs = Some(socket.into());
        self
    }

    pub fn passing(mut self, variable: &'static str, fd: impl Into<OwnedFd>) -> Self {
        self.passed = Some((variable, fd.into()));
        self
    }

    /// Returns only if the program exits too often.
    pub fn keep_running(&self, user: &User) {
        let mut exits = Exits::default();
        loop {
            if let Some(socket) = &self.needs {
                while UnixStream::connect(socket).is_err() {
                    sleep(Duration::from_millis(50));
                }
            }
            match self.start(user).and_then(|mut child| Ok((child.id(), child.wait()?))) {
                Ok((pid, status)) => info!("{} (pid {pid}) ended: {status}", self.program),
                Err(e) => error!("cannot run {}: {e}", self.program),
            }
            if exits.too_many(Instant::now()) {
                return error!("{} exited more than {MAX_EXITS} times in a minute, not starting it again", self.program);
            }
        }
    }

    fn start(&self, user: &User) -> io::Result<Child> {
        let mut command = Command::new(self.program);
        command.args(self.args).current_dir(&user.dir);
        let fd = self.passed.as_ref().map(|(variable, fd)| {
            command.env(variable, fd.as_raw_fd().to_string());
            fd.as_raw_fd()
        });
        // Not in the child, where it may not allocate memory.
        let groups = getgrouplist(&CString::new(user.name.as_str())?, user.gid)?;
        let (uid, gid): (_, Gid) = (user.uid, user.gid);
        unsafe {
            command.pre_exec(move || {
                if let Some(fd) = fd
                    && libc::fcntl(fd, libc::F_SETFD, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                setgroups(&groups)?;
                setgid(gid)?;
                setuid(uid)?;
                Ok(())
            });
        }
        command.spawn()
    }
}

#[derive(Default)]
struct Exits(Vec<Instant>);

impl Exits {
    fn too_many(&mut self, now: Instant) -> bool {
        self.0.retain(|&at| now - at < Duration::from_secs(60));
        self.0.push(now);
        self.0.len() > MAX_EXITS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_up_only_on_frequent_exits() {
        let start = Instant::now();
        let mut exits = Exits::default();
        assert!((0..100).all(|i| !exits.too_many(start + Duration::from_secs(i * 6))));
        let mut exits = Exits::default();
        assert_eq!((0..20).position(|i| exits.too_many(start + Duration::from_secs(i))), Some(MAX_EXITS));
    }
}
