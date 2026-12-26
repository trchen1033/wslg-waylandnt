#!/usr/bin/env bash
# End-to-end test: shows foot (a terminal) through the bridge and drives it with
# messages posted to its window. Windows appear briefly but do not take focus.
# Needs ./build.sh to have run, and foot in PATH. Names of tests, such as `clipboard x11`,
# run only those.
# Set KEEP=1 to keep the logs.
set -uo pipefail
cd "$(dirname "$0")"
t=out/wltest.exe
all=$(mktemp -d)
# Where this distro mounts the Windows drives.
drives=$(wslpath -u 'C:\'); drives=${drives%/c*}
[ -n "${KEEP:-}" ] && echo "logs are in $all" || trap 'rm -rf "$all"' EXIT
# Only the test of the notification area has a session bus, and that is its own.
export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent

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
    for tool in xwayland-satellite xterm xclip xprop python3; do
        command -v $tool > /dev/null || { echo "skip  X11: $tool is not in PATH"; return 1; }
    done
}

# For tests with their own desktop.
await() { for _ in $(seq 100); do [ -e "$tmp/$1" ] && return; sleep 0.1; done; echo "timed out: $1"; }
window() {
    for _ in $(seq 50); do
        if $p | grep -q client; then sleep 0.5; $p 0 focus; sleep 0.2; return; fi
        sleep 0.1
    done
    echo "FAIL  no window in the private window station"; tail -5 "$tmp/log"
    kill %1; exit 1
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
check "icon from the theme, at 96 DPI" "$($t 0 icon small) $($t 0 icon big)" "16 32"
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

if command -v python3 > /dev/null; then
    RUST_LOG=dwm_bridge=trace timeout 20 out/dwm-bridge --test --no-xwayland python3 test-icon.py > "$tmp/log" 2>&1 &
    for _ in $(seq 50); do $t | grep -q client && break; sleep 0.1; done; sleep 0.5
    check "icon from the application" "$($t | grep -c '"own icon"') $($t 0 icon small | tr 0-9 x) $(grep -c 'm=Icon.*\[48\]' "$tmp/log")" "1 xx 1"
    stop
    pointer_lock
    touch_and_pen
else
    echo "skip  icon from the application, locked pointer, touch: python3 is not in PATH"
fi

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

# Part of the test above. The real pointer is never touched.
pointer_lock() {
RUST_LOG=dwm_bridge=trace timeout 20 out/dwm-bridge --test --no-xwayland python3 test-pointer.py >> "$tmp/pointer" 2> "$tmp/log" &
for _ in $(seq 50); do $t | grep -q client && break; sleep 0.1; done; sleep 0.5
$t 0 dpi 192; sleep 0.3
said() { sleep 0.3; tr '\n' ' ' < "$tmp/pointer"; : > "$tmp/pointer"; }
$t 0 move 40 40; sleep 0.2
check "pointer is free without the keyboard" "$(said)$($t 0 area)" "0x0"
$t 0 focus; sleep 0.2; $t 0 mouse 5 -3; $t 0 move 80 80
check "locked pointer" "$(said)$($t 0 area)" "locked by 5 -3 1x1"
$t 0 unfocus; sleep 0.2; $t 0 move 44 40
check "free without the focus" "$(said)$($t 0 area)" "unlocked at 22 20 by 2 0 0x0"
$t 0 focus; sleep 0.2; $t 0 click 44 40 # The release is at the old place, unlike in reality.
check "area for the pointer" "$(sleep 0.3; sort "$tmp/pointer" | tr '\n' ' ')$($t 0 area)" "at 22 20 at 50 30 confined locked 200x80"
: > "$tmp/pointer"
$t 0 mouse 7 0; $t 0 move 60 60
check "pointer in the area" "$(said)" "by 7 0 at 30 30 "
$t 0 click 60 60; sleep 0.2; $t 0 move 62 60
check "free after the area" "$(said)$($t 0 area)" "at 30 30 at 30 30 at 30 30 at 31 30 by 1 0 0x0"
stop
}

# Part of the same test, without a real finger or pen.
touch_and_pen() {
RUST_LOG=dwm_bridge=trace timeout 20 out/dwm-bridge --test --no-xwayland python3 test-touch.py >> "$tmp/touch" 2> "$tmp/log" &
for _ in $(seq 50); do $t | grep -q client && break; sleep 0.1; done; sleep 0.5
$t 0 dpi 192; $t 0 focus; sleep 0.3
said() { sleep 0.3; tr '\n' ' ' < "$tmp/touch"; : > "$tmp/touch"; }
$t 0 touch 0 7 40 40; $t 0 pen 40 40 0 0
check "no touch or pen" "$(said)$(grep -c DirectInput "$tmp/log")" 0
$t 0 digitizers 3; sleep 1.3
check "touch and pen appear" "$(said)$(grep -c 'DirectInput { win: 1, touch: true, pen: true' "$tmp/log")" "tablet 1"
$t 0 touch 0 7 40 40; $t 0 touch 0 9 80 60; $t 0 touch 1 9 82 60; $t 0 touch 2 7 40 40; $t 0 touch 0 12 20 20; $t 0 touch 3 0 0 0
check "touch" "$(said)" "down0 20 20 down1 40 30 move1 41 30 up0 down0 10 10 move1 41 30 move0 10 10 cancel "
$t 0 pen 20 40 0 0; $t 0 pen 21 40 1 512; $t 0 pen 24 40 0 0; $t 0 pen 24 40 2 0; $t 0 pen 24 40 0 0; $t 0 penleave
check "pen" "$(said)" "pen in pen at 10 20 pen at 10 20 pen pressure 0 pen tilt 30 -10 pen at 10.5 20 pen pressure 32768 pen tilt 30 -10 pen down \
pen at 12 20 pen pressure 0 pen tilt 30 -10 pen up pen at 12 20 pen pressure 0 pen tilt 30 -10 pen button 331 1 pen at 12 20 pen pressure 0 pen tilt 30 -10 \
pen button 331 0 pen out "
$t 0 pen 20 40 1 1024; $t 0 pen 20 40 5 1024
check "pen is turned around" "$(said | grep -o '[a-z]* \(in\|out\|down\|up\)' | tr '\n' ' ')" "pen in pen down pen up pen out eraser in eraser down "
$t 0 digitizers 0; sleep 0.3
check "touch and pen disappear" "$(said)$(grep -c 'DirectInput { win: 1, touch: false, pen: false' "$tmp/log")" "eraser up eraser out 1"
stop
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
xterm -T icon -e sh -c 'cat > typed' &
wait_for copied-on-windows
xprop -name icon -f _NET_WM_ICON 32c -set _NET_WM_ICON '2, 2, 4294901760, 4278255360, 4278190335, 4294967295'
xprop -name icon -f WM_CLASS 8s -set WM_CLASS HasIcon
xprop -root RESOURCE_MANAGER > dpi
timeout 5 xclip -o -selection clipboard > pasted
printf 'from X11\nžluťoučký 🐎' | xclip -i -selection clipboard
touch copied-on-linux
wait_for files-on-windows
timeout 5 xclip -o -selection clipboard -t text/uri-list > pasted-files
printf 'file:///etc/a%%20b\r\nfile://%s/c/x\r\n' "$2" | xclip -i -selection clipboard -t text/uri-list
touch files-on-linux
for f in html:text/html rtf:text/rtf dib:image/png; do
    wait_for ${f%%:*}-on-windows
    timeout 5 xclip -o -selection clipboard -t ${f#*:} > ${f%%:*}; touch ${f%%:*}-pasted
done
for f in html:text/html rtf:text/rtf png:image/png; do
    if [ $f = html:text/html ]; then printf '<b>ž</b>'; else cat in.${f%%:*}; fi | xclip -i -selection clipboard -t ${f#*:}
    touch ${f%%:*}-copied; wait_for ${f%%:*}-taken
done
wait_for crash
pkill -P $PPID -f xwayland-satellite; wait; sleep 0.5; touch crashed
xterm -e sh -c 'touch again; sleep 10'
EOS
cat > "$tmp/png.py" <<'EOS'
import struct, sys, zlib
def chunk(kind, data): return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
if sys.argv[1] == 'read':
    # Two pixels without transparency.
    d = open(sys.argv[2], 'rb').read(); w, h, depth, color = struct.unpack('>IIBB', d[16:26]); at, idat = 8, b''
    while at < len(d):
        n = struct.unpack('>I', d[at:at + 4])[0]
        if d[at + 4:at + 8] == b'IDAT': idat += d[at + 8:at + 8 + n]
        at += n + 12
    raw = bytearray(zlib.decompress(idat)); filter, line = raw[0], raw[1:]
    assert (depth, color) == (8, 2)
    if filter in (1, 4): # From the pixel on the left
        for i in range(3, 6): line[i] = (line[i] + line[i - 3]) & 255
    print(f'{w}x{h}', line[:3].hex(), line[3:].hex())
else:
    folder = sys.argv[2]
    # Green, and half transparent blue
    raw = b'\0' + bytes.fromhex('00ff00ff0000ff80')
    open(folder + '/in.png', 'wb').write(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 2, 1, 8, 6, 0, 0, 0))
        + chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b''))
    # Red and blue, with an unused byte each
    open(folder + '/in.dib', 'wb').write(struct.pack('<IiiHHIIiiII', 40, 2, 1, 1, 32, 0, 8, 0, 0, 0, 0) + bytes.fromhex('0000ff00ff000000'))
    html, head = '<html><body><!--StartFragment--><i>ž</i><!--EndFragment--></body></html>'.encode(), 'Version:0.9\r\nStartHTML:%05d\r\nEndHTML:%05d\r\n'
    start = len(head % (0, 0))
    open(folder + '/in.html', 'wb').write((head % (start, start + len(html))).encode() + html)
    open(folder + '/in.rtf', 'w').write('{\\rtf1 hello}')
EOS
python3 "$tmp/png.py" write "$tmp"
RUST_LOG=dwm_bridge=trace timeout 40 out/dwm-bridge --test --private-desktop bash "$tmp/run.sh" "$tmp" "$drives" \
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
check "X11 icon" "$($p 0 icon small | tr 0-9 x)" xx
check "X11 paste from Windows" "$(cat "$tmp/pasted")" $'from Windows\n日本語 🐎'
check "X11 copy to Windows" "$($p paste)" $'from X11\r\nžluťoučký 🐎'
$p copyfiles 'C:\a b\ž.txt' '\\server\share\x'; sleep 0.3
touch "$tmp/files-on-windows"; await files-on-linux; sleep 0.5
check "paste files from Windows" "$(cat "$tmp/pasted-files")" "file://$drives/c/a%20b/%C5%BE.txt"$'\r'
check "copy files to Windows" "$($p pastefiles)" "\\\\wsl.localhost\\$WSL_DISTRO_NAME\\etc\\a b"$'\nC:\\x'
for f in html rtf dib; do $p copydata $f < "$tmp/in.$f"; sleep 0.3; touch "$tmp/$f-on-windows"; await $f-pasted; done
check "paste HTML from Windows" "$(sed 's/<meta[^>]*>//' "$tmp/html")" "$(tail -1 "$tmp/in.html")"
check "paste rich text from Windows" "$(cat "$tmp/rtf")" "$(cat "$tmp/in.rtf")"
check "paste a picture from Windows" "$(python3 "$tmp/png.py" read "$tmp/dib")" "2x1 ff0000 0000ff"
for f in html rtf png; do await $f-copied; sleep 0.5; $p pastedata $f > "$tmp/out.$f"; [ $f = png ] && $p pastedata dib > "$tmp/out.dib"; touch "$tmp/$f-taken"; done
check "copy HTML to Windows" "$(grep -c '<!--StartFragment--><b>ž</b><!--EndFragment-->' "$tmp/out.html")" 1
check "copy rich text to Windows" "$(cat "$tmp/out.rtf")" "$(cat "$tmp/in.rtf")"
check "copy a picture to Windows" "$(cmp "$tmp/in.png" "$tmp/out.png" && tail -c 8 "$tmp/out.dib" | od -An -tx1 | tr -d " ")" 00ff00ffff7f7fff
touch "$tmp/crash"; await crashed; await again
check "Xwayland restarts" "$(grep -c 'started xwayland-satellite' "$tmp/log")" 2
pkill -TERM -f "dwm-bridge --test --private-desktop bash $tmp/run.sh"; wait
}

# Drag and drop, in the same place. The mouse stays free, so OLE's part is played
# by wltest: it calls our drop target, and finds on the clipboard what a Linux
# application drags. dragon-drop is a small GTK program for either end of a drag.
drag() {
tmp=$all/drag; mkdir "$tmp"
p="$t --private"
command -v dragon-drop > /dev/null || { echo "skip  drag and drop: dragon-drop is not in PATH"; return; }
echo x > "$tmp/a b.txt"; echo x > "$tmp/c:d.txt"
cat > "$tmp/run.sh" <<'EOS'
cd "$1"
wait_for() { while [ ! -e "$1" ]; do sleep 0.05; done; }
dragon-drop -a "$1/a b.txt" "$1/c:d.txt" > /dev/null 2>&1 &
wait_for source-done; dragon-drop -t -p >> dropped 2>&1 &
wait_for target-done; kill %1 %2; foot sh -c 'cat > typed'
EOS
windows() { for _ in $(seq 60); do [ "$($p | grep -c client)" = "$1" ] && break; sleep 0.1; done; sleep 0.6; }
RUST_LOG=dwm_bridge=trace timeout 40 out/dwm-bridge --test --private-desktop --no-xwayland \
    bash "$tmp/run.sh" "$tmp" > "$tmp/log" 2>&1 &
unc="\\\\wsl.localhost\\$WSL_DISTRO_NAME"
windows 1
$p 0 pull 40 40; sleep 0.8
check "drag files to Windows" "$($p pastefiles)" \
    "$(printf '%s\n' "$tmp/a b.txt" "$tmp/c"$'\uf03a'"d.txt" | tr / '\\' | while IFS= read -r f; do printf '%s\n' "$unc$f"; done)"
check "drag has a picture" "$(grep -c 'StartDrag.*image: Some' "$tmp/log")" 1
touch "$tmp/source-done"; windows 2
# The new window is the upper one.
check "drag between Linux applications" "$($p 0 enter-drag 40 40; $p 0 drop 50 50)" $'accepted\naccepted'
sleep 0.4
check "files arrive" "$(cat "$tmp/dropped")" "$tmp/a b.txt"$'\n'"$tmp/c:d.txt"
$p copyfiles 'C:\Windows\win.ini' "$unc\\etc\\100% ž" '\\server\share\x'; : > "$tmp/dropped"
check "drag can leave" "$($p 0 enter-drag 40 40; $p 0 leave)" $'accepted\nrefused'
check "drag files from Windows" "$($p 0 enter-drag 40 40; $p 0 drop 50 50)" $'accepted\naccepted'
sleep 0.4
check "files from Windows arrive" "$(cat "$tmp/dropped")" "$drives/c/Windows/win.ini"$'\n/etc/100% ž'
$p copyfiles '\\server\share\x'
check "unreachable files are refused" "$($p 0 enter-drag 40 40; $p 0 leave)" $'refused\nrefused'
touch "$tmp/target-done"; windows 1; $p 0 focus
$p copy $'from Windows\r\n日本語 🐎'
check "drag text from Windows" "$($p 0 enter-drag 80 80; $p 0 drop 80 80)" $'accepted\naccepted'
sleep 0.3; $p 0 enter; sleep 0.3
check "text arrives" "$(cat "$tmp/typed")" $'from Windows\n日本語 🐎'
check "drag contents stay out of the log" "$(grep -c '日本語\|win.ini\|a b.txt' "$tmp/log")" 0
$p 0 close; wait
}

# Part of the test below. They only go to the notification center, without a sound, and wltest
# plays the user.
notifications() {
notify() { # replaced ID, summary, body, actions, number of hints, more hints...
    DBUS_SESSION_BUS_ADDRESS=$(cat "$tmp/bus") busctl --user call org.freedesktop.Notifications \
        /org/freedesktop/Notifications org.freedesktop.Notifications Notify 'susssasa{sv}i' "dwm-bridge test" "$1" "" "$2" "$3" \
        $4 "$5" desktop-entry s dwm-bridge-test "${@:6}" -- -1
}
signals() { grep -A2 "member=$1" "$tmp/signals" | grep -o 'uint32 .*\|string .*' | tr '\n' ' '; }
notify 0 'Hello <1>' '<b>bold</b> &amp; "ž"' '4 default Open yes _Yes' 2 image-data '(iiibiiay)' 1 1 3 false 8 3 3 255 0 0 > "$tmp/id1"
notify 0 Second "" 0 2 urgency y 2 > "$tmp/id2"; sleep 0.7
check "notifications get numbers" "$(cat "$tmp/id1" "$tmp/id2" | tr '\n' ' ')" 'u 1 u 2 '
$t toasts dwm-bridge-test > "$tmp/toasts"
check "Windows has them" "$(grep -c '<text>Hello &lt;1&gt;</text><text>bold &amp; "ž"</text><image .*content="_Yes"' "$tmp/toasts") $(grep -c '<text>Second</text>.*dismiss' "$tmp/toasts")" "1 1"
notify 2 Replaced "" 0 1 > /dev/null; sleep 0.5
check "one is replaced" "$($t toasts dwm-bridge-test | grep -o '^2 .*' | grep -o '<text>[^&]*</text>' | tr '\n' ' ')" '<text>Replaced</text> '
$t tray 0 toast 1; $t tray 0 toast -1 # no such notification
$t tray 1 toast 1; sleep 0.3
check "button of a notification" "$(signals ActionInvoked)$(signals NotificationClosed) $(signals ActivationToken | grep -c 'uint32 1 string "..')" \
    'uint32 1 string "yes" uint32 1 uint32 2  1'
DBUS_SESSION_BUS_ADDRESS=$(cat "$tmp/bus") busctl --user call org.freedesktop.Notifications /org/freedesktop/Notifications \
    org.freedesktop.Notifications CloseNotification u 2; sleep 0.5
check "application closes a notification" "$(signals NotificationClosed)$($t toasts dwm-bridge-test | wc -l)" 'uint32 1 uint32 2 uint32 2 uint32 3 0'
$t toasts dwm-bridge-test forget
}

# Icons in the notification area. They appear on the real taskbar for a moment, since
# there is no other, but get their clicks from wltest.
tray() {
tmp=$all/tray; mkdir "$tmp"
app=target/release/examples/tray-app
[ -x $app ] && command -v dbus-run-session > /dev/null || { echo "skip  notification area: no $app or dbus-run-session"; return; }
RUST_LOG=dwm_bridge=trace timeout 30 env -u DBUS_SESSION_BUS_ADDRESS dbus-run-session -- \
    out/dwm-bridge --test --no-xwayland --no-shared-memory bash -c \
    "echo \$DBUS_SESSION_BUS_ADDRESS > $tmp/bus; dbus-monitor \"interface='org.freedesktop.Notifications',type=signal\" > $tmp/signals & sleep 1; $app > $tmp/app & sleep 1.5; $app menu-only > $tmp/menu-only & cat $tmp/fifo; kill %2; sleep 1; cat $tmp/fifo; kill %3 %1" \
    > "$tmp/log" 2>&1 &
mkfifo "$tmp/fifo"
item() { grep -o 'm=TrayItem.*' "$tmp/log" | sed -n "$1p"; }
for _ in $(seq 60); do [ -n "$(item 2)" ] && break; sleep 0.1; done
id=$(item 1 | grep -o '[0-9]*' | head -1); id2=$(item 2 | grep -o '[0-9]*' | head -1)
sleep 0.3
check "notification icon" "$($t tray "$id" shown) $(item 1 | sed 's/id: [0-9]*/id: N/')" \
    'true m=TrayItem { id: N, tooltip: "Test", sizes: [16], symbolic: false }'
$t tray "$id" left; sleep 0.5; $t tray "$id" middle; sleep 0.3
check "clicks on it" "$(cat "$tmp/app")" $'registered\nactivate 100 200\nmiddle'
check "it changes" "$(item 3 | grep -o 'tooltip: "[^"]*"')" 'tooltip: "Changed"'
# Down to "More", into it, and choose what was filled in late.
$t tray "$id" right; sleep 0.6
for key in 40 40 39 13; do $t tray "$id" key $key; sleep 0.15; done; sleep 0.3
check "its menu" "$(tail -1 "$tmp/app")" 'clicked 21'
$t tray "$id2" left; sleep 0.6; $t tray "$id2" key 40; $t tray "$id2" key 13; sleep 0.4
check "icon with only a menu" "$(cat "$tmp/menu-only")" $'registered\nclicked 10'
command -v busctl > /dev/null && notifications || echo "skip  notifications: busctl is not in PATH"
echo > "$tmp/fifo"; sleep 0.6
check "it goes with the application" "$($t tray "$id" shown) $($t tray "$id2" shown)" 'false true'
echo > "$tmp/fifo"; wait
}

# The groups do not see each other's windows.
x_files() { ls -A /tmp/.X11-unix /tmp/.X*-lock 2>/dev/null | tr '\n' ' '; }
x_before=$(x_files)
group() { # number, tests...
    n=$1; shift
    for f; do case $wanted in *" $f "*) "$f" ;; esac; done > "$all/$n" 2>&1
}
wanted=" ${*:-visible_windows clipboard x11 drag tray} "
(group 1 visible_windows) &
(group 2 clipboard x11 drag) &
(group 3 tray) &
wait
{ cat "$all"/[123]
check "no leftovers" "$(ls -d /mnt/wslg/dwm-bridge-* 2>/dev/null | wc -l)" 0
check "X11 sockets and locks are gone" "$(x_files)" "$x_before"
} | tee "$all/result"
! grep -q "^FAIL\|timed out" "$all/result"
