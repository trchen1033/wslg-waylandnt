#!/usr/bin/env python3
"""For test.sh: a window with an icon of its own, sent as pixels.

Speaks the Wayland protocol without a library, to have the last word on the order of
requests: like Qt, it destroys the icon and then its buffers before the first commit.
"""
import array, os, socket, struct

DISPLAY, REGISTRY, SYNC, COMPOSITOR, SHM, SHELL, ICONS = range(1, 8)
POOL, CONTENT, PICTURE, SURFACE, XDG_SURFACE, TOPLEVEL, ICON = range(8, 15)

server = socket.socket(socket.AF_UNIX)
server.connect(os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"]))
received = b""


def ints(*values):
    return struct.pack(f"<{len(values)}I", *values)


def string(s):
    data = s.encode() + b"\0"
    return ints(len(data)) + data + bytes(-len(data) % 4)


def request(target, opcode, args=b"", fd=None):
    fds = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))] if fd is not None else []
    server.sendmsg([ints(target, (len(args) + 8) << 16 | opcode) + args], fds)


def events():
    global received
    while True:
        data = server.recv(65536)
        if not data:
            raise SystemExit("disconnected")
        received += data
        while len(received) >= 8:
            target, header = struct.unpack("<II", received[:8])
            if len(received) < header >> 16:
                break
            args, received = received[8 : header >> 16], received[header >> 16 :]
            if (target, header & 0xFFFF) == (DISPLAY, 0):
                raise SystemExit(f"protocol error: {args}")
            yield target, header & 0xFFFF, args


request(DISPLAY, 1, ints(REGISTRY))
request(DISPLAY, 0, ints(SYNC))
offered = {}
for target, opcode, args in events():
    if target == REGISTRY and opcode == 0:
        name, length = struct.unpack("<II", args[:8])
        offered[args[8 : 7 + length].decode()] = name
    if target == SYNC:
        break
for interface, version, target in [
    ("wl_compositor", 4, COMPOSITOR),
    ("wl_shm", 1, SHM),
    ("xdg_wm_base", 1, SHELL),
    ("xdg_toplevel_icon_manager_v1", 1, ICONS),
]:
    request(REGISTRY, 0, ints(offered[interface]) + string(interface) + ints(version, target))

W, H, EDGE = 200, 100, 48
memory = os.memfd_create("pixels")
os.write(memory, b"\x80\x80\x80\xff" * (W * H) + b"\x00\xff\x00\xff" * (EDGE * EDGE))
request(SHM, 0, ints(POOL, (W * H + EDGE * EDGE) * 4), memory)
request(POOL, 0, ints(CONTENT, 0, W, H, W * 4, 1))
request(POOL, 0, ints(PICTURE, W * H * 4, EDGE, EDGE, EDGE * 4, 0))
request(COMPOSITOR, 0, ints(SURFACE))
request(SHELL, 2, ints(XDG_SURFACE, SURFACE))
request(XDG_SURFACE, 1, ints(TOPLEVEL))
request(TOPLEVEL, 2, string("own icon"))
request(ICONS, 1, ints(ICON))
request(ICON, 2, ints(PICTURE, 1))
request(ICONS, 2, ints(TOPLEVEL, ICON))
request(ICON, 0)
request(PICTURE, 0)
request(SURFACE, 6)
for target, opcode, args in events():
    if target == XDG_SURFACE:
        request(XDG_SURFACE, 4, args)
        request(SURFACE, 1, ints(CONTENT, 0, 0))
        request(SURFACE, 6)
    elif target == SHELL:
        request(SHELL, 3, args)
    elif (target, opcode) == (TOPLEVEL, 1):
        break
