# WSLg on DWM

A replacement for the system distro of [WSLg](https://github.com/microsoft/wslg),
which runs graphical Linux applications on Windows. Weston and RDP are gone: each
Linux window is an ordinary Windows window, and DWM, the Windows compositor, does all
the drawing.

This is an independent project, not made or supported by Microsoft.

| Folder | |
|---|---|
| [`dwm-bridge`](dwm-bridge/README.md) | The Wayland compositor, and its Windows side `wlhost.exe`. Windows, input methods, clipboard, X11 and sound |
| `WSLGd` | Started by WSL. Prepares `/mnt/wslg`, and keeps the compositor and PipeWire running |
| `config` | Settings of WSL, PipeWire and WirePlumber |
| `nix` | Builds the disk image |

Linux applications are not added to the Start menu.

## Build

With [Nix](https://nixos.org/download/), on arm64 or x86_64 Linux:

```bash
nix --extra-experimental-features 'nix-command flakes' build
```

`result` then links to the image, a VHD. Nix only sees files that git knows of, so
`git add` new ones first. Other outputs are `.#system-distro` (the same as a tar
archive), `.#wslgd` and `.#dwm-bridge`.

x86_64 has not been tested yet.

Almost half of the image is Docker, for WSL containers (`wslc`). Those always use the
`system.vhd` in the folder of WSL itself, never the one set in `.wslconfig`. To leave
Docker out, set `containers` to `false` in `nix/system-distro.nix`.

## Install

Copy the image to Windows, and name it in `C:\Users\<you>\.wslconfig`:

```ini
[wsl2]
systemDistro=C:\\Users\\<you>\\wslg\\system.vhd
```

Then run `wsl --shutdown`. WSL uses this image to start **all** distributions. If none
starts any more, remove the line and run `wsl --shutdown` again.

The log is in `/mnt/wslg/stderr.log`, and `wsl --system` opens a shell in the system
distro.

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
