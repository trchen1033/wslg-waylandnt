# wslg-waylandnt

*Wayland't: the Wayland compositor that won't.*

A drop-in replacement for [WSLg](https://github.com/microsoft/wslg), which runs
graphical Linux applications on Windows, with better native integration. It is a
system distro that you point WSL to; your own distributions stay as they are.

This is an independent project, not made or supported by Microsoft.

## TL;DR

Try it now, in any WSL 2 distribution that has [Nix](https://nixos.org/download/):

```bash
nix --extra-experimental-features 'nix-command flakes' run github:trchen1033/wslg-waylandnt#try
```

This builds the image, which takes a while the first time. It then asks before it closes
your Linux GUI applications and takes the place of the running WSLg. Nothing is installed
and no settings change: `wsl --shutdown` brings the old WSLg back. To keep it, see
[Install](#install).

## Why

WSLg runs a complete Linux desktop compositor, Weston, and shows its windows on Windows
through a remote desktop connection. But both ends are on the same computer, and Windows
already has a compositor. Here, each Linux window is an ordinary Windows window instead,
which makes these possible:

- **Low-overhead compositing.** Only the parts of a window that changed are copied, by
  way of memory that Linux and Windows share. There is no remote desktop protocol and
  no second compositor in between: DWM, the one of Windows, does all the drawing.
- **Native window decoration.** Windows draws the title bars, borders and shadows, with
  snapping and rounded corners. Applications that draw their own title bar keep it.
- **High DPI out of the box.** Each window follows the scale of its monitor, including
  fractional scales, with nothing to configure. Wayland applications that support this
  are sharp at any scale.
- **Input methods.** The ones of Windows work in Wayland and X11 applications, with the
  composition shown at the text cursor.
- **Icons where Windows has them.** Windows show the icon of their application, and status
  icons appear in the notification area of the taskbar, with native menus.
- **Native notifications.** Those of Linux applications are in the notification center,
  with their pictures and buttons.
- **Touch, pens and pointer lock.** Drawing programs know the pressure of the pen, and games
  get the movements of the mouse.
- **Native audio mixing.** Each application that plays sound has its own name and volume
  in the Windows volume mixer.

### What is missing

- Start menu entries
- Rendering straight into memory shared with Windows. OpenGL uses the GPU, but finished
  frames are copied, as in WSLg

X11 applications need `XMODIFIERS=@im=dwm-bridge` set in your distribution to show the
composition at the text cursor. The [README of dwm-bridge](dwm-bridge/README.md) has the
details, and measurements.

## Layout

| Folder | |
|---|---|
| [`dwm-bridge`](dwm-bridge/README.md) | The Wayland compositor, and its Windows side `wlhost.exe`. Windows, input methods, clipboard, X11 and sound |
| `WSLGd` | Started by WSL. Prepares `/mnt/wslg`, and keeps the compositor and PipeWire running |
| `config` | Settings of WSL, PipeWire and WirePlumber |
| `nix` | Builds the disk image |

## Build

With [Nix](https://nixos.org/download/), on arm64 or x86_64 Linux:

```bash
nix --extra-experimental-features 'nix-command flakes' build
```

`result` then links to the image, a VHD. Nix only sees files that git knows of, so
`git add` new ones first. Other outputs are `.#system-distro` (the same as a tar
archive), `.#wslgd` and `.#dwm-bridge`.

Almost half of the image is Docker, for WSL containers (`wslc`). Those always use the
`system.vhd` in the folder of WSL itself, never the one set in `.wslconfig`. To leave
Docker out, set `containers` to `false` in `nix/system-distro.nix`.

## Try

The command at the top also works in a checkout, with your changes, as `run .#try`. It
can replace an earlier try, so there is no need to restart WSL for each build. With
`-- --check` after it, it only tells whether it would work.

Without Nix, unpack a release later than 0.0.2, and run `sh try.sh` in the folder.

## Install

Copy the image to Windows (built, or from the releases), and name it in `C:\Users\<you>\.wslconfig`:

```ini
[wsl2]
systemDistro=C:\\Users\\<you>\\wslg\\system.vhd
```

Then run `wsl --shutdown`. WSL uses this image to start **all** distributions. If none
starts any more, remove the line and run `wsl --shutdown` again.

The log is in `/mnt/wslg/stderr.log`, and `wsl --system` opens a shell in the system
distro.

## Release

GitHub builds each push to `main`. For a release, set the version in `WSLGd/Cargo.toml` and
`dwm-bridge/Cargo.toml`, run `cargo update --workspace` in both folders, run
`dwm-bridge/test.sh`, and push a tag such as `v0.0.0`. That makes a draft with a zip file
for each architecture. Boot the image before publishing it.

## License and acknowledgements

[MIT](LICENSE).

This project exists thanks to Microsoft's work on
[WSLg](https://github.com/microsoft/wslg), also under the MIT license. `WSLGd` is
derived from the program of the same name there: it is a rewrite in Rust of the C++
original. `config/wsl.conf` is taken from there too, and so is the way the system distro
and WSL work together. The earlier history, which starts from Microsoft's repository,
is not part of this one.

The image also contains software of others, each under its own license, among them
PipeWire, WirePlumber, Xwayland, xwayland-satellite, Mesa and Docker.
`nix/mesa-multisample.patch` changes Mesa, and is under Mesa's MIT license.
