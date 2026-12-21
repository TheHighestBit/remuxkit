#!/usr/bin/env bash
# Downloads the prebuilt ffmpeg bundle for this machine into
# ffmpeg-bundle/<target>. On Windows, run it from Git Bash.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/common.sh"

read_host
read_pins
out=$REPO/ffmpeg-bundle/$target
if holds_pinned_bundle "$out"; then
  echo "$out holds bundle $bundle_id already"
  exit 0
fi

read -r url expected_sha256 < <(awk -v id="$bundle_id" -v target="$target" \
  '$1 == id && $2 == target { print $3, $4 }' "$HERE/bundles.txt") \
  || die "bundles.txt lists no bundle $bundle_id for $target; build one with build.sh"

work=$(mktemp -d "$REPO/ffmpeg-bundle/.fetch.XXXXXX")
trap 'rm -rf "$work"' EXIT
curl -fL --retry 3 -o "$work/bundle.tar.xz" "$url"
[ "$(sha256 "$work/bundle.tar.xz")" = "$expected_sha256" ] \
  || die "the download does not have the SHA-256 in bundles.txt"

mkdir "$work/bundle"
# Without -m the files keep their old times, and Cargo misses the new bundle
tar -xmJf "$work/bundle.tar.xz" -C "$work/bundle" --strip-components=1
replace_bundle "$work/bundle" "$out"
echo "fetched bundle $bundle_id into $out"
