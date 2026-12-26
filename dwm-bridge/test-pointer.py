#!/usr/bin/env python3
"""For test.sh: locks the pointer, keeps it in an area after a click, and lets it go after
another one. Prints what it is told."""
import os, struct
from test_wire import *

COMPOSITOR, SHM, SHELL, SEAT, CONSTRAINTS, RELATIVE = range(4, 10)
POOL, CONTENT, SURFACE, XDG_SURFACE, TOPLEVEL, POINTER, MOVES, REGION, LOCK, AREA = range(10, 20)
PERSISTENT = 2


def fixed(args):
    return " ".join(f"{v / 256:g}" for v in struct.unpack(f"<{len(args) // 4}i", args))


def say(*words):
    print(*words, flush=True)


bind([
    ("wl_compositor", 4, COMPOSITOR),
    ("wl_shm", 1, SHM),
    ("xdg_wm_base", 1, SHELL),
    ("wl_seat", 5, SEAT),
    ("zwp_pointer_constraints_v1", 1, CONSTRAINTS),
    ("zwp_relative_pointer_manager_v1", 1, RELATIVE),
])
W, H = 200, 100
memory = os.memfd_create("pixels")
os.write(memory, b"\x80\x80\x80\xff" * (W * H))
request(SHM, 0, ints(POOL, W * H * 4), memory)
request(POOL, 0, ints(CONTENT, 0, W, H, W * 4, 1))
request(COMPOSITOR, 0, ints(SURFACE))
request(SHELL, 2, ints(XDG_SURFACE, SURFACE))
request(XDG_SURFACE, 1, ints(TOPLEVEL))
request(SEAT, 0, ints(POINTER))
request(RELATIVE, 1, ints(MOVES, POINTER))
request(COMPOSITOR, 1, ints(REGION))
request(REGION, 1, ints(10, 20, 100, 40))
request(CONSTRAINTS, 1, ints(LOCK, SURFACE, POINTER, 0, PERSISTENT))
request(SURFACE, 6)
clicks = 0
for target, opcode, args in events():
    if target == XDG_SURFACE:
        request(XDG_SURFACE, 4, args)
        request(SURFACE, 1, ints(CONTENT, 0, 0))
        request(SURFACE, 6)
    elif target == SHELL:
        request(SHELL, 3, args)
    elif (target, opcode) == (TOPLEVEL, 1):
        break
    elif (target, opcode) == (POINTER, 2):
        say("at", fixed(args[4:]))
    elif (target, opcode) == (MOVES, 0):
        say("by", fixed(args[8:16]))
    elif target == LOCK:
        say(["locked", "unlocked"][opcode])
    elif target == AREA:
        say(["confined", "unconfined"][opcode])
    elif (target, opcode, args[12:]) == (POINTER, 3, ints(1)):
        clicks += 1
        if clicks == 1:
            request(LOCK, 1, ints(50 * 256, 30 * 256))
            request(SURFACE, 6)
            request(LOCK, 0)
            request(CONSTRAINTS, 2, ints(AREA, SURFACE, POINTER, REGION, PERSISTENT))
        else:
            request(AREA, 0)
