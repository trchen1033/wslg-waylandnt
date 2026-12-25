// Copyright (c) Microsoft Corporation.
// Copyright (c) 2026 Tien-Ren Chen
// Licensed under the MIT license.
//
// Derived from WSLGd of Microsoft WSLg, https://github.com/microsoft/wslg

//! Runs WSLg: prepares /mnt/wslg, which is shared with the user distro, and keeps
//! the compositor and the sound servers running in there.

mod fonts;
mod log;
mod service;

use anyhow::{Context, Result, bail};
use nix::{
    mount::{MsFlags, mount},
    sys::{
        resource::{Resource, getrlimit, rlim_t, setrlimit},
        signal::{SigHandler, Signal, signal},
    },
    unistd::{User, chown, dup2_stderr, geteuid},
};
use service::Service;
use std::{
    env,
    fs::{self, File, OpenOptions, Permissions},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::UnixListener,
    },
    path::Path,
    thread,
};

const USER: &str = "wslg";
const RUNTIME_DIR: &str = "/mnt/wslg/runtime-dir";
const X11_DIR: &str = "/mnt/wslg/.X11-unix";
const SHARED_MEMORY_DIR: &str = "/mnt/shared_memory";

fn main() {
    if let Err(e) = run() {
        error!("{e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // It may be ignored, but then one cannot wait for processes.
    unsafe { signal(Signal::SIGCHLD, SigHandler::SigDfl) }?;

    let user = User::from_name(USER)?.with_context(|| format!("there is no user {USER}"))?;
    // There are no other threads yet.
    unsafe { set_environment(&user) };
    redirect_log()?;
    if !geteuid().is_root() {
        bail!("must be run as root");
    }
    // For programs that write their log to it.
    if env_bool("WSLG_LOG_KMSG", false) {
        fs::set_permissions("/dev/kmsg", Permissions::from_mode(0o666))?;
    }

    share_files(&user)?;
    mount_shared_memory();
    raise_limits()?;

    let x11_socket = create_x11_socket()?;
    let pipewire = Path::new(RUNTIME_DIR).join("pipewire-0");
    let services = [
        // Starts its Windows side and Xwayland by itself, and connects to PipeWire.
        Service::new("/usr/lib/dwm-bridge/dwm-bridge", &["--wslg"]).passing("WSLG_X11_SOCKET_FD", x11_socket),
        Service::new("/usr/bin/pipewire", &[]),
        Service::new("/usr/bin/wireplumber", &["-p", "wslg"]).after(&pipewire),
        Service::new("/usr/bin/pipewire-pulse", &[]).after(&pipewire),
    ];
    if env_bool("WSLG_USE_USER_DISTRO_XFONTS", true) {
        thread::spawn(|| {
            if let Err(e) = fonts::monitor() {
                error!("fonts: {e:#}");
            }
        });
    }
    thread::scope(|scope| {
        for service in &services {
            scope.spawn(|| service.keep_running(&user));
        }
    });
    bail!("nothing is left to run")
}

unsafe fn set_environment(user: &User) {
    let set = |name: &str, value: &str| unsafe { env::set_var(name, value) };
    set("HOME", &user.dir.to_string_lossy());
    set("USER", &user.name);
    set("LOGNAME", &user.name);
    set("SHELL", &user.shell.to_string_lossy());
    set("PATH", "/usr/sbin:/usr/bin:/sbin:/bin:/usr/games");
    // WSL sets some of these.
    for (name, value) in [
        ("XDG_RUNTIME_DIR", RUNTIME_DIR),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("DISPLAY", ":0"),
        ("XCURSOR_PATH", "/mnt/wslg/distro/usr/share/icons:/usr/share/icons"),
        ("XCURSOR_THEME", "whiteglass"),
        ("XCURSOR_SIZE", "16"),
        ("PULSE_SERVER", "/mnt/wslg/PulseServer"),
    ] {
        if env::var_os(name).is_none() {
            set(name, value);
        }
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    match env::var(name).as_deref() {
        Ok("1" | "true") => true,
        Ok("0" | "false") => false,
        _ => default,
    }
}

/// Send the errors of this program, and of all that it starts, to a file which the
/// user can read.
fn redirect_log() -> Result<()> {
    let path = env::var("WSLG_ERR_LOG_PATH").unwrap_or_else(|_| "/mnt/wslg/stderr.log".into());
    match OpenOptions::new().append(true).create(true).mode(0o444).open(&path) {
        Ok(file) => dup2_stderr(file)?,
        Err(e) => error!("cannot write {path}: {e}"),
    }
    Ok(())
}

fn share_files(user: &User) -> Result<()> {
    let bind = |from: &str, to: &str| {
        mount(Some(from), to, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_RDONLY, None::<&str>)
            .with_context(|| format!("cannot mount {from} at {to}"))
    };
    let versions = "/mnt/wslg/versions.txt";
    File::options().append(true).create(true).mode(0o444).open(versions).context(versions)?;
    bind("/etc/versions.txt", versions)?;
    create_dir("/mnt/wslg/doc", 0o755)?;
    bind("/usr/share/doc", "/mnt/wslg/doc")?;

    create_dir(X11_DIR, 0o777)?;
    create_dir(RUNTIME_DIR, 0o777)?;
    chown(RUNTIME_DIR, Some(user.uid), Some(user.gid))?;
    Ok(())
}

fn create_dir(path: &str, mode: u32) -> Result<()> {
    fs::create_dir_all(path)
        .and_then(|()| fs::set_permissions(path, Permissions::from_mode(mode)))
        .with_context(|| format!("cannot create {path}"))
}

/// Memory that Windows can access too. dwm-bridge does without if there is none.
fn mount_shared_memory() {
    if env::var_os("WSL2_SHARED_MEMORY_OB_DIRECTORY").is_none() {
        return error!("WSL provides no shared memory");
    }
    let mounted = fs::create_dir_all(SHARED_MEMORY_DIR).map_err(Into::into).and_then(|()| {
        mount(Some("wslg"), SHARED_MEMORY_DIR, Some("virtiofs"), MsFlags::empty(), Some("dax"))?;
        create_dir(SHARED_MEMORY_DIR, 0o777)
    });
    if let Err(e) = mounted {
        error!("cannot mount the shared memory: {e:#}");
    }
}

fn raise_limits() -> Result<()> {
    let (_, max) = getrlimit(Resource::RLIMIT_NOFILE)?;
    setrlimit(Resource::RLIMIT_NOFILE, max, max)?;
    // Let PipeWire and its clients use realtime scheduling. Sound works without, but may
    // stutter. They only try if they can also have a nice level of -11, which is 20 + 11.
    let limits: [(_, rlim_t); 2] = [(Resource::RLIMIT_NICE, 31), (Resource::RLIMIT_RTPRIO, 95)];
    for (resource, limit) in limits {
        if let Err(e) = setrlimit(resource, limit, limit) {
            error!("cannot set {resource:?}: {e}");
        }
    }
    Ok(())
}

/// Create the socket of the X server on behalf of dwm-bridge. WSL mounts it into the
/// user distro, so dwm-bridge couldn't replace it after a restart, and has to get the
/// same one again.
fn create_x11_socket() -> Result<UnixListener> {
    let display = env::var("DISPLAY")?;
    let number = display.strip_prefix(':').with_context(|| format!("DISPLAY is {display}"))?;
    let path = format!("{X11_DIR}/X{number}");
    let _ = fs::remove_file(&path);
    let socket = UnixListener::bind(&path).with_context(|| format!("cannot listen on {path}"))?;
    fs::set_permissions(&path, Permissions::from_mode(0o777))?;
    Ok(socket)
}
