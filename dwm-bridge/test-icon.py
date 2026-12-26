#!/usr/bin/env python3
"""For test.sh: a window with an icon of its own, sent as pixels.

Like Qt, it destroys the icon and then its buffers before the first commit.
"""
import os
from test_wire import *

COMPOSITOR, SHM, SHELL, ICONS = range(4, 8)
POOL, CONTENT, PICTURE, SURFACE, XDG_SURFACE, TOPLEVEL, ICON = range(8, 15)

bind([
    ("wl_compositor", 4, COMPOSITOR),
    ("wl_shm", 1, SHM),
    ("xdg_wm_base", 1, SHELL),
    ("xdg_toplevel_icon_manager_v1", 1, ICONS),
])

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
