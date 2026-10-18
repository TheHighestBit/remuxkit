# The functions and globals that build.sh, fetch.sh and pack.sh share.
# Each sets HERE to this folder before it sources this file. Sourcing it
# only defines them; read_host and read_pins look at the machine and
# pins.txt once a script has read its arguments.

REPO=$(cd "$HERE/../.." && pwd)
DL=$HERE/dl
MACOS_TARGET=11.0

die() { echo "${0##*/}: $*" >&2; exit 1; }

# Prints the comment block at the top of the running script, then exits
usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
  exit 0
}

# macOS has shasum, not sha256sum
if command -v sha256sum >/dev/null; then
  sha256() { sha256sum "$@" | cut -d' ' -f1; }
else
  sha256() { shasum -a 256 "$@" | cut -d' ' -f1; }
fi

# Sets platform, and target to the target triple of its bundle
read_host() {
  case $(uname -s) in
    MSYS_NT*|MINGW*) platform=windows; target=x86_64-pc-windows-msvc ;;
    Linux) platform=linux; target=x86_64-unknown-linux-gnu ;;
    Darwin) platform=macos; target=aarch64-apple-darwin ;;
    *) die "no bundle for $(uname -s)" ;;
  esac
  case $platform-$(uname -m) in
    windows-x86_64|linux-x86_64|macos-arm64) ;;
    *) die "no $platform bundle for $(uname -m)" ;;
  esac
}

# Sets pins to pins.txt without comments, blank lines or carriage returns,
# and bundle_id to its bundle id. Stops at a malformed line
read_pins() {
  local bad
  pins=$(tr -d '\r' < "$HERE/pins.txt" | grep -v -e '^#' -e '^[[:space:]]*$')
  bundle_id=$(printf '%s\n' "$pins" | awk '$1 == "bundle" { print $2 }')
  [ -n "$bundle_id" ] || die "pins.txt names no bundle id"
  bad=$(printf '%s\n' "$pins" | awk '$1 != "bundle" && !(($3 ~ /^git\+/ && NF == 5) || ($3 !~ /^git\+/ && NF == 4)) { print $1 }')
  [ -z "$bad" ] || die "pins.txt has malformed lines for:" $bad
}

pin_line() { printf '%s\n' "$pins" | awk -v n="$1" '$1 == n'; }

# Field $2 of the pins.txt line of the source $1
pin() {
  local value
  value=$(pin_line "$1" | awk -v f="$2" '{ print $f }')
  [ -n "$value" ] || die "pins.txt has no $1"
  printf '%s\n' "$value"
}

# The tarball of a source in dl/, from the fields of its pins.txt line
dl_file() {
  local name=$1 version=$2 url=$3 hash=$4
  case $url in
    git+*) printf '%s\n' "$DL/$name-$version-${hash:0:12}.tar.gz" ;;
    *) printf '%s\n' "$DL/${url##*/}" ;;
  esac
}

# Whether a tarball is the archive of a pinned commit. git archive writes
# the commit id into the tar's header. pins.txt pins the SHA-256 of the tar
# before gzip
git_archive_matches() {
  local file=$1 commit=$2 tar_sha256=$3
  [ "$(gzip -dc "$file" 2>/dev/null | git get-tar-commit-id)" = "$commit" ] &&
    [ "$(gzip -dc "$file" | sha256 -)" = "$tar_sha256" ]
}

# Whether a tarball matches the pin of its source
tarball_matches() {
  local file=$1 url=$2 hash=$3 tar_sha256=$4
  case $url in
    git+*) git_archive_matches "$file" "$hash" "$tar_sha256" ;;
    *) [ "$(sha256 "$file")" = "$hash" ] ;;
  esac
}

# The value of the manifest's key=value line for $key. Empty when $folder
# holds no manifest
manifest_value() {
  local key=$1 folder=$2
  [ -f "$folder/manifest.txt" ] || return 0
  tr -d '\r' < "$folder/manifest.txt" | sed -n "s/^$key=//p"
}

# Whether $folder holds the pinned bundle for $target: its id, its target
# and every source it was built from are those of pins.txt, as build.rs
# checks them
holds_pinned_bundle() {
  local folder=$1 pinned
  [ "$(manifest_value bundle "$folder")" = "$bundle_id" ] || return 1
  [ "$(manifest_value target "$folder")" = "$target" ] || return 1
  # Fields are compared, not the spaces between them
  pinned=$(printf '%s\n' "$pins" | awk '{ $1 = $1; print }')
  manifest_value source "$folder" | awk '{ $1 = $1; print }' | (
    while IFS= read -r line; do
      printf '%s\n' "$pinned" | grep -qxF -- "$line" || exit 1
    done
  )
}

# The absolute path of the bundle folder $folder, which a script replaces
# whole. Its parent is made when missing. Anything there other than an
# empty folder or a bundle stops the script
bundle_folder_to_replace() {
  local folder=$1 parent
  parent=$(dirname "$folder")
  mkdir -p "$parent" || die "cannot make $parent"
  parent=$(cd "$parent" && pwd) || die "cannot enter $parent"
  folder=$parent/$(basename "$folder")
  if [ -e "$folder" ] && ! [ -d "$folder" ]; then
    die "$folder is not a folder; give --out a bundle's folder"
  fi
  if [ -d "$folder" ] && [ -z "$(manifest_value bundle "$folder")" ] && [ -n "$(ls -A "$folder")" ]; then
    die "$folder holds something other than a bundle; give --out an empty or new folder"
  fi
  printf '%s\n' "$folder"
}

# Puts the bundle folder $next in place of $folder. The old bundle is
# deleted only once the new one is in place, so a failed move (a running
# helper locks its file on Windows) leaves the old one
replace_bundle() {
  local next=$1 folder=$2
  rm -rf "$folder.old"
  if [ -e "$folder" ]; then mv "$folder" "$folder.old"; fi
  mv "$next" "$folder"
  rm -rf "$folder.old"
}
