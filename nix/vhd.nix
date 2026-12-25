# The disk image that WSL boots, from the tar archive.
{
  runCommand,
  stdenv,
  e2fsprogs,
  system-distro,
}:
let
  arch = if stdenv.hostPlatform.isAarch64 then "arm64" else "x64";
in
runCommand "system_${arch}.vhd" {
  nativeBuildInputs = [ e2fsprogs ];
  passthru = { inherit (system-distro) release; };
} ''
  # As large as the archive, which has more overhead than ext4. If that is ever not
  # enough, then mkfs.ext4 fails.
  size=$(($(stat -Lc %s ${system-distro}) / 4096 * 4096))
  inodes=$(($(tar -tf ${system-distro} | wc -l) + 100))

  # WSL mounts it read-only, so it needs no journal, nor space to grow. The fixed ids
  # are for getting the same image from the same input.
  export SOURCE_DATE_EPOCH=1
  mkfs.ext4 -q -b 4096 -m 0 -N $inodes -O ^has_journal,^resize_inode \
    -U 57534c67-0000-4000-8000-000000000001 \
    -E root_owner=0:0,nodiscard,hash_seed=57534c67-0000-4000-8000-000000000002 \
    -d ${system-distro} image $((size / 1024))k
  e2fsck -fn image
  bash ${./vhd-footer.sh} $size >> image
  mv image $out
''
