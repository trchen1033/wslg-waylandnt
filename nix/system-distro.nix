# The root file system of the system distro, as a tar archive.
#
# This is not NixOS: /init of WSL starts everything, and there is no systemd. WSL
# doesn't only run WSLg in it, though. The virtual machine itself starts from this
# image, and uses its tools for all distributions: to format, check, resize, import
# and export them, for the clock, and for the network. It expects those at fixed
# paths, which are listed in wslPaths.
#
# WSL containers (wslc) need Docker in their image. They always use the system.vhd
# in the folder of WSL though, and ignore systemDistro in .wslconfig. So Docker is
# only of use if this image replaces that file. Set containers to false to save
# almost half of the size.
{
  lib,
  runCommand,
  writeText,
  closureInfo,
  fakeroot,
  glibcLocales,
  stdenv,
  revision,
  date,
  containers ? true,

  bashInteractive,
  busybox,
  cacert,
  chrony,
  containerd,
  coreutils,
  dhcpcd,
  e2fsprogs,
  gnugrep,
  gnused,
  gnutar,
  gzip,
  iana-etc,
  iproute2,
  iptables,
  kmod,
  libarchive,
  ncurses,
  nftables,
  procps,
  runc,
  shadow,
  tzdata,
  util-linux,
  xcursor-themes,
  xset,

  docker-wslg,
  dwm-bridge,
  pipewire-wslg,
  wireplumber-wslg,
  wslgd,
  xwayland-satellite-wslg,
}:
let
  # Linked into /usr/bin. The first one wins.
  programs = [
    wslgd
    pipewire-wslg
    wireplumber-wslg
    xwayland-satellite-wslg
    xset

    # Used by WSL
    bashInteractive
    chrony
    dhcpcd
    e2fsprogs
    kmod
    libarchive
    nftables
    shadow
    util-linux
  ]
  ++ lib.optionals containers [
    containerd
    docker-wslg
    iptables
    runc
  ]
  ++ [
    # For people who look around with "wsl --system"
    coreutils
    gnugrep
    gnused
    gnutar
    gzip
    iproute2
    procps
    # Everything else
    busybox
  ];

  # What WSL and WSLGd run, from the source code of WSL 3.0.5. If one is missing,
  # then it may be that no distribution can start any more.
  wslPaths = [
    "/bin/login"
    "/bin/mount"
    "/bin/sh"
    "/sbin/agetty"
    "/sbin/chronyd"
    "/sbin/modprobe"
    "/usr/bin/WSLGd"
    "/usr/bin/bsdtar"
    "/usr/bin/nft"
    "/usr/bin/pipewire"
    "/usr/bin/pipewire-pulse"
    "/usr/bin/setsid"
    "/usr/bin/sh"
    "/usr/bin/wireplumber"
    "/usr/bin/xset"
    "/usr/bin/xwayland-satellite"
    "/usr/lib/dwm-bridge/dwm-bridge"
    "/usr/sbin/blkid"
    "/usr/sbin/dhcpcd"
    "/usr/sbin/e2fsck"
    "/usr/sbin/mkfs.ext4"
    "/usr/sbin/mkswap"
    "/usr/sbin/resize2fs"
    "/usr/sbin/swapon"
  ]
  ++ lib.optionals containers [
    "/bin/rmdir"
    "/usr/bin/containerd"
    "/usr/bin/containerd-shim-runc-v2"
    "/usr/bin/docker"
    "/usr/bin/docker-proxy"
    "/usr/bin/dockerd"
    "/usr/bin/runc"
    "/usr/sbin/iptables"
  ];

  release = (lib.importTOML ../WSLGd/Cargo.toml).package.version;
  version =
    assert release == (lib.importTOML ../dwm-bridge/Cargo.toml).workspace.package.version;
    "${release}-${lib.substring 0 8 date}-${lib.substring 0 7 revision}";

  etc = {
    "wsl.conf" = ../config/wsl.conf;
    "pipewire" = ../config/pipewire;
    "wireplumber/wireplumber.conf.d" = ../config/wireplumber;

    "versions.txt" = writeText "versions.txt" ''
      WSLg: ${version}
      Architecture: ${stdenv.hostPlatform.uname.processor}
      OS: nixpkgs ${lib.version}

      wslg:            ${revision}
      pipewire:        ${pipewire-wslg.version}
      wireplumber:     ${wireplumber-wslg.version}
    '';
    "os-release" = writeText "os-release" ''
      NAME="WSLg system distro"
      PRETTY_NAME="WSLg system distro ${version}"
      ID=wslg
      VERSION_ID="${version}"
    '';

    "passwd" = writeText "passwd" ''
      root:x:0:0:root:/root:/bin/bash
      chrony:x:999:103::/var/lib/chrony:/bin/false
      dhcpcd:x:998:102::/var/lib/dhcpcd:/bin/false
      wslg:x:1000:1000::/home/wslg:/bin/bash
      nobody:x:65534:65534::/dev/null:/bin/false
    '';
    "group" = writeText "group" ''
      root:x:0:
      tty:x:5:
      disk:x:8:
      dialout:x:10:
      audio:x:11:
      video:x:12:
      input:x:24:
      render:x:31:
      kvm:x:32:
      users:x:100:
      dhcpcd:x:102:
      chrony:x:103:
      docker:x:104:
      wslg:x:1000:
      nobody:x:65534:
    '';
    # Only for the debug shell of WSL, which logs in without a password.
    "pam.d/login" = writeText "login" ''
      auth     sufficient pam_rootok.so
      auth     required   pam_deny.so
      account  required   pam_permit.so
      session  required   pam_permit.so
      password required   pam_deny.so
    '';
    "pam.d/other" = writeText "other" ''
      auth     required pam_deny.so
      account  required pam_deny.so
      session  required pam_deny.so
      password required pam_deny.so
    '';
    "login.defs" = writeText "login.defs" ''
      ENV_PATH   PATH=/usr/bin
      ENV_SUPATH PATH=/usr/bin
    '';
    "shells" = writeText "shells" "/bin/sh\n/bin/bash\n";
    "nsswitch.conf" = writeText "nsswitch.conf" ''
      passwd: files
      group:  files
      hosts:  files dns
    '';
    "protocols" = "${iana-etc}/etc/protocols";
    "services" = "${iana-etc}/etc/services";
    "ssl/certs/ca-certificates.crt" = "${cacert}/etc/ssl/certs/ca-bundle.crt";
  };

  locales = glibcLocales.override {
    allLocales = false;
    # WSL sets this one, for the file names in archives.
    locales = [
      "C.UTF-8/UTF-8"
      "en_US.UTF-8/UTF-8"
    ];
  };

  # Real folders wherever WSL puts or mounts something. The rest are links.
  root = runCommand "wslg-root" { } ''
    mkdir -p $out/{dev,etc,home/wslg,mnt,proc,root,run,srv,sys,tmp}
    mkdir -p $out/usr/{bin,src,lib/modules,lib/wsl/lib,lib/wsl/drivers,share/doc}
    mkdir -p $out/var/{cache,log/chrony,tmp,lib/chrony,lib/dhcpcd}
    ln -s usr/bin $out/bin
    ln -s usr/bin $out/sbin
    ln -s usr/lib $out/lib
    ln -s bin $out/usr/sbin
    ln -s ../run $out/var/run
    ln -s ../run/lock $out/var/lock

    for package in ${lib.escapeShellArgs (map lib.getBin programs)}; do
      for program in $package/bin/* $package/sbin/*; do
        name=''${program##*/}
        if [ -x "$program" ] && [ ! -d "$program" ] && [ ! -L "$out/usr/bin/$name" ]; then
          ln -s "$program" "$out/usr/bin/$name"
        fi
      done
    done

    ln -s ${dwm-bridge}/lib/dwm-bridge $out/usr/lib/dwm-bridge
    mkdir -p $out/usr/lib/locale
    ln -s ${locales}/lib/locale/locale-archive $out/usr/lib/locale/
    ln -s ${tzdata}/share/zoneinfo $out/usr/share/zoneinfo
    ln -s ${ncurses}/share/terminfo $out/usr/share/terminfo
    ln -s ${xcursor-themes}/share/icons $out/usr/share/icons

    # Seen from the other distributions as /mnt/wslg/doc, where links to the store
    # would lead nowhere.
    cp -r --no-preserve=mode ${pipewire-wslg}/share/doc/pipewire $out/usr/share/doc/
    install -Dm644 ${../LICENSE} $out/usr/share/doc/wslg/LICENSE
    install -Dm644 ${wireplumber-wslg.src}/LICENSE $out/usr/share/doc/wireplumber/LICENSE
    install -Dm644 ${xwayland-satellite-wslg.src}/LICENSE $out/usr/share/doc/xwayland-satellite/LICENSE

    ${lib.concatStrings (
      lib.mapAttrsToList (name: source: ''
        mkdir -p "$(dirname "$out/etc/${name}")"
        cp -r --no-preserve=mode ${source} "$out/etc/${name}"
      '') etc
    )}

    for path in ${lib.escapeShellArgs wslPaths}; do
      if [ ! -x "$out$path" ]; then
        echo "error: $path is missing. WSL needs it." >&2
        exit 1
      fi
    done
  '';
in
runCommand "wslg-system-distro.tar"
  {
    nativeBuildInputs = [ fakeroot ];
    closure = closureInfo { rootPaths = [ root ]; };
    passthru = { inherit root release; };
  }
  ''
    mkdir -p root/nix/store
    cp -r --no-preserve=ownership ${root}/. root
    chmod -R u+w root
    # Not needed by itself, only what it refers to.
    grep -vx ${root} $closure/store-paths > paths

    fakeroot bash -e <<'EOF'
    chown -R 0:0 root
    chown -R 1000:1000 root/home/wslg
    chown -R 999:103 root/var/lib/chrony root/var/log/chrony
    chmod 700 root/root root/home/wslg
    chmod 1777 root/tmp root/var/tmp
    tar -cf $out --sort=name --mtime=@1 --numeric-owner -C root .
    tar -rf $out --sort=name --mtime=@1 --numeric-owner --owner=0 --group=0 \
      --hard-dereference -P --transform='s,^/,./,S' -T paths
    EOF
  ''
