#!/usr/bin/env bash
# Builds the Linux compositor, the section helper and the Windows host into ./out.
# Rust comes from rustup, and the other tools from nix where that is installed.
# ../nix/dwm-bridge.nix provides everything itself.
set -euo pipefail
cd "$(dirname "$0")"

if [ -z "${DWM_BRIDGE_ENV:-}${NIX_BUILD_TOP:-}" ] && command -v nix-shell > /dev/null; then
    export DWM_BRIDGE_ENV=1
    exec nix-shell --quiet --run "./build.sh ${*@Q}" shell.nix
fi

arch=$(uname -m)
case $arch in
    aarch64) machine=arm64 ;;
    x86_64)  machine=i386:x86-64 ;;
    *) echo "unsupported architecture $arch" >&2; exit 1 ;;
esac
win=$arch-pc-windows-gnullvm
musl=$arch-unknown-linux-musl
if command -v rustup > /dev/null; then
    rustup target add "$win" "$musl"
fi

# zig does not ship this one import library.
zig dlltool -m "$machine" -d host/lib/synchronization.def -l host/lib/libsynchronization.a

RUSTFLAGS="-L $PWD/host/lib -C link-arg=-lunwind" \
    cargo zigbuild --release --target "$win" -p wlhost
mkdir -p out
install -m755 "target/$win/release/wlhost.exe" "target/$win/release/wltest.exe" out/
if [ "${1:-}" = host ]; then exit; fi
RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static" \
    cargo build --release --target "$musl" -p section-helper
cargo build --release -p dwm-bridge --bins --examples

install -m755 target/release/dwm-bridge "target/$musl/release/section-helper" out/
ls -lh out
