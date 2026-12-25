{ pkgs ? import (builtins.getFlake "nixpkgs") { } }:
pkgs.mkShell {
  packages = with pkgs; [ zig cargo-zigbuild pkg-config libxkbcommon pipewire rustPlatform.bindgenHook ];
}
