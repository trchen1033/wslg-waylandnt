#!/usr/bin/env bash
# End-to-end test: shows foot (a terminal) through the bridge and drives it with
# messages posted to its window. Windows appear briefly but do not take focus.
# Needs ./build.sh to have run, and foot in PATH.
set -uo pipefail
cd "$(dirname "$0")"
t=out/wltest.exe
all=$(mktemp -d)
trap 'rm -rf "$all"' EXIT

check() { # name, actual, expected
    if [ "$2" = "$3" ]; then echo "ok    $1"; else echo "FAIL  $1: got '$2', want '$3'"; fi
}
start() { # bridge options...
    rm -f "$tmp"/{typed,size}
    RUST_LOG=dwm_bridge=trace timeout 30 out/dwm-bridge --test "$@" foot sh -c \
        "stty size > $tmp/size; trap 'stty size > $tmp/size' WINCH; cat > $tmp/typed" \
        > "$tmp/log" 2>&1 &
    for _ in $(seq 50); do $t | grep -q client && break; sleep 0.1; done
    sleep 1
    $t 0 focus
}
stop() { $t 0 close; wait; }
info() { $t | sed -n "0,/^0:/s/.*$1 \([^ ]*\).*/\1/p"; }

have_x11() {
    for tool in xwayland-satellite xterm xclip xprop; do
        command -v $tool > /dev/null || { echo "skip  X11: $tool is not in PATH"; return 1; }
    done
}

visible_windows() {
tmp=$all/visible; mkdir "$tmp"
start --ime over
check "native frame" "$(grep -c 'NativeFrame { win: 1, native: false' "$tmp/log")" 0
for _ in $(seq 50); do grep -q 'pixels go' "$tmp/log" && break; sleep 0.1; done
check "shared memory" "$(grep -c 'pixels go through shared memory' "$tmp/log")" 1
$t 0 type 'Hello, World_1'; $t 0 enter; sleep 0.3
check "keyboard" "$(cat "$tmp/typed")" 'Hello, World_1'
$t 0 down 91; $t 0 checkkeys; $t 0 key 8; sleep 0.2
check "swallowed key release" "$(grep -o 'm=Key { .*' "$tmp/log" | tail -4 | tr -d '\n')" \
    "m=Key { code: 125, pressed: true }m=Key { code: 125, pressed: false }m=Key { code: 14, pressed: true }m=Key { code: 14, pressed: false }"
$t 0 ime 2 > /dev/null; $t 0 enter; sleep 0.3
check "over-the-spot commit" "$(tail -1 "$tmp/typed")" にほんご
check "over-the-spot keeps preedit in Windows" "$(grep -c 'ImePreedit' "$tmp/log")" 0
before=$(info client)
$t 0 dpi 96; sleep 0.7
at96=$(info client)
check "smaller at 96 DPI" "$(( ${at96%x*} < ${before%x*} ))" 1
# A buffer rendered for the new scale has exactly as many pixels as it covers.
check "client redraws at new scale" \
    "$(grep 'm=Scene' "$tmp/log" | tail -1 | sed 's/.*buf: (\([0-9]*\), \([0-9]*\)).*/\1x\2/')" "$at96"
$t 0 dpi 168; sleep 0.7
$t 0 max; sleep 0.7
check "maximize" "$(info zoomed)" true
$t 0 restore; sleep 0.7
check "restore" "$(info zoomed)" false
stop
check "close" "$($t | wc -l)" 0

start --ime inline --no-shared-memory
$t 0 ime 1 > /dev/null; sleep 0.2
check "inline preedit" "$(grep -c 'ImePreedit { text: "にほんご", cursor: 12 }' "$tmp/log")" 1
$t 0 ime 2 > /dev/null; $t 0 enter; sleep 0.3
check "inline commit, socket fallback" "$(cat "$tmp/typed")" にほんご
stop

# Input methods in X11 applications. Inline mode must not hide the composition,
# since they cannot show it.
have_x11 || return
RUST_LOG=dwm_bridge=trace timeout 25 out/dwm-bridge --test --ime inline sh -c \
    "xterm -u8 -e sh -c 'cat > $tmp/xim'; XMODIFIERS=@im=none xterm -u8 -e sh -c 'cat > $tmp/no-xim'" \
    > "$tmp/log" 2>&1 &
for f in xim no-xim; do
    for _ in $(seq 100); do [ -e "$tmp/$f" ] && $t | grep -q client && break; sleep 0.1; done
    sleep 0.7; $t 0 focus; sleep 0.2
    $t 0 type ab; $t 0 ime 2 > /dev/null; sleep 0.2; $t 0 type cd; $t 0 enter; sleep 0.3
    check "X11 input method ($f)" "$(cat "$tmp/$f")" abにほんごcd
    [ $f = xim ] && check "X11 text cursor is followed" \
        "$(grep -o 'cursor: Rect { x: [0-9]*' "$tmp/log" | sort -u | wc -l | sed 's/^[4-9]$/several/')" several
    $t 0 close
    for _ in $(seq 30); do $t | grep -q client || break; sleep 0.1; done
done
check "X11 composition stays in Windows" "$(grep -c ImePreedit "$tmp/log")" 0
wait
}

# Clipboard. These windows live in a separate window station, which has its own
# clipboard, so the one in use is not touched. foot copies and pastes on request
# through the OSC 52 escape sequence.
clipboard() {
tmp=$all/clipboard; mkdir "$tmp"
p="$t --private"
seq=$($t clipseq)
cat > "$tmp/osc.sh" <<'EOS'
stty raw -echo
paste() { # prints what the terminal says is on the clipboard
    printf '\033]52;c;?\033\\' > /dev/tty
    IFS= read -r -d '\' -t 5 reply
    reply=${reply#*;c;}
    printf %s "${reply%$'\033'}" | base64 -d
}
wait_for() { while [ ! -e "$1" ]; do sleep 0.05; done; }
case $2 in
    first)
        wait_for "$1/copied-on-windows"; paste > "$1/pasted"
        printf '\033]52;c;%s\033\\' "$(printf 'from Linux\nžluťoučký 🐎' | base64 -w0)"
        touch "$1/copied-on-linux"; wait_for "$1/exit" ;;
    second)
        touch "$1/second"; wait_for "$1/focused"; paste > "$1/pasted-later"
        touch "$1/done"; sleep 0.3 ;;
esac
EOS
await() { for _ in $(seq 100); do [ -e "$tmp/$1" ] && return; sleep 0.1; done; echo "timed out: $1"; }
window() {
    for _ in $(seq 50); do
        if $p | grep -q client; then sleep 0.5; $p 0 focus; sleep 0.2; return; fi
        sleep 0.1
    done
    echo "FAIL  no window in the private window station"; tail -5 "$tmp/log"
    kill %1; exit 1
}
RUST_LOG=dwm_bridge=trace timeout 40 out/dwm-bridge --test --private-desktop sh -c \
    "foot bash $tmp/osc.sh $tmp first; foot bash $tmp/osc.sh $tmp second" > "$tmp/log" 2>&1 &
window
$p copy $'from Windows\r\n日本語 🐎'
sleep 0.3; touch "$tmp/copied-on-windows"; await copied-on-linux; sleep 0.5
check "paste from Windows" "$(cat "$tmp/pasted")" $'from Windows\n日本語 🐎'
check "copy to Windows" "$($p paste)" $'from Linux\r\nžluťoučký 🐎'
touch "$tmp/exit"; await second; window; touch "$tmp/focused"; await done
check "copy outlives its application" "$(cat "$tmp/pasted-later")" $'from Linux\nžluťoučký 🐎'
wait
check "contents stay out of the log" "$(grep -c '日本語\|from Linux' "$tmp/log")" 0
check "real clipboard untouched" "$($t clipseq)" "$seq"
}

# X11 applications, in the same place as the clipboard test.
x11() {
tmp=$all/x11; mkdir "$tmp"
p="$t --private"
have_x11 || return
cat > "$tmp/run.sh" <<'EOS'
cd "$1"
wait_for() { while [ ! -e "$1" ]; do sleep 0.05; done; }
sleep 1; pgrep -P $PPID -f xwayland-satellite > early; touch idle
xterm -e sh -c 'cat > typed' &
wait_for copied-on-windows
xprop -root RESOURCE_MANAGER > dpi
timeout 5 xclip -o -selection clipboard > pasted
printf 'from X11\nžluťoučký 🐎' | xclip -i -selection clipboard
touch copied-on-linux
wait_for crash
pkill -P $PPID -f xwayland-satellite; wait; sleep 0.5; touch crashed
xterm -e sh -c 'touch again; sleep 10'
EOS
RUST_LOG=dwm_bridge=trace timeout 40 out/dwm-bridge --test --private-desktop bash "$tmp/run.sh" "$tmp" \
    > "$tmp/log" 2>&1 &
await idle
check "Xwayland waits until needed" "$(cat "$tmp/early")" ""
window
check "X11 window has a native frame" "$(grep -c 'NativeFrame { win: 1, native: false' "$tmp/log")" 0
$p 0 type 'Hello, X_11'; $p 0 enter; sleep 0.3
check "X11 keyboard" "$(cat "$tmp/typed")" 'Hello, X_11'
$p copy $'from Windows\r\n日本語 🐎'; sleep 0.3
touch "$tmp/copied-on-windows"; await copied-on-linux; sleep 0.5
check "X11 DPI" "$(grep -o '[0-9]*\\n' "$tmp/dpi")" "$($p | sed -n '1s/.* dpi \([0-9]*\).*/\1/p')\\n"
check "X11 paste from Windows" "$(cat "$tmp/pasted")" $'from Windows\n日本語 🐎'
check "X11 copy to Windows" "$($p paste)" $'from X11\r\nžluťoučký 🐎'
touch "$tmp/crash"; await crashed; await again
check "Xwayland restarts" "$(grep -c 'started xwayland-satellite' "$tmp/log")" 2
pkill -TERM -f "dwm-bridge --test --private-desktop bash $tmp/run.sh"; wait
}

# The two groups do not see each other's windows.
x_files() { ls -A /tmp/.X11-unix /tmp/.X*-lock 2>/dev/null | tr '\n' ' '; }
x_before=$(x_files)
(visible_windows) > "$all/1" 2>&1 &
(clipboard; x11) > "$all/2" 2>&1 &
wait
{ cat "$all/1" "$all/2"
check "no leftovers" "$(ls -d /mnt/wslg/dwm-bridge-* 2>/dev/null | wc -l)" 0
check "X11 sockets and locks are gone" "$(x_files)" "$x_before"
} | tee "$all/result"
! grep -q "^FAIL\|timed out" "$all/result"
