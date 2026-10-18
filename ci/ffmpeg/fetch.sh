#!/usr/bin/env bash
# Fetches the prebuilt ffmpeg bundle for the bundle id in pins.txt and a
# target. bundles.txt names its URL and SHA-256.
#
# Usage: ci/ffmpeg/fetch.sh [--target TRIPLE] [--out DIR]
#   --target TRIPLE  the bundle's target, by default this machine's
#   --out DIR        the bundle, by default REMUXKIT_FFMPEG_DIR or
#                    ffmpeg-bundle/<target>
#
# On Windows, run it from Git Bash. When bundles.txt lists no bundle for
# the pinned id, build one with build.sh.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/common.sh"

target=
out=
while [ $# -gt 0 ]; do
  case $1 in
    --target|--out)
      [ $# -ge 2 ] || die "$1 needs a value"
      case $1 in --target) target=$2 ;; --out) out=$2 ;; esac
      shift ;;
    -h|--help) usage ;;
    *) die "unknown argument $1" ;;
  esac
  shift
done

read_pins
[ -n "$target" ] || read_host
# build.rs reads a relative REMUXKIT_FFMPEG_DIR from the repository's root
if [ -z "$out" ] && [ -n "${REMUXKIT_FFMPEG_DIR:-}" ]; then
  case $REMUXKIT_FFMPEG_DIR in
    /*|?:*) out=$REMUXKIT_FFMPEG_DIR ;;
    *) out=$REPO/$REMUXKIT_FFMPEG_DIR ;;
  esac
fi
out=$(bundle_folder_to_replace "${out:-$REPO/ffmpeg-bundle/$target}")
if holds_pinned_bundle "$out"; then
  echo "$out holds bundle $bundle_id already"
  exit 0
fi

listed() { tr -d '\r' < "$HERE/bundles.txt" | awk -v id="$bundle_id" -v name="$1" '$1 == id && $2 == name'; }
line=$(listed "$target")
[ -n "$line" ] || die "bundles.txt lists no bundle $bundle_id for $target; build one with build.sh"
[ "$(printf '%s\n' "$line" | wc -l)" -eq 1 ] || die "bundles.txt lists bundle $bundle_id for $target twice"
read -r _ _ url expected_sha256 rest <<< "$line"
[ -n "$expected_sha256" ] && [ -z "$rest" ] || die "bundles.txt has a malformed line for $bundle_id $target"
# A hosted bundle is GPL object code. Its source is hosted beside it
[ -n "$(listed "$target-source")" ] || die "bundles.txt lists no source of bundle $bundle_id for $target"

# Inside the bundle's parent, so the bundle moves into place without a copy
work=$(mktemp -d "$(dirname "$out")/.fetch.XXXXXX")
trap 'rm -rf "$work"' EXIT
echo "fetching $url"
curl -fL --retry 3 -A remuxkit-build -o "$work/bundle.tar.xz" "$url" || die "the download failed"
actual_sha256=$(sha256 "$work/bundle.tar.xz")
[ "$actual_sha256" = "$expected_sha256" ] \
  || die "the download's SHA-256 is $actual_sha256, but bundles.txt names $expected_sha256"

mkdir "$work/bundle"
# -m gives every file the time of the fetch. build.rs watches the manifest
# and link.txt by their times
tar -xmJf "$work/bundle.tar.xz" -C "$work/bundle" --strip-components=1 --no-same-owner \
  || die "the archive does not unpack"
holds_pinned_bundle "$work/bundle" || die "the archive holds a bundle other than $bundle_id for $target"
replace_bundle "$work/bundle" "$out"
echo "fetched bundle $bundle_id into $out"
