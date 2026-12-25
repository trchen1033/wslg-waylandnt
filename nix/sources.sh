#!/usr/bin/env bash
# sources.sh <file.tar.zst>: collects the source code and the patches of everything in
# the image, as the licenses of many of its programs ask for. Also nixpkgs, which has the
# build instructions. INDEX tells which source is for which package. Needs jq and zstd,
# and builds the image if that has not been done yet.
set -euo pipefail
output=$(realpath "$1")
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

image=$(nix build --no-link --print-out-paths .#system-distro)
nix-store -qR "$image" > "$tmp/closure"
nix derivation show -r .#system-distro > "$tmp/derivations"

# For every package in the image: files from this repository or nixpkgs, and inputs that
# were downloaded or are collections of downloaded Rust or Go packages. The format
# depends on the version of Nix.
jq -r --rawfile closure "$tmp/closure" '
    def full: if startswith("/") then . else "/nix/store/" + . end;
    (.derivations // .) | with_entries(.key |= full) as $all
    | ($closure | split("\n") | map({key: ., value: true}) | from_entries) as $in_image
    | [$all[] | select(any(.outputs[]; .path != null and $in_image[.path | full]))]
    # The programs of Docker are copied from its packages.
    | (.[], (.[] | select(.name | startswith("wslg-docker")) | (.inputs.drvs // .inputDrvs) | keys[] | $all[full]
        | select(.name | test("docker|moby"))))
    | .name as $package
    | (((.inputs.srcs // .inputSrcs // [])[] | full | [., .]),
       ((.inputs.drvs // .inputDrvs) | keys[] | full | . as $drv | $all[$drv]
        | select((.outputs.out // {} | has("hash")) or (.name | test("vendor|cargo-deps")))
        | [$drv, (.outputs.out.path // .env.out | full)]))
    | [$package, .[1], .[0]] | @tsv' "$tmp/derivations" | sort -u > "$tmp/index"

# Packages without any would be missed otherwise.
jq -r '(.derivations // .)[] | .name as $n | .outputs[] | select(.path != null)
    | "\(.path | if startswith("/") then . else "/nix/store/" + . end)\t\($n)"' "$tmp/derivations" |
    sort > "$tmp/names"
sort "$tmp/closure" | join -t $'\t' - "$tmp/names" | cut -f2 | sort -u > "$tmp/packages"

nixpkgs=$(nix flake archive --json | jq -r .inputs.nixpkgs.path)
printf 'nixpkgs\t%s\t%s\n' "$nixpkgs" "$nixpkgs" >> "$tmp/index"
cut -f3 "$tmp/index" | sort -u | xargs nix-store --realise > /dev/null
cut -f2 "$tmp/index" | sort -u > "$tmp/sources"
# Collections of packages are links to further paths.
grep vendor "$tmp/sources" | xargs -r nix-store -qR > "$tmp/vendored"
sort -u -o "$tmp/sources" "$tmp/sources" "$tmp/vendored"

mkdir "$tmp/top"
cut -f1,2 "$tmp/index" | sed 's,/nix/store/,sources/,' | column -t -s $'\t' > "$tmp/top/INDEX"
tar -cf - --sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner -P \
    --transform='s,^/nix/store/,sources/,S' -T "$tmp/sources" -C "$tmp/top" INDEX |
    zstd -q -T0 -10 -f -o "$output"
echo "$(wc -l < "$tmp/packages") packages, $(wc -l < "$tmp/sources") sources, $(du -h "$output" | cut -f1)"
# These should only be ones that are made here from others, or that generate files.
echo "only build scripts: $(grep -v '\.sh\s' "$tmp/index" | cut -f1 | sort -u | join -v1 "$tmp/packages" - | paste -sd' ')"
