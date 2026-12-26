# dwm-bridge

The compositor of WSLg, in place of Weston and RDP. It is a Wayland compositor that does not composite: every Wayland window becomes an ordinary
Win32 window, and DWM, the Windows compositor, does all the drawing.

```
Wayland clients
      │ wl_shm buffers
dwm-bridge (Linux)       protocol state only: which buffer goes where, what changed
      │ pixels: shared memory          control, input, IME text: Hyper-V socket
wlhost.exe (Windows)     one HWND per toplevel or popup
      │                  one DirectComposition visual per wl_surface
DWM                      blends, scales, draws title bars, shadows and snap layouts
```

## Use

```
./build.sh                       # needs nix and rustup; writes ./out
out/dwm-bridge foot              # run one application
out/dwm-bridge                   # or keep it running and set WAYLAND_DISPLAY
./test.sh                        # end-to-end test, needs foot; X11 part needs
                                 # xwayland-satellite, xterm, xclip and xprop,
                                 # drag and drop needs dragon-drop
```

Used like this, it runs as a normal user on both sides, next to an installed WSLg.

## In the system distro

`WSLGd` runs `dwm-bridge --wslg` in the system distro. The differences are:
- It serves `wayland-0` and `:0` to all users of the user's distro. `WSLGd` opens
  the X11 socket and passes it on, because WSL mounts that into the user's distro,
  where a restarted bridge could not replace it.
- Windows cannot run programs from the system distro, so `wlhost.exe` is copied to
  `%LOCALAPPDATA%\WSLg`.
- It provides sound, see below.
- `XMODIFIERS` cannot be set for the user's distro. Without
  `export XMODIFIERS=@im=dwm-bridge` there, XIM applications get the input method
  text as key presses, like those that do not know XIM.
- Messages go to `/mnt/wslg/stderr.log`.

## How the main requirements map

**Window decoration.** Applications get a standard Windows frame, unless they ask to
draw their own title bar (Chromium, GTK with `gtk_window_set_titlebar`, libadwaita).
Those keep it. Their drawn
shadow is cropped, and Windows supplies shadow, rounded corners, snap and resize
borders. `--force-native-frame` gives those a Windows title bar as well.
GTK applications and Chromium take the buttons from GNOME's settings, where the
default is only a close button. To get all three:
`gsettings set org.gnome.desktop.wm.preferences button-layout ':minimize,maximize,close'`
(on NixOS, set it with `programs.dconf`).

**DPI.** Each window has the DPI of its monitor, sent through
`wp_fractional_scale_v1`, `wl_surface.preferred_buffer_scale` and `wl_output`.
Clients with fractional scale support are shown 1:1; others are scaled by DWM.

**Input methods.** `zwp_text_input_v3` is connected to IMM32, which also serves
TSF input methods.
- `--ime over` (default): over-the-spot. The input method draws its composition
  window at the text cursor and only the result is sent to the application.
- `--ime inline`: on-the-spot. The application draws the composition itself.

Wayland applications without an active text field get plain key events, and
password fields never see the input method.

**Keyboard layout.** The active Windows layout is read key by key and converted
to an xkb keymap, including dead keys and AltGr.

**Pointer lock.** Games and 3D programs can lock the pointer in place or keep it in a
part of their window (`zwp_pointer_constraints_v1`), and get the movements of the mouse
itself (`zwp_relative_pointer_v1`), which X11 ones do through Xwayland. Windows does the
work, with `ClipCursor` and raw input, so these movements are free of pointer
acceleration. Like in Windows games, it ends when the window loses the focus: Alt+Tab
always works. An area that is not a rectangle is replaced by one that contains it.

**Touch and pens.** If the computer has them, applications get touch events (`wl_touch`)
and pens with pressure, tilt, eraser and side button (`zwp_tablet_v2`). For those that do
not use these, Windows pretends that it was a mouse, with its usual gestures: a long press
is a right click, and two fingers scroll.

**Clipboard.** Text, files, HTML, rich text (RTF) and pictures, both ways. Text may
have up to 16 million UTF-16 units (32 MB of UTF-8 from Linux). Linux applications
are told what Windows has, but it is fetched only when one of them pastes. What is
copied on Linux is handed to Windows at once, so it outlives the application. Line
endings are converted. Linux applications get pictures as PNG. Windows ones can also
get them as a bitmap, where transparent parts are white.

**Drag and drop.** The same types, both ways, and anything between two Linux
applications. Windows runs every drag (OLE), so it looks and works the same
everywhere; the compositor passes on what happens above its windows.
- Between Windows and Linux, things are only ever copied, even if they were cut or
  the application asks for a move. A mistake there could delete the original.
- A Linux application has half a second to provide the data when a drag starts.
  Otherwise it can only be dropped on Linux applications.
- Windows does not let ordinary programs drop on those that run as administrator.
- X11 applications can only drag among themselves, as xwayland-satellite does not
  connect them to Wayland's drag and drop.

**File names** are translated: `C:\x` is `/mnt/c/x` (or wherever `wsl.conf` mounts
the drives), and `/home/x` is `\\wsl.localhost\<distro>\home\x`. Files on network
shares and in other distros are left out, because Linux cannot reach them, as are
those that exist only inside an application, such as mail attachments.

**X11 applications.** They need
[xwayland-satellite](https://github.com/Supreeeme/xwayland-satellite) in `PATH`
(or `--xwayland-satellite PATH`). It runs Xwayland and turns each X11 window into
a Wayland window, so frames, scaling and the clipboard work as described above.
The bridge sets `DISPLAY` for the command it runs and starts the satellite when
something connects. Only the current user can connect. Without the satellite, or
with `--no-xwayland`, `DISPLAY` is left alone.

Input methods work in X11 applications as well, always over-the-spot:
- Applications that use XIM (Xlib, Java, Wine) say where the text cursor is and
  receive the text that way. The bridge sets `XMODIFIERS`. GTK 3 only uses XIM
  with `GTK_IM_MODULE=xim`; do not set that for Wayland applications.
- Others receive the text as key presses, on key codes that are otherwise unused.
  They do not report a text cursor, so the composition appears where the window
  was last clicked, or else at its bottom left.

Known limits:
- X11 has no way to tell a text field from anything else, so the input method is
  available everywhere in X11 windows, including password fields and games.
- The size of the composition text does not follow the application's font.
- Satellite misreports the position of menus that start left of or above their
  window. GTK 4 reacts by closing them; run it on Wayland. Others are not affected
  as far as tested.
- At fractional scales, satellite reports the next whole scale until the first
  window is shown. An application that reads the DPI only once at startup, such
  as xterm, may use too large a font if it is the first one.

OpenGL uses the GPU through Mesa's D3D12 driver; finished frames are then copied
like any others.

**Sound** (only with `--wslg`). The bridge is a client of PipeWire. It provides an
output and a microphone, and connects to each application that plays through the
output, so that Windows gets the applications separately, with their names.
- `wlhost.exe` opens a WASAPI session for each name. It names the session before
  the first stream, because the Windows 11 volume mixer does not notice later.
  Windows lists an application until `wlhost.exe` exits, also when it is gone.
- The output sets the pace of PipeWire. It follows the clock of the Windows
  device, so nothing has to be skipped or repeated, and waits for the device to
  open and for the connection to a new application, so no sound loses its start.
- Sound is heard about 60 ms after PipeWire has processed it. Applications are
  told, so that video stays in sync.
- The volume of the output applies as well, on top of the one in Windows.
- The microphone is on only while a Linux application records.
- The X11 bell plays the default sound of Windows.

### Icons

An application can send its icon (`xdg-toplevel-icon-v1`, or `_NET_WM_ICON` in X11). For all
others the compositor looks for the desktop file that belongs to the app ID, and for its
icon in the themes. If the kernel lets it read the application's environment and root
folder in `/proc`, it searches where the application would, which also finds programs from
`nix shell`. That takes the same user and group ID. The compositor gets no privileges for
this: in the system distro it runs as 1000:1000, and where that is not enough, it searches
only the usual folders and those next to the program. Windows without an icon show that of
their parent.

### Notification area

Icons that Linux applications offer as `StatusNotifierItem` appear in the notification area
of the taskbar. A click activates the application, and the menus that it offers over D-Bus
(`com.canonical.dbusmenu`) are native Windows menus. For this the compositor owns the name
`org.kde.StatusNotifierWatcher` on the session bus. If a Linux desktop has it already, the
compositor waits until it is free.

The system distro finds the bus in `/mnt/wslg/run/user/1000`, where WSL shows the folder of
the user's distro. D-Bus only asks for the same user ID. So this needs a distro with systemd
or something else that puts a bus there, and works for user 1000 only.

### Notifications

The compositor is also the server for `org.freedesktop.Notifications`, on the same bus and
under the same conditions, and shows notifications as those of Windows, with their picture
and buttons.
- Windows keeps them in its notification center until the user removes them, unless the
  application asks for something else. It alone decides how long they are on the screen, but
  critical ones stay there.
- Each application has its own switch in the Windows settings. For that, Windows needs an
  entry for it in the registry, `HKCU\Software\Classes\AppUserModelId\WlBridge.<name>`,
  which stays.
- They are removed when WSL shuts down, as there would be no one to react to a click.
- Windows shows only text, so bold and the like are lost. It chooses the sound, too.

## Where the pixels live

Clients draw into `wl_shm` memory. Changed rectangles are copied once into a
section object mapped by both the VM and Windows, and from there into the
DirectComposition surface. If that section is unavailable, pixels go through the
socket. A client gets its frame callback after DWM's next frame, so at most one
frame per window is in flight.

Full repaint of a 2880x1760 window, 20 MB per frame, on a Snapdragon X2 at 60 Hz:

| | frame rate | sent to presented |
|---|---|---|
| shared memory | 60 fps | 9.6 ms |
| socket | 36 fps | 22.7 ms |

The section comes from the DAX filesystem that WSL provides for the graphics
redirection of RDP. It is mounted only in the system distro, so `section-helper` runs
there to create a file and pass its descriptor back.

### Sharing D3D12 memory instead

Tested on WSL 3.0.5, Windows build 26300, Adreno X2-90:

| | |
|---|---|
| Host D3D12 heap over the section (`OpenExistingHeapFromFileMapping`) | works, the GPU reads what the guest wrote |
| Guest D3D12 heap over the section (`OpenExistingHeapFromAddress[1]`) | `E_NOTIMPL` in the Linux D3D12 runtime |
| Guest texture or fence opened by the host (`D3DKMTShareObjectWithHost`) | host returns `STATUS_UNSUCCESSFUL` |

So the host could let its GPU do the second copy, but a guest GPU cannot yet
render into memory that Windows can see. GPU clients therefore read back into
`wl_shm`, as they did under Weston. If either guest row starts to work, `Scene` only
needs another kind of pixel source; the rest stays the same.

## Not implemented

- Start menu entries
- Icons from themes other than hicolor, Adwaita and Breeze
- In the notification area: X11 icons from before `StatusNotifierItem`, overlay icons, the
  mouse wheel, and pictures in menus
- Dragging something by touch to a Windows application, and the rotation of pens
- Rotated buffers (`wl_surface.set_buffer_transform`)
- Protocols: dmabuf

## Layout

| | |
|---|---|
| `proto` | messages shared by both sides |
| `compositor` | the Linux compositor, built on Smithay |
| `host` | `wlhost.exe`, and the test driver `wltest.exe` |
| `section-helper` | creates the shared section in the system distro |
