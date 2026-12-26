//! Windows half of the bridge: one HWND per Wayland toplevel or popup, one
//! DirectComposition visual per wl_surface. Started by the compositor.
#![cfg_attr(not(windows), allow(unused))]

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod data;
#[cfg(windows)]
mod gfx;
#[cfg(windows)]
mod image;
#[cfg(windows)]
mod ime;
#[cfg(windows)]
mod keyboard;
#[cfg(windows)]
mod net;
#[cfg(windows)]
mod private_desktop;
#[cfg(windows)]
mod shm;
#[cfg(windows)]
mod window;

#[cfg(windows)]
fn main() {
    if let Err(e) = window::run() {
        eprintln!("wlhost: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wlhost only runs on Windows");
}
