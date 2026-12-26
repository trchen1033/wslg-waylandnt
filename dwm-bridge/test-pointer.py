#!/usr/bin/env python3
"""For test.sh: locks the pointer, keeps it in an area after a click, and lets it go after
another one. Prints what it is told."""
from test_wire import *

CONSTRAINTS, RELATIVE, POINTER, MOVES, REGION, LOCK, AREA = range(FREE, FREE + 7)
PERSISTENT = 2

window(200, 100, ("zwp_pointer_constraints_v1", 1, CONSTRAINTS), ("zwp_relative_pointer_manager_v1", 1, RELATIVE))
request(SEAT, 0, ints(POINTER))
request(RELATIVE, 1, ints(MOVES, POINTER))
request(COMPOSITOR, 1, ints(REGION))
request(REGION, 1, ints(10, 20, 100, 40))
request(CONSTRAINTS, 1, ints(LOCK, SURFACE, POINTER, 0, PERSISTENT))
clicks = 0
for target, opcode, args in window_events():
    if (target, opcode) == (POINTER, 2):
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
