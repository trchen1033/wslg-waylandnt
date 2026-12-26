#!/bin/sh
# Runs this system distro in place of the one that is running, until the next
# `wsl --shutdown`. Changes no settings, and needs no administrator.
#
#   sh try.sh [--check] [--yes] [IMAGE]
#
# IMAGE is system_arm64.vhd or system_x64.vhd, by default the one next to this script.
# --check only tells whether it would work.
set -eu

fail() { echo "try: $*" >&2; exit 1; }

check_only= yes= image=
for arg; do
    case $arg in
        --check) check_only=1 ;;
        --yes | -y) yes=1 ;;
        -*) fail "unknown option $arg" ;;
        *) image=$arg ;;
    esac
done
[ -n "${WSL_DISTRO_NAME:-}" ] || fail 'run this in a WSL distribution'
if [ -z "$image" ]; then
    case $(uname -m) in aarch64) arch=arm64 ;; *) arch=x64 ;; esac
    image=$(dirname "$0")/system_$arch.vhd
fi
[ -f "$image" ] || fail "there is no image $image"
image=$(realpath "$image")
# As the system distro sees it.
case $image in
    /mnt/?/*) ;;
    *) image=/mnt/wslg/distro$image ;;
esac

wsl=$(command -v wsl.exe) || wsl=$(wslpath -u 'C:\Windows\System32\wsl.exe')

# In a mount namespace of its own. What it mounts disappears together with the last
# process in there, except for what goes to /mnt/wslg, which all namespaces share.
in_system_distro() { # check|run
    {
        echo "cat > /wslg-try.sh <<'END'"
        printf "mode=%s image='%s'\n" "$1" "$(printf %s "$image" | sed "s/'/'\\\\''/g")"
        cat <<'EOF'
main() {
    set -eu
    fail() { echo "try: $*" >&2; exit 1; }
    [ -r "$image" ] || fail "the system distro cannot see $image. Put the image on drive C."
    # WSL has set its environment, and does so only once. Keep it for another try.
    environ=/wslg-try.environ
    if old=$(pgrep -o -x WSLGd); then
        cat "/proc/$old/environ" > $environ
    elif [ ! -s $environ ]; then
        fail 'WSLg is not running. Is guiApplications off in .wslconfig?'
    fi
    tr '\0' '\n' < $environ | grep -q '^WSL2_USER_PROFILE=' || fail 'a newer WSL is needed, see `wsl --update`'

    # The upper folder of an overlay cannot be on another overlay, such as the root.
    dir=/wslg-try root=/wslg-try/root
    mount --make-private /
    mkdir -p $dir
    mount -t tmpfs none $dir
    mkdir $dir/image $dir/upper $dir/work $root
    mount -t ext4 -o loop,ro "$image" $dir/image || fail "cannot mount $image"
    mount -t overlay -o lowerdir=$dir/image,upperdir=$dir/upper,workdir=$dir/work none $root
    # Not private, or the user distro would not see the sockets.
    for path in /dev /proc /sys /mnt /run /tmp /usr/lib/wsl; do
        mkdir -p $root$path
        mount --rbind $path $root$path
    done
    touch $root/init
    mount --bind /init $root/init
    ln -sf /init $root/usr/bin/wslinfo
    ln -sf /init $root/usr/bin/wslpath
    [ ! -e /etc/resolv.conf ] || cp -L /etc/resolv.conf $root/etc/resolv.conf

    [ ! -e /etc/localtime ] || cp -P /etc/localtime $root/etc/localtime

    # start PREFIX PROGRAM [ARGUMENT]: in the image, with the environment from WSL. That has
    # no PATH, without which `env` may not find `chroot`.
    start() {
        xargs -0 -a $environ sh -c '
            prefix=$1 program=$2 argument=$3
            shift 3
            exec $prefix env -i "$@" PATH="$PATH" chroot /wslg-try/root $program $argument
        ' sh "$1" "$2" "${3:-}"
    }
    start '' /usr/lib/dwm-bridge/dwm-bridge --help > /dev/null || fail 'the programs in the image do not run here'
    [ -n "$(chroot $root /usr/bin/wslinfo --vm-id)" ] || fail 'a newer WSL is needed, see `wsl --update`'
    [ $mode = run ] || return 0

    # WSLGd first, as it would start the others again.
    descendants() { for child in $(pgrep -P "$1"); do echo "$child"; descendants "$child"; done; }
    if [ -n "$old" ]; then
        others=$(descendants "$old")
        kill -KILL "$old"
        kill $others 2> /dev/null || :
        for _ in $(seq 30); do
            kill -0 $others 2> /dev/null || break
            sleep 0.1
        done
        kill -KILL $others 2> /dev/null || :
    fi

    x11=/mnt/wslg/.X11-unix/X0 runtime=/mnt/wslg/runtime-dir
    # WSL has mounted the socket onto itself, to protect it.
    while umount -l $x11 2> /dev/null; do :; done
    rm -f $x11 $runtime/wayland-0 $runtime/wayland-0.lock $runtime/pipewire-0* /mnt/wslg/PulseServer
    log=/mnt/wslg/stderr.log
    lines=$(cat $log 2> /dev/null | wc -l)
    start 'setsid -f' /usr/bin/WSLGd
    for _ in $(seq 200); do
        [ -S $x11 ] && [ -S $runtime/wayland-0 ] && [ -S /mnt/wslg/PulseServer ] && return 0
        sleep 0.1
    done
    tail -n +$((lines + 1)) $log >&2 || :
    fail 'it did not start. `wsl --shutdown` returns to the installed WSLg.'
}
main
END
# In a session of its own and with its output in a file: the terminal can be one of the
# applications that close, and this must still go on to start the new WSLGd.
setsid sh /wslg-try.sh < /dev/null > /wslg-try.log 2>&1 &
status=0
wait $! || status=$?
cat /wslg-try.log >&2
exit $status
EOF
    } | "$wsl" -d "$WSL_DISTRO_NAME" --system -u root --cd / --exec /usr/bin/unshare -m --propagation unchanged /bin/sh
}

in_system_distro check || fail 'nothing was changed'
if [ -n "$check_only" ]; then
    echo 'It should work.'
    exit
fi
if [ -z "$yes" ]; then
    printf 'This closes all Linux GUI applications, also this terminal if it is one. Continue? [y/N] '
    read -r answer || answer=
    case $answer in [yY]*) ;; *) echo 'Nothing was changed.'; exit ;; esac
fi
in_system_distro run
[ -S /tmp/.X11-unix/X0 ] || echo 'try: X11 applications will not work, as their socket is missing here.' >&2
grep '^WSLg:' /mnt/wslg/versions.txt || :
echo 'It is running. Start any GUI application to try it.'
echo '`wsl --shutdown` returns to the installed WSLg.'
