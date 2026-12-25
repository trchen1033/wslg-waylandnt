# Without the window frames for when all of X11 is in one window, which bring in GTK,
# and with the driver that the GLX extension needs. nixpkgs looks for that in /run,
# which WSL mounts over.
{
  lib,
  makeWrapper,
  mesa-wslg,
  xwayland,
}:
(xwayland.override { libdecor = null; }).overrideAttrs (old: {
  nativeBuildInputs = old.nativeBuildInputs ++ [ makeWrapper ];
  buildInputs = lib.filter (input: input != null) old.buildInputs;
  mesonFlags = old.mesonFlags ++ [ (lib.mesonBool "libdecor" false) ];
  postFixup = (old.postFixup or "") + ''
    wrapProgram $out/bin/Xwayland --set LIBGL_DRIVERS_PATH ${mesa-wslg}/lib/dri
  '';
})
