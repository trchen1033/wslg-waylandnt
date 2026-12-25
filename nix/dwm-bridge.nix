# The compositor and its Windows side. The latter is linked by zig, like in
# dwm-bridge/build.sh.
{
  lib,
  stdenv,
  rust-bin,
  rustPlatform,
  zig,
  cargo-zigbuild,
  pkg-config,
  libxkbcommon,
  pipewire-wslg,
}:
let
  arch = stdenv.hostPlatform.uname.processor;
  rust = rust-bin.stable.latest.minimal.override {
    targets = [
      "${arch}-pc-windows-gnullvm"
      "${arch}-unknown-linux-musl"
    ];
  };
in
stdenv.mkDerivation {
  name = "dwm-bridge";
  src = lib.fileset.toSource {
    root = ../dwm-bridge;
    fileset = lib.fileset.unions [
      ../dwm-bridge/build.sh
      ../dwm-bridge/Cargo.toml
      ../dwm-bridge/Cargo.lock
      ../dwm-bridge/compositor
      ../dwm-bridge/host/Cargo.toml
      ../dwm-bridge/host/src
      ../dwm-bridge/host/lib/synchronization.def
      ../dwm-bridge/proto
      ../dwm-bridge/section-helper
    ];
  };
  cargoDeps = rustPlatform.importCargoLock { lockFile = ../dwm-bridge/Cargo.lock; };

  nativeBuildInputs = [
    rust
    rustPlatform.cargoSetupHook
    rustPlatform.bindgenHook
    zig
    cargo-zigbuild
    pkg-config
  ];
  buildInputs = [
    libxkbcommon
    pipewire-wslg
  ];

  # The programs find each other by being in the same folder.
  buildPhase = ''
    runHook preBuild
    export HOME=$TMPDIR
    patchShebangs build.sh
    ./build.sh
    runHook postBuild
  '';
  doCheck = true;
  checkPhase = ''
    runHook preCheck
    cargo test --release -p bridge-proto -p dwm-bridge
    runHook postCheck
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 -t $out/lib/dwm-bridge out/dwm-bridge out/section-helper out/wlhost.exe
    runHook postInstall
  '';
}
