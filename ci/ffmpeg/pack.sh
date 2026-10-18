#!/usr/bin/env bash
# Packs an ffmpeg bundle and its source for a release, and prints their
# lines for bundles.txt.
#
# Usage: ci/ffmpeg/pack.sh [--repo OWNER/NAME] [--bundle DIR] [--out DIR]
#   --repo OWNER/NAME  the public GitHub repository of the release, by
#                      default origin's
#   --bundle DIR       the bundle, by default ffmpeg-bundle/<target>
#   --out DIR          the archives' folder, by default target/ffmpeg-release
#
# The archives are assets of the release tagged ffmpeg-<bundle id>. The
# printed lines go into bundles.txt once that release is published.
#
# The source archive holds the tarballs in dl/ that the bundle was built
# from, and ci/ffmpeg/, whose build.sh --offline builds the bundle from
# them. Its root holds the configure line and the glue of fftools/, as
# ffmpeg's licence checklist asks.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/common.sh"

github_repo=
bundle=
out=
while [ $# -gt 0 ]; do
  case $1 in
    --repo|--bundle|--out)
      [ $# -ge 2 ] || die "$1 needs a value"
      case $1 in --repo) github_repo=$2 ;; --bundle) bundle=$2 ;; --out) out=$2 ;; esac
      shift ;;
    -h|--help) usage ;;
    *) die "unknown argument $1" ;;
  esac
  shift
done

read_pins
if [ -z "$github_repo" ]; then
  origin=$(git -C "$REPO" remote get-url origin 2>/dev/null) || die "no origin; give --repo"
  github_repo=${origin%/}
  github_repo=${github_repo%.git}
  case $github_repo in
    https://github.com/*|https://*@github.com/*) github_repo=${github_repo#*github.com/} ;;
    ssh://git@github.com/*) github_repo=${github_repo#ssh://git@github.com/} ;;
    git@github.com:*) github_repo=${github_repo#git@github.com:} ;;
    *) die "origin is not on GitHub; give --repo" ;;
  esac
fi
[[ $github_repo =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || die "$github_repo is not OWNER/NAME"

if [ -z "$bundle" ]; then
  read_host
  bundle=$REPO/ffmpeg-bundle/$target
fi
[ -d "$bundle" ] || die "$bundle is not a folder"
target=$(manifest_value target "$bundle")
holds_pinned_bundle "$bundle" || die "$bundle is not bundle $bundle_id, built from pins.txt's sources"
# A hosted bundle must run wherever remuxkit's own build does
case $target in
  *-linux-*)
    [ "$(manifest_value portable "$bundle")" = true ] \
      || die "$bundle is for its build machine only; build the hosted one with linux-docker.sh" ;;
  *-windows-*)
    [ "$(manifest_value crt "$bundle")" = mt ] || die "$bundle does not use the static C runtime" ;;
  *-darwin)
    [ "$(manifest_value macos_target "$bundle")" = "$MACOS_TARGET" ] \
      || die "$bundle is not built for macOS $MACOS_TARGET" ;;
esac
if git -C "$REPO" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  [ -z "$(git -C "$REPO" status --porcelain -- ci/ffmpeg)" ] \
    || die "ci/ffmpeg/ has uncommitted changes, which the source archive would hold"
else
  echo "pack.sh: $REPO is not a git checkout, so ci/ffmpeg/ goes into the source archive as it is" >&2
fi

out=${out:-$REPO/target/ffmpeg-release}
mkdir -p "$out" || die "cannot make $out"
out=$(cd "$out" && pwd) || die "cannot enter $out"
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT

# Every entry gets root as its owner and the bundle's build date as its
# time, in name order, so the same folder gives the same archive. Neither
# the packer's name nor the time of packing goes into it
built=$(manifest_value built "$bundle")
stamp=$(printf '%s' "$built" | tr -d -)0000
if tar --version 2>/dev/null | grep -q 'GNU tar'; then
  owner_options=(--owner=0 --group=0 --numeric-owner)
else
  owner_options=(--uid 0 --gid 0 --numeric-owner)
fi
# Writes the folder $folder of the staging folder into $archive, piped
# through $compress. The archive gets its name only once it is complete
archive_folder() {
  local folder=$1 archive=$2 compress=$3
  find "$staging/$folder" -exec touch -t "$stamp" {} +
  (cd "$staging" && find "$folder" | LC_ALL=C sort | tar "${owner_options[@]}" --no-recursion -T - -cf -) \
    | $compress > "$archive.part"
  mv "$archive.part" "$archive"
}

bundle_name=ffmpeg-bundle-$bundle_id-$target
mkdir "$staging/$bundle_name"
cp -R "$bundle/." "$staging/$bundle_name/"
archive_folder "$bundle_name" "$out/$bundle_name.tar.xz" "xz -T0"

source_name=ffmpeg-source-$bundle_id-$target
source=$staging/$source_name
mkdir -p "$source/ci/ffmpeg/dl"
(cd "$HERE" && tar --exclude=./dl --exclude=__pycache__ -cf - .) | (cd "$source/ci/ffmpeg" && tar -xf -)
manifest_value source "$bundle" | while read -r name version url hash tar_sha256; do
  file=$(dl_file "$name" "$version" "$url" "$hash")
  tarball_matches "$file" "$url" "$hash" "$tar_sha256" \
    || die "$file is missing or does not match its pin; build.sh fetches it"
  cp "$file" "$source/ci/ffmpeg/dl/"
done
cp -R "$HERE/fftools" "$source/fftools"
manifest_value configure "$bundle" > "$source/configure.txt"
cat > "$source/README.txt" <<EOF
The source of ffmpeg bundle $bundle_id for $target, which remuxkit's
binaries link.

ci/ffmpeg/dl/ holds the tarballs of ffmpeg and of every library the bundle
links, as ci/ffmpeg/pins.txt pins them. ci/ffmpeg/ holds the scripts that
build the bundle from them into ffmpeg-bundle/$target/. From this folder:

  Windows: ci\\ffmpeg\\msvc-env.bat --offline
  Linux:   ci/ffmpeg/linux-docker.sh --offline
  macOS:   bash ci/ffmpeg/build.sh --offline

ci/ffmpeg/build.sh names the tools each platform needs.

configure.txt holds the line ffmpeg was configured with. fftools/ holds
remuxkit's files that compile ffmpeg's fftools into the bundle: the two
renamed mains, a renamed copy of cmdutils and opt_common for ffprobe, and
remuxkit_run_tool, which runs either tool.
EOF
archive_folder "$source_name" "$out/$source_name.tar" cat

releases=https://github.com/$github_repo/releases/download/ffmpeg-$bundle_id
echo "$out/$bundle_name.tar.xz"
echo "$out/$source_name.tar"
echo "$bundle_id $target $releases/$bundle_name.tar.xz $(sha256 "$out/$bundle_name.tar.xz")"
echo "$bundle_id $target-source $releases/$source_name.tar $(sha256 "$out/$source_name.tar")"
