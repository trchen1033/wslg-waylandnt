"""For the test clients: the Wayland protocol without a library, to have the last word on what is
sent and when."""
import array, os, socket, struct

DISPLAY, REGISTRY, SYNC = range(1, 4)
# For those that use `window`. The caller's globals start at FREE, followed by its other objects.
# There may not be gaps.
COMPOSITOR, SHM, SHELL, SEAT = range(4, 8)
POOL, CONTENT, SURFACE, XDG_SURFACE, TOPLEVEL, FREE = range(8, 14)

server = socket.socket(socket.AF_UNIX)
server.connect(os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"]))
received = b""


def ints(*values):
    return struct.pack(f"<{len(values)}I", *(v & 0xFFFFFFFF for v in values))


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


def bind(interfaces):
    """Gives objects to globals: (interface, version, object)."""
    request(DISPLAY, 1, ints(REGISTRY))
    request(DISPLAY, 0, ints(SYNC))
    offered = {}
    for target, opcode, args in events():
        if target == REGISTRY and opcode == 0:
            name, length = struct.unpack("<II", args[:8])
            offered[args[8 : 7 + length].decode()] = name
        if target == SYNC:
            break
    bind_offered(offered, interfaces)
    return offered


def bind_offered(offered, interfaces):
    for interface, version, target in interfaces:
        request(REGISTRY, 0, ints(offered[interface]) + string(interface) + ints(version, target))


def window(w, h, *interfaces):
    """Shows a gray window."""
    offered = bind([
        ("wl_compositor", 4, COMPOSITOR),
        ("wl_shm", 1, SHM),
        ("xdg_wm_base", 1, SHELL),
        ("wl_seat", 5, SEAT),
    ])
    memory = os.memfd_create("pixels")
    os.write(memory, b"\x80\x80\x80\xff" * (w * h))
    request(SHM, 0, ints(POOL, w * h * 4), memory)
    request(POOL, 0, ints(CONTENT, 0, w, h, w * 4, 1))
    request(COMPOSITOR, 0, ints(SURFACE))
    request(SHELL, 2, ints(XDG_SURFACE, SURFACE))
    request(XDG_SURFACE, 1, ints(TOPLEVEL))
    bind_offered(offered, interfaces)
    request(SURFACE, 6)


def window_events():
    """All others, until the window is closed."""
    for target, opcode, args in events():
        if target == XDG_SURFACE:
            request(XDG_SURFACE, 4, args)
            request(SURFACE, 1, ints(CONTENT, 0, 0))
            request(SURFACE, 6)
        elif target == SHELL:
            request(SHELL, 3, args)
        elif (target, opcode) == (TOPLEVEL, 1):
            return
        else:
            yield target, opcode, args


def fixed(args):
    return " ".join(f"{v / 256:g}" for v in struct.unpack(f"<{len(args) // 4}i", args))


def say(*words):
    print(*words, flush=True)
