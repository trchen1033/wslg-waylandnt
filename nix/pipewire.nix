# PipeWire with only what WSLg uses. The one of nixpkgs brings in Bluetooth,
# cameras, video codecs and so on, which cannot be of any use here.
{
  stdenv,
  pipewire,
  meson,
  ninja,
  pkg-config,
  python3,
  glib,
  dbus,
}:
stdenv.mkDerivation {
  pname = "pipewire-wslg";
  inherit (pipewire) version src;

  outputs = [
    "out"
    "dev"
  ];

  nativeBuildInputs = [
    meson
    ninja
    pkg-config
    python3
    glib
  ];
  buildInputs = [ dbus ];

  mesonAutoFeatures = "disabled";
  mesonFlags = [
    "--sysconfdir=/etc"
    "-Dspa-plugins=enabled"
    "-Dsupport=enabled"
    "-Daudioconvert=enabled"
    "-Dpipewire-jack=disabled"
    "-Dpipewire-v4l2=disabled"
    "-Dsession-managers=[]"
    # Would go to /etc/security. WSLGd sets the limits itself.
    "-Drlimits-install=false"
  ];

  postInstall = ''
    install -Dm644 -t $out/share/doc/pipewire ../COPYING ../LICENSE
  '';
}
