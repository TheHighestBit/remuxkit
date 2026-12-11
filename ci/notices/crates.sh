#!/usr/bin/env bash
# Writes the Rust crates' part of the binaries' notices for a target into
# ci/notices/crates/<target>.txt. remuxkit-ffmpeg's build.rs reads that
# file. Run it before a release build, and again after Cargo.lock changes.
#
# Usage: ci/notices/crates.sh [--target TRIPLE]
#   --target TRIPLE  the binaries' target, by default this machine's
#
# It needs cargo-about 0.9:
#   cargo install cargo-about --version 0.9.3 --locked --features cli
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
INSTALL="cargo install cargo-about --version 0.9.3 --locked --features cli"

die() { echo "${0##*/}: $*" >&2; exit 1; }

# Prints the comment block at the top of this script, then exits
usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
  exit 0
}

target=
while [ $# -gt 0 ]; do
  case $1 in
    --target)
      [ $# -ge 2 ] || die "$1 needs a value"
      target=$2
      shift ;;
    -h|--help) usage ;;
    *) die "unknown argument $1" ;;
  esac
  shift
done

[ -n "$target" ] || target=$(rustc -vV | sed -n 's/^host: //p')
version=$(cargo about --version 2>/dev/null) || die "cargo-about is missing; $INSTALL"
case $version in
  "cargo-about 0.9."*) ;;
  *) die "this needs cargo-about 0.9, not $version; $INSTALL" ;;
esac

out=$HERE/crates/$target.txt
log=$(mktemp)
trap 'rm -f "$out.part" "$log"' EXIT
cd "$REPO"
# With --fail, cargo-about stops at a crate whose licence it cannot
# determine. It also stops at a crate that offers no licence about.toml
# accepts
cargo about generate --workspace --locked --fail --target "$target" \
  -c "$HERE/about.toml" -o "$out.part" "$HERE/about.hbs" 2> "$log" \
  || { cat "$log" >&2; die "cargo-about failed"; }
# A clarification whose file no longer matches its checksum only warns, and
# the crate then gets the canonical text without its copyright line
if grep -q 'failed to validate' "$log"; then
  grep 'failed to validate' "$log" >&2
  die "a file named in about.toml changed; give its clarification the file's new SHA-256"
fi
mv "$out.part" "$out"
echo "wrote $out"
