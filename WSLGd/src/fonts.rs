// Copyright (c) Microsoft Corporation.
// Copyright (c) 2026 Tien-Ren Chen
// Licensed under the MIT license.
//
// Derived from WSLGd of Microsoft WSLg, https://github.com/microsoft/wslg

//! Lets X11 applications use the bitmap fonts that are installed in the user distro.
//! Those are in folders with a fonts.dir file, which the X server needs to be told of.

use crate::{error, info};
use anyhow::{Result, bail};
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::inotify::{AddWatchFlags, InitFlags, Inotify},
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::Command,
};

const DISTRO: &str = "/mnt/wslg/distro";
/// The other files of a folder may come after fonts.dir.
const SETTLE_MS: u16 = 2000;

pub fn monitor() -> Result<()> {
    let distro = Path::new(DISTRO);
    if !font_folders(distro).iter().any(|dir| dir.exists()) {
        return Ok(info!("the user distro has no X11 fonts"));
    }
    let inotify = Inotify::init(InitFlags::IN_CLOEXEC)?;
    let mut used = BTreeSet::new();
    loop {
        let folders = font_folders(distro);
        for dir in &folders {
            // Watching a folder again changes nothing. It may be gone already.
            let _ = inotify.add_watch(
                dir,
                AddWatchFlags::IN_CREATE
                    | AddWatchFlags::IN_CLOSE_WRITE
                    | AddWatchFlags::IN_DELETE
                    | AddWatchFlags::IN_MOVED_TO
                    | AddWatchFlags::IN_MOVED_FROM,
            );
        }
        if !settled(&inotify)? {
            continue;
        }
        let wanted: BTreeSet<_> = folders.into_iter().filter(|dir| dir.join("fonts.dir").exists()).collect();
        update(&mut used, &wanted);
        // Until something changes that matters.
        while !inotify.read_events()?.iter().any(|event| {
            event.mask.contains(AddWatchFlags::IN_ISDIR) || event.name.as_deref() == Some(OsStr::new("fonts.dir"))
        }) {}
    }
}

/// Whether nothing happened for a while. Folders that are made just before they are
/// watched are not missed this way.
fn settled(inotify: &Inotify) -> Result<bool> {
    let mut fds = [PollFd::new(inotify.as_fd(), PollFlags::POLLIN)];
    if poll(&mut fds, PollTimeout::from(SETTLE_MS))? == 0 {
        return Ok(true);
    }
    inotify.read_events()?;
    Ok(false)
}

/// All folders that have fonts for X11, or may get some.
fn font_folders(distro: &Path) -> Vec<PathBuf> {
    fn add(dir: PathBuf, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(&dir) else { return };
        found.push(dir);
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                add(entry.path(), found);
            }
        }
    }
    let mut found = Vec::new();
    // Most of this folder is not for X11.
    let fonts = distro.join("usr/share/fonts");
    if fonts.is_dir() {
        found.push(fonts.clone());
        add(fonts.join("X11"), &mut found);
    }
    add(distro.join("usr/share/X11/fonts"), &mut found);
    found
}

fn update(used: &mut BTreeSet<PathBuf>, wanted: &BTreeSet<PathBuf>) {
    let old: Vec<_> = used.difference(wanted).cloned().collect();
    let new: Vec<_> = wanted.difference(used).cloned().collect();
    if old.is_empty() && new.is_empty() {
        return;
    }
    for dir in old {
        // It may fail because the folder is gone, or because the X server was restarted.
        let _ = xset(&["-fp".as_ref(), dir.as_ref()]);
        used.remove(&dir);
    }
    for dir in new {
        match xset(&["+fp".as_ref(), dir.as_ref()]) {
            Ok(()) => {
                info!("X11 fonts: added {}", dir.display());
                used.insert(dir);
            }
            Err(e) => error!("X11 fonts: cannot add {}: {e:#}", dir.display()),
        }
    }
    if let Err(e) = xset(&["fp".as_ref(), "rehash".as_ref()]) {
        error!("X11 fonts: {e:#}");
    }
}

fn xset(args: &[&OsStr]) -> Result<()> {
    let status = Command::new("/usr/bin/xset").args(args).status()?;
    if !status.success() {
        bail!("xset: {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_folders_for_x11() {
        let distro = std::env::temp_dir().join(format!("wslgd-fonts-{}", std::process::id()));
        for dir in ["usr/share/fonts/truetype", "usr/share/fonts/X11/misc", "usr/share/X11/fonts/75dpi/a"] {
            fs::create_dir_all(distro.join(dir)).unwrap();
        }
        let mut found = font_folders(&distro);
        found.sort();
        let found: Vec<_> = found.iter().map(|dir| dir.strip_prefix(&distro).unwrap().to_str().unwrap()).collect();
        fs::remove_dir_all(&distro).unwrap();
        assert_eq!(
            found,
            [
                "usr/share/X11/fonts",
                "usr/share/X11/fonts/75dpi",
                "usr/share/X11/fonts/75dpi/a",
                "usr/share/fonts",
                "usr/share/fonts/X11",
                "usr/share/fonts/X11/misc",
            ]
        );
    }
}
