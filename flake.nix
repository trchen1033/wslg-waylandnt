{
  description = "wslg-waylandnt, a system distro for WSLg on top of DWM";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Rust with the standard library for the Windows targets, which nixpkgs lacks.
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs [ "aarch64-linux" "x86_64-linux" ] (
          system: f (nixpkgs.legacyPackages.${system}.extend rust-overlay.overlays.default)
        );
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          scope = pkgs.lib.makeScope pkgs.newScope (s: {
            pipewire-wslg = s.callPackage ./nix/pipewire.nix { };
            wireplumber-wslg = pkgs.wireplumber.override { pipewire = s.pipewire-wslg; };
            mesa-wslg = s.callPackage ./nix/mesa.nix { };
            xwayland-wslg = s.callPackage ./nix/xwayland.nix { };
            xwayland-satellite-wslg = s.callPackage ./nix/xwayland-satellite.nix { };
            docker-wslg = s.callPackage ./nix/docker.nix { };
            dwm-bridge = s.callPackage ./nix/dwm-bridge.nix { };
            wslgd = s.callPackage ./nix/wslgd.nix { };
            system-distro = s.callPackage ./nix/system-distro.nix {
              revision = self.rev or self.dirtyRev or "unknown";
              date = self.lastModifiedDate;
            };
            vhd = s.callPackage ./nix/vhd.nix { };
            try = s.callPackage ./nix/try.nix { };
          });
        in
        {
          inherit (scope)
            dwm-bridge
            wslgd
            system-distro
            vhd
            try
            ;
          default = scope.vhd;
        }
      );
    };
}
