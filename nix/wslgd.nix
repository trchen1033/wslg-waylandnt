{ lib, rustPlatform }:
rustPlatform.buildRustPackage {
  name = "wslgd";
  src = lib.fileset.toSource {
    root = ../WSLGd;
    fileset = lib.fileset.unions [
      ../WSLGd/Cargo.toml
      ../WSLGd/Cargo.lock
      ../WSLGd/src
    ];
  };
  cargoLock.lockFile = ../WSLGd/Cargo.lock;
}
