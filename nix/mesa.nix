# The part of Mesa that tells Xwayland which formats OpenGL can use. Applications
# bring their own Mesa, which does the actual rendering, on the GPU.
{
  stdenv,
  mesa,
  meson,
  ninja,
  pkg-config,
  bison,
  flex,
  python3Packages,
  expat,
  libdrm,
  libgbm,
  libglvnd,
  libx11,
  libxcb,
  libxext,
  libxfixes,
  libxrandr,
  libxshmfence,
  libxxf86vm,
  xorgproto,
  zlib,
}:
stdenv.mkDerivation {
  pname = "mesa-wslg";
  inherit (mesa) version src;

  # Xwayland has no GPU here, so this is a fixed list. Add formats with multisampling,
  # which some applications insist on. It does no harm to list too many: Mesa in the
  # application asks D3D12, and leaves out what that doesn't have.
  patches = [ ./mesa-multisample.patch ];
  postPatch = "patchShebangs .";

  nativeBuildInputs = [
    meson
    ninja
    pkg-config
    bison
    flex
    python3Packages.python
    python3Packages.mako
    python3Packages.packaging
    python3Packages.pyyaml
  ];
  buildInputs = [
    expat
    libdrm
    libgbm
    libglvnd
    libx11
    libxcb
    libxext
    libxfixes
    libxrandr
    libxshmfence
    libxxf86vm
    xorgproto
    zlib
  ];

  mesonAutoFeatures = "disabled";
  mesonFlags = [
    "-Dplatforms=x11"
    "-Dglx=dri"
    "-Degl=disabled"
    "-Dglvnd=enabled"
    "-Dgbm=enabled"
    "-Dlibgbm-external=true"
    # Not used, but there has to be one.
    "-Dgallium-drivers=softpipe"
    "-Dvulkan-drivers="
    "-Dvulkan-layers="
    "-Dvideo-codecs="
    "-Dllvm=disabled"
  ];

  installPhase = ''
    runHook preInstall
    install -Dm755 src/gallium/targets/dril/libdril_dri.so $out/lib/dri/swrast_dri.so
    runHook postInstall
  '';
}
