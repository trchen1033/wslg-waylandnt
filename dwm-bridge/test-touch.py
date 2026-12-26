#!/usr/bin/env python3
"""For test.sh: a window for fingers and pens. Prints what it is told."""
from test_wire import *

TABLETS, TABLET_SEAT, TOUCH = range(FREE, FREE + 3)
TOOLS = {0x140: "pen", 0x141: "eraser"}

window(200, 100, ("zwp_tablet_manager_v2", 1, TABLETS))
request(TABLETS, 0, ints(TABLET_SEAT, SEAT))
has_touch = False
tools = {}
for target, opcode, args in window_events():
    if (target, opcode) == (SEAT, 0) and not has_touch and args[0] & 4:
        has_touch = True
        request(SEAT, 2, ints(TOUCH))
    elif target == TOUCH:
        if opcode == 0:
            say(f"down{args[12]}", fixed(args[16:]))
        elif opcode == 1:
            say(f"up{args[8]}")
        elif opcode == 2:
            say(f"move{args[4]}", fixed(args[8:]))
        elif opcode == 4:
            say("cancel")
    elif (target, opcode) == (TABLET_SEAT, 0):
        say("tablet")
    elif (target, opcode) == (TABLET_SEAT, 1):
        tools[struct.unpack("<I", args)[0]] = ""
    elif target in tools:
        if opcode == 0:
            tools[target] = TOOLS[struct.unpack("<I", args)[0]]
        elif opcode in (6, 7, 8, 9):
            say(tools[target], ["in", "out", "down", "up"][opcode - 6])
        elif opcode == 10:
            say(tools[target], "at", fixed(args))
        elif opcode == 11:
            say(tools[target], "pressure", struct.unpack("<I", args)[0])
        elif opcode == 13:
            say(tools[target], "tilt", fixed(args))
        elif opcode == 17:
            say(tools[target], "button", *struct.unpack("<II", args[4:]))
