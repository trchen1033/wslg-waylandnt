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
  # WSL mounts it read-only, so it needs no journal, nor space to grow. The fixed ids
  # are for getting the same image from the same input.
  export SOURCE_DATE_EPOCH=1
  entries=$(tar -tf ${system-distro} | wc -l)
  make_image() { # size in blocks
    rm -f image
    mkfs.ext4 -q -b 4096 -m 0 -N $((entries + 100)) -O ^has_journal,^resize_inode \
      -U 57534c67-0000-4000-8000-000000000001 \
      -E root_owner=0:0,nodiscard,hash_seed=57534c67-0000-4000-8000-000000000002 \
      -d ${system-distro} image $(($1 * 4))k
  }

  # First with room for the archive, and to round up each file and folder to a block.
  # Then as small as possible: with the blocks which that has used, and a few to spare.
  # resize2fs -M cannot do that. It has to keep the number of inodes per block group, so
  # it needs as many groups as before if most inodes are in use.
  make_image $(($(stat -Lc %s ${system-distro}) / 4096 + entries))
  used=$(dumpe2fs -h image 2> /dev/null | awk '/^Block count:/ { n += $3 } /^Free blocks:/ { n -= $3 } END { print n }')
  make_image $((used + 64))
  e2fsck -fn image
  bash ${./vhd-footer.sh} $(stat -c %s image) >> image
  mv image $out
''
