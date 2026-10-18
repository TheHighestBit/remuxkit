#!/usr/bin/env bash
# Builds the ffmpeg bundle that remuxkit links.
# The bundle holds ffmpeg's static libraries and the libraries they call.
# It also holds the fftools archive with remuxkit's glue, the tests'
# helper, link.txt, the listings, the licences and the manifest.
#
# Usage: ci/ffmpeg/build.sh [--offline] [--portable] [--work DIR] [--out DIR] [--jobs N]
#   --offline   fetch nothing: the sources must already be in ci/ffmpeg/dl/
#   --portable  Linux: check that the bundle runs on glibc 2.28 and carries
#               GCC 14's runtime; linux-docker.sh passes it
#   --work DIR  the build tree, by default target/ffmpeg-build/<target>
#   --out DIR   the bundle, by default ffmpeg-bundle/<target>
#   --jobs N    parallel jobs, by default one per CPU
#
# Windows: run it through ci\ffmpeg\msvc-env.bat. That starts MSYS2's bash
#   inside Visual Studio's build environment.
# Linux: run it through ci/ffmpeg/linux-docker.sh for a bundle that runs on
#   every distribution since glibc 2.28. That starts it in the pinned
#   manylinux_2_28 image (GCC 14). Run it directly for a bundle that runs
#   on this machine's distribution and newer ones.
# macOS: Apple clang with the SDK of Xcode or the Command Line Tools, on
#   Apple silicon. cmake, meson, ninja, pkgconf, autoconf, automake and
#   GNU libtool come from Homebrew or a venv.
#
# A library is built again only when its pin, the C runtime, the tools'
# versions or its build functions changed since the last run in the same
# build tree.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
DL=$HERE/dl
# Also pinned in linux.Dockerfile
MESON_VERSION=1.12.1
MACOS_TARGET=11.0

die() { echo "build.sh: $*" >&2; exit 1; }
stage() { echo; echo "=== $* ($(date +%H:%M:%S))"; }

offline=false
portable=false
work=
out=
jobs=$(nproc 2>/dev/null || sysctl -n hw.ncpu)
while [ $# -gt 0 ]; do
  case $1 in
    --offline) offline=true ;;
    --portable) portable=true ;;
    --work|--out|--jobs)
      [ $# -ge 2 ] || die "$1 needs a value"
      case $1 in --work) work=$2 ;; --out) out=$2 ;; --jobs) jobs=$2 ;; esac
      shift ;;
    -h|--help) awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; exit 0 ;;
    *) die "unknown argument $1" ;;
  esac
  shift
done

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
if $portable && [ "$platform" != linux ]; then
  die "--portable is for Linux"
fi

work=${work:-$REPO/target/ffmpeg-build/$target}
out=${out:-$REPO/ffmpeg-bundle/$target}
mkdir -p "$work" "$(dirname "$out")"
work=$(cd "$work" && pwd)
out=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
# The bundle's folder is replaced whole at the end
if [ -d "$out" ] && ! [ -f "$out/manifest.txt" ] && [ -n "$(ls -A "$out")" ]; then
  die "$out holds something other than a bundle; give --out an empty or new folder"
fi

src=$work/src
bld=$work/build
prefix=$work/prefix
ff=$work/ffmpeg
logs=$work/logs
# Each stamp lives inside the output it describes, so deleting the output
# deletes the stamp
stamps=$prefix/.stamps
mkdir -p "$src" "$bld" "$prefix" "$logs" "$stamps"

# Paths as the platform's native tools read them
case $platform in
  windows) native_form() { cygpath -m "$@"; }; PY=python ;;
  *) native_form() { printf '%s\n' "$@"; }; PY=python3 ;;
esac
bundle_py() { "$PY" "$(native_form "$HERE/bundle.py")" "$@"; }
case $platform in
  macos) sha256() { shasum -a 256 "$@" | cut -d' ' -f1; } ;;
  *) sha256() { sha256sum "$@" | cut -d' ' -f1; } ;;
esac

# --- Pins ---------------------------------------------------------------

pins=$(tr -d '\r' < "$HERE/pins.txt" | grep -v -e '^#' -e '^[[:space:]]*$')
bundle_id=$(printf '%s\n' "$pins" | awk '$1 == "bundle" { print $2 }')
[ -n "$bundle_id" ] || die "pins.txt names no bundle id"
bad=$(printf '%s\n' "$pins" | awk '$1 != "bundle" && !(($3 ~ /^git\+/ && NF == 5) || ($3 !~ /^git\+/ && NF == 4)) { print $1 }')
[ -z "$bad" ] || die "pins.txt has malformed lines for:" $bad
pin_line() { printf '%s\n' "$pins" | awk -v n="$1" '$1 == n'; }
pin() {
  local value
  value=$(pin_line "$1" | awk -v f="$2" '{ print $f }')
  [ -n "$value" ] || die "pins.txt has no $1"
  printf '%s\n' "$value"
}

# Each platform's sources, and the libraries built from them in order.
# The step headers installs the header-only sources.
case $platform in
  windows)
    sources="ffmpeg x265 svt-av1 dav1d opus zimg libvpl zlib nv-codec-headers amf-headers vulkan-headers"
    header_sources="nv-codec-headers amf-headers vulkan-headers"
    libraries="headers zlib opus svt-av1 dav1d zimg libvpl x265" ;;
  linux)
    sources="ffmpeg x265 svt-av1 dav1d opus zimg libvpl zlib nv-codec-headers vulkan-headers libdrm libva implib-so"
    header_sources="nv-codec-headers vulkan-headers"
    libraries="headers zlib opus svt-av1 dav1d zimg libvpl x265 libdrm libva" ;;
  macos)
    # macOS links its own libz. It has no QSV, and no NVIDIA, AMD or Vulkan
    # encoding
    sources="ffmpeg x265 svt-av1 dav1d opus zimg"
    header_sources=
    libraries="opus svt-av1 dav1d zimg x265" ;;
esac
ffmpeg_version=$(pin ffmpeg 2)

# --- Tools --------------------------------------------------------------

case $platform in
  windows)
    [ -n "${VCToolsInstallDir:-}" ] || die "run through ci\\ffmpeg\\msvc-env.bat, which sets up Visual Studio's build environment"
    msvc_bin=$(cygpath -u "$VCToolsInstallDir")bin/Hostx64/x64
    # MSYS2's /usr/bin holds coreutils' link.exe and an MSYS nasm. CMake,
    # Meson and MSBuild must never see that folder.
    native_path=$(printf '%s' "$PATH" | tr ':' '\n' \
      | grep -v -E '^(/usr/local/bin|/usr/bin|/bin|/opt/bin|/usr/bin/(site|vendor|core)_perl)$' \
      | paste -sd: -) ;;
  macos)
    # The SDK of the selected developer folder, Xcode's or the Command Line
    # Tools'. Plain `xcrun --show-sdk-path` can name a newer Command Line
    # Tools SDK than the linker takes, which failed on an M3 Mac
    SDKROOT=$(xcrun --sdk macosx --show-sdk-path) \
      || die "xcrun finds no macOS SDK; install the Command Line Tools (xcode-select --install) or Xcode"
    export SDKROOT
    export MACOSX_DEPLOYMENT_TARGET=$MACOS_TARGET
    native_path=$PATH ;;
  *)
    native_path=$PATH ;;
esac
native() { PATH="$native_path" "$@"; }

stage "tools"
missing=()
need() { local t; for t; do command -v "$t" >/dev/null || missing+=("$t"); done; }
need_native() { local t; for t; do native command -v "$t" >/dev/null || missing+=("native $t"); done; }
need make pkg-config curl tar xz gzip git "$PY"
need_native cmake ninja
case $platform in
  windows)
    # ffmpeg's configure runs nasm from this shell's PATH. The native build
    # systems run it from native_path
    need nasm sha256sum cygpath
    need_native nasm
    # MSYS2's bash adds .exe to lower-case names only
    need_native cl MSBuild.exe
    for t in link lib dumpbin; do
      [ -x "$msvc_bin/$t.exe" ] || missing+=("$msvc_bin/$t.exe")
    done ;;
  linux) need gcc nasm autoconf automake libtoolize readelf nm ar bzip2 sha256sum ;;
  macos) need clang autoconf automake glibtoolize otool nm libtool shasum ;;
esac
[ ${#missing[@]} -eq 0 ] || die "missing tools: ${missing[*]}"
case $platform in
  windows)
    # bundle.py reads Windows paths, which MSYS2's own python cannot
    "$PY" -c 'import sys; sys.exit(sys.platform != "win32")' \
      || die "$(command -v "$PY") is not a Windows Python; put one ahead of it on PATH" ;;
  linux)
    if $portable; then
      # The bundle carries GCC 14's libstdc++.a, so the link never takes a
      # host's older or newer one
      [ "$(gcc -dumpversion | cut -d. -f1)" = 14 ] || die "the portable bundle needs GCC 14, not $(gcc -dumpversion)"
      # The licence of the GCC runtime that the bundle carries
      for f in COPYING3 COPYING.RUNTIME; do
        [ -f "/usr/share/licenses/gcc/$f" ] || die "/usr/share/licenses/gcc/$f is missing"
      done
    fi ;;
  macos)
    # Homebrew names GNU libtool's libtoolize glibtoolize, beside Apple's libtool
    export LIBTOOLIZE=glibtoolize ;;
esac

# The path of a tool on native_path, in the form CMake and Meson read
native_tool_path() {
  local p
  p=$(native command -v "$1")
  [ -f "$p" ] || p=$p.exe
  native_form "$p"
}

# Meson from PATH, else a pinned one in a venv of the build tree
if ! native command -v meson >/dev/null; then
  venv=$work/venv
  if [ "$platform" = windows ]; then venv_bin=$venv/Scripts; else venv_bin=$venv/bin; fi
  if [ "$("$venv_bin/meson" --version 2>/dev/null)" != "$MESON_VERSION" ]; then
    $offline && die "meson is missing, and --offline installs nothing"
    [ -x "$venv_bin/python" ] || [ -x "$venv_bin/python.exe" ] || "$PY" -m venv "$(native_form "$venv")"
    "$venv_bin/python" -m pip install --quiet --disable-pip-version-check "meson==$MESON_VERSION"
  fi
  native_path=$venv_bin:$native_path
fi
# On x86_64 the libraries' assembly needs nasm. On Apple silicon clang
# assembles it
nasm=
[ "$platform" = macos ] || nasm=$(native_tool_path nasm)

# The tools' versions, part of every stamp
case $platform in
  # cl prints its banner on stderr
  windows) cc_version=$(cl 2>&1 >/dev/null | head -1 | tr -d '\r' || true) ;;
  linux) cc_version=$(gcc --version | head -1) ;;
  macos) cc_version="$(clang --version | head -1); SDK $(xcrun --sdk macosx --show-sdk-version)" ;;
esac
tool_versions="$cc_version; cmake $(native cmake --version | head -1 | awk '{ print $3 }'); meson $(native meson --version); ninja $(native ninja --version)"
[ -z "$nasm" ] || tool_versions="$tool_versions; nasm $(native nasm -v | awk '{ print $3 }')"
echo "$tool_versions"

# --- Sources ------------------------------------------------------------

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

# Puts a pinned source's tarball in dl/ and checks it. Prints its path.
# A tarball in dl/ that does not match is fetched again, unless --offline.
fetch() {
  local name=$1 version url hash tar_sha256 file repo
  read -r _ version url hash tar_sha256 <<< "$(pin_line "$name")"
  [ -n "$hash" ] || die "pins.txt has no $name"
  case $url in
    git+*) file=$DL/$name-$version-${hash:0:12}.tar.gz ;;
    *) file=$DL/${url##*/} ;;
  esac
  mkdir -p "$DL"
  if [ -f "$file" ] && ! tarball_matches "$file" "$url" "$hash" "$tar_sha256"; then
    $offline && die "$file does not match its pin"
    rm -f "$file"
  fi
  if ! [ -f "$file" ]; then
    $offline && die "--offline: $file is missing"
    case $url in
      git+*)
        repo=$(mktemp -d "$work/git.XXXXXX")
        git init -q "$repo"
        git -C "$repo" fetch -q --depth 1 "${url#git+}" "$hash"
        # LF line ends whatever the machine's git config says
        git -C "$repo" -c core.autocrlf=false -c core.eol=lf -c tar.umask=0002 \
          archive --format=tar --prefix="$name-$version/" FETCH_HEAD | gzip -n > "$file.part"
        rm -rf "$repo" ;;
      *)
        curl -fsSL --retry 3 -A remuxkit-build -o "$file.part" "$url" ;;
    esac
    tarball_matches "$file.part" "$url" "$hash" "$tar_sha256" || die "the download of $name does not match its pin"
    mv "$file.part" "$file"
  fi
  printf '%s\n' "$file"
}

unpack() {
  local name=$1 dest=$2 file
  file=$(fetch "$name")
  rm -rf "$dest"
  mkdir -p "$dest"
  tar -xf "$file" -C "$dest" --strip-components=1
}

stage "sources"
for s in $sources; do
  fetch "$s" >/dev/null
  echo "$s $(pin "$s" 2)"
done

# --- Libraries ----------------------------------------------------------

# The C runtime on Windows. mt links it into the binaries, so they need no
# Visual C++ Redistributable. remuxkit's Rust code is built with
# +crt-static to match (.cargo/config.toml). md works too, but then
# .cargo/config.toml must lose its +crt-static lines.
case $platform in
  windows) crt=mt ;;
  *) crt=none ;;
esac
case $crt in
  mt) crt_cl_option=MT crt_static=ON crt_msvc=MultiThreaded ;;
  md) crt_cl_option=MD crt_static=OFF crt_msvc=MultiThreadedDLL ;;
  none) crt_static=OFF ;;
esac
prefix_native=$(native_form "$prefix")

# Runs a build step with its output in a log. On failure it shows the
# log's end and stops.
run_logged() {
  local step=$1 log=$logs/$1.log rc
  shift
  # set -e is ignored inside an if condition. So the subshell runs as a
  # plain command, with set -e off around it
  set +e
  ( set -e; "$@" ) > "$log" 2>&1
  rc=$?
  set -e
  if [ $rc -ne 0 ]; then
    tail -40 "$log" >&2
    die "$step failed, see $log"
  fi
}

case $platform in
  windows)
    cmake_common=(
      -G Ninja
      -DCMAKE_BUILD_TYPE=Release
      -DCMAKE_C_COMPILER=cl
      -DCMAKE_CXX_COMPILER=cl
      # x265's CMakeLists leaves policy CMP0091 unset. This default makes
      # x265 honour CMAKE_MSVC_RUNTIME_LIBRARY too
      -DCMAKE_POLICY_DEFAULT_CMP0091=NEW
      -DCMAKE_MSVC_RUNTIME_LIBRARY=$crt_msvc
      -DCMAKE_INSTALL_PREFIX="$prefix_native"
      -DBUILD_SHARED_LIBS=OFF
    )
    # MSYS2's pkgconf splits its search path at ':'. So the path is written
    # in MSYS2's form, /f/..., not as a Windows path
    export PKG_CONFIG_PATH=$prefix/lib/pkgconfig
    export PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig ;;
  linux)
    cmake_common=(
      -G Ninja
      -DCMAKE_BUILD_TYPE=Release
      -DCMAKE_INSTALL_PREFIX="$prefix"
      -DCMAKE_INSTALL_LIBDIR=lib
      -DBUILD_SHARED_LIBS=OFF
      -DCMAKE_POSITION_INDEPENDENT_CODE=ON
    )
    export PKG_CONFIG_PATH=$prefix/lib/pkgconfig:$prefix/share/pkgconfig
    export PKG_CONFIG_LIBDIR=$PKG_CONFIG_PATH ;;
  macos)
    cmake_common=(
      -G Ninja
      -DCMAKE_BUILD_TYPE=Release
      -DCMAKE_INSTALL_PREFIX="$prefix"
      -DCMAKE_INSTALL_LIBDIR=lib
      -DBUILD_SHARED_LIBS=OFF
      -DCMAKE_OSX_ARCHITECTURES=arm64
      -DCMAKE_OSX_DEPLOYMENT_TARGET=$MACOS_TARGET
      -DCMAKE_OSX_SYSROOT="$SDKROOT"
    )
    export PKG_CONFIG_PATH=$prefix/lib/pkgconfig
    export PKG_CONFIG_LIBDIR=$PKG_CONFIG_PATH ;;
esac

. "$HERE/libraries.sh"

# A hash of what a build step depends on. That is its sources' pins, the C
# runtime, the tools' versions, its functions and cmake_common
stamp_key() {
  local name=$1 s
  shift
  {
    for s in "$@"; do pin_line "$s"; done
    echo "$crt"
    echo "$tool_versions"
    declare -f "build_$name" library_env cmake_compile cmake_build meson_build merge_libraries
    declare -p cmake_common
  } | sha256 -
}

# Builds a step from its sources, by default the source of its name. A step
# whose key matches its stamp, and whose unpacked sources are still there,
# is skipped
build_library() {
  local name=$1 key s start=$SECONDS
  shift
  local step_sources=("$@")
  [ ${#step_sources[@]} -gt 0 ] || step_sources=("$name")
  key=$(stamp_key "$name" "${step_sources[@]}")
  if [ -f "$stamps/$name" ] && [ "$(cat "$stamps/$name")" = "$key" ]; then
    local have=true
    for s in "${step_sources[@]}"; do [ -d "$src/$s" ] || have=false; done
    if $have; then
      echo "$name: as built before"
      return
    fi
  fi
  rm -f "$stamps/$name"
  for s in "${step_sources[@]}"; do unpack "$s" "$src/$s"; done
  run_logged "$name" "build_$name"
  echo "$key" > "$stamps/$name"
  echo "$name: $((SECONDS - start)) s"
}

stage "libraries"
for lib in $libraries; do
  case $lib in
    headers) build_library headers $header_sources ;;
    # libva links libdrm, and its stubs are made with Implib.so
    libva) build_library libva libva libdrm implib-so ;;
    *) build_library "$lib" ;;
  esac
done

# --- ffmpeg -------------------------------------------------------------

# The paths are relative to the build tree, so no path of this machine
# reaches the configure line that ffmpeg -version prints
ffmpeg_args=(
  --enable-gpl --enable-version3 --enable-static --disable-shared
  --disable-autodetect --disable-iconv --disable-network --disable-doc
  --disable-debug --disable-ffplay --disable-indevs --enable-indev=lavfi
  --disable-outdevs --enable-zlib --enable-libx265 --enable-libsvtav1
  --enable-libdav1d --enable-libopus --enable-libzimg
  --pkg-config-flags=--static
)
exesuf=
case $platform in
  windows)
    ffmpeg_args+=(
      --toolchain=msvc --arch=x86_64 --target-os=win64 --enable-w32threads
      --enable-d3d11va --enable-ffnvcodec --enable-nvenc --enable-cuda --enable-amf
      --enable-vulkan --enable-libvpl --disable-filter=gfxcapture
      "--extra-cflags=-$crt_cl_option -I../prefix/include" "--extra-cxxflags=-$crt_cl_option"
      "--extra-ldflags=-libpath:../prefix/lib"
    )
    exesuf=.exe ;;
  linux)
    ffmpeg_args+=(
      --enable-pic --enable-pthreads
      --enable-vaapi --enable-libdrm --enable-ffnvcodec --enable-nvenc --enable-cuda
      --enable-vulkan --enable-libvpl
      "--extra-cflags=-I../prefix/include" "--extra-ldflags=-L../prefix/lib"
      "--extra-ldexeflags=-static-libgcc -static-libstdc++"
    ) ;;
  macos)
    ffmpeg_args+=(
      --cc=clang --cxx=clang++ --enable-pthreads --enable-videotoolbox
      "--extra-cflags=-mmacosx-version-min=$MACOS_TARGET -I../prefix/include"
      "--extra-ldflags=-mmacosx-version-min=$MACOS_TARGET -L../prefix/lib"
    ) ;;
esac

# PATH without a GLSL compiler. configure looks for glslc, glslang and
# glslangValidator even with --disable-autodetect. A compiler it finds turns
# on the encoders and filters that need SPIR-V. Each PATH folder that holds
# one is removed. Folders are compared by their real path.
path_without_glsl() {
  local p=$PATH t d before entry
  for t in glslc glslang glslangValidator; do
    while d=$(PATH=$p command -v "$t" 2>/dev/null); do
      d=$(cd "$(dirname "$d")" && pwd -P)
      before=$p
      p=$(printf '%s\n' "$p" | tr ':' '\n' | while IFS= read -r entry; do
        [ -n "$entry" ] && [ "$(cd "$entry" 2>/dev/null && pwd -P)" = "$d" ] || printf '%s\n' "$entry"
      done | paste -sd: -)
      [ "$p" != "$before" ] || die "cannot take $d, which holds $t, off configure's PATH"
    done
  done
  printf '%s' "$p"
}

configure_ffmpeg() {
  cd "$ff"
  # With the source in ./src, configure keeps its path relative
  PATH=$(path_without_glsl) src/configure "${ffmpeg_args[@]}"
}

ffmpeg_key=$({
  pin_line ffmpeg
  printf '%s\n' "${ffmpeg_args[@]}"
  echo "$tool_versions"
  echo "$PKG_CONFIG_PATH $PKG_CONFIG_LIBDIR"
  declare -f configure_ffmpeg path_without_glsl
  for lib in $libraries; do cat "$stamps/$lib"; done
} | sha256 -)

stage "ffmpeg"
start=$SECONDS
# The stamp lives in ffmpeg's build tree, so deleting the tree deletes it
if ! [ -f "$ff/.configured" ] || [ "$(cat "$ff/.configured")" != "$ffmpeg_key" ]; then
  rm -rf "$ff"
  mkdir -p "$ff"
  unpack ffmpeg "$ff/src"
  run_logged ffmpeg-configure configure_ffmpeg
  echo "$ffmpeg_key" > "$ff/.configured"
fi
run_logged ffmpeg-make make -C "$ff" -j "$jobs" "ffmpeg_g$exesuf" "ffprobe_g$exesuf"
echo "ffmpeg: $((SECONDS - start)) s"

# --- The fftools archive ------------------------------------------------

stage "fftools"
mkdir -p "$ff/remuxkit"
cp "$HERE"/fftools/*.c "$HERE"/fftools/*.h "$HERE"/fftools/remuxkit.mk "$ff/remuxkit/"
(cd "$ff" && bundle_py rename-header remuxkit/ffprobe_rename.h \
  fftools/ffprobe.o fftools/cmdutils.o fftools/opt_common.o)
glue_make() { make -C "$ff" --no-print-directory -f Makefile -f remuxkit/remuxkit.mk "$@"; }
run_logged glue glue_make -j "$jobs" remuxkit-glue

# Each tool's objects as ffmpeg's make links them, with the glue in place
# of the program objects. textformat's objects are shared.
members=()
member() {
  case " ${members[*]-} " in *" $1 "*) ;; *) members+=("$1") ;; esac
}
for tool in ffmpeg ffprobe; do
  for o in $(glue_make -s "remuxkit-print-OBJS-$tool"); do
    case $tool:$o in
      *:fftools/$tool.o) member "remuxkit/${tool}_tool.o" ;;
      *:fftools/cmdutils.o) member "remuxkit/cmdutils_$tool.o" ;;
      ffprobe:fftools/opt_common.o) member remuxkit/opt_common_ffprobe.o ;;
      *:fftools/fftoolsres.o) ;;
      *) member "$o" ;;
    esac
  done
done
member remuxkit/run_tool.o
(cd "$ff" && bundle_py check-archive \
  --main remuxkit_ffmpeg_main --main remuxkit_ffprobe_main --main remuxkit_run_tool \
  --renamed remuxkit/ffprobe_tool.o --renamed remuxkit/cmdutils_ffprobe.o \
  --renamed remuxkit/opt_common_ffprobe.o "${members[@]}")

case $platform in
  windows) fftools_lib=fftools.lib ;;
  *) fftools_lib=libfftools.a ;;
esac
rm -f "$ff/$fftools_lib"
case $platform in
  windows) (cd "$ff" && "$msvc_bin/lib.exe" -nologo -out:$fftools_lib "${members[@]}") ;;
  linux) (cd "$ff" && ar rcs $fftools_lib "${members[@]}") ;;
  macos) (cd "$ff" && libtool -static -o $fftools_lib "${members[@]}") ;;
esac

# --- The bundle ---------------------------------------------------------

stage "bundle"
next=$out.next
rm -rf "$next"
mkdir -p "$next/lib" "$next/bin" "$next/licences" "$next/listings"

ffmpeg_libs="avdevice avfilter avformat avcodec swresample swscale avutil"
cp "$ff/$fftools_lib" "$next/lib/"
for l in $ffmpeg_libs; do
  case $platform in
    windows) cp "$ff/lib$l/$l.lib" "$next/lib/" ;;
    *) cp "$ff/lib$l/lib$l.a" "$next/lib/" ;;
  esac
done

# Implib.so turns libva.so.2 and libva-drm.so.2 into static stub libraries.
# The stubs hold only the libva functions the bundle calls. libva-drm.so.2
# also exports libdrm functions, and the stubs leave those out.
# On their first call the stubs load the system's libva through
# libva_loader.c.
libva_stubs() {
  local stubs=$bld/libva-stubs called lib name a
  rm -rf "$stubs"
  mkdir -p "$stubs"
  called=$(for a in "$next"/lib/*.a "$prefix/lib/libvpl.a"; do nm -u "$a"; done \
    | awk '{ print $2 }' | grep -E '^va[A-Z]' | sort -u)
  for name in $called; do
    grep -q "\"$name\"" "$HERE/libva_loader.c" || die "libva_loader.c has no fallback for $name"
  done
  for lib in libva libva-drm; do
    mkdir -p "$stubs/$lib"
    # Each versioned symbol is listed once, by its bare name. libva exports
    # vaCreateSurfaces@VA_API_0.32.0 and vaCreateSurfaces@@VA_API_0.33.0.
    # dlsym finds the default version, the one marked @@
    nm -D --defined-only "$prefix/lib/$lib.so.2" | awk '{ sub(/@.*/, "", $3); print $3 }' \
      | grep -x -F "$called" | sort -u > "$stubs/$lib/symbols" || true
    (cd "$stubs/$lib" &&
      "$PY" "$src/implib-so/implib-gen.py" --target x86_64-linux-gnu --dlopen --lazy-load \
        --dlopen-callback remuxkit_libva_dlopen --dlsym-callback remuxkit_libva_dlsym \
        --symbol-list symbols "$prefix/lib/$lib.so.2" >/dev/null &&
      gcc -O2 -fPIC -Wa,--noexecstack -c ./*.tramp.S ./*.init.c)
  done
  [ "$(cat "$stubs"/*/symbols | sort)" = "$called" ] \
    || die "libva and libva-drm do not export every libva function the bundle calls"
  gcc -O2 -fPIC -I"$prefix/include" -c "$HERE/libva_loader.c" -o "$stubs/libva_loader.o"
  ar rcs "$next/lib/libva.a" "$stubs"/libva/*.o "$stubs/libva_loader.o"
  ar rcs "$next/lib/libva-drm.a" "$stubs"/libva-drm/*.o
}

system_dirs=()
case $platform in
  linux)
    libva_stubs
    # The bundle carries the compiler's libstdc++.a and libatomic.a, GCC
    # 14's in the image. -lstdc++ and -latomic find them there before the
    # system's. ffmpeg's configure adds -latomic to every library.
    # libatomic.so.1 comes with GCC, and a system may lack it.
    cp "$(gcc -print-file-name=libstdc++.a)" "$(gcc -print-file-name=libatomic.a)" "$next/lib/"
    for d in $(gcc -print-search-dirs | sed -n 's/^libraries: =//p' | tr ':' ' '); do
      [ -d "$d" ] && system_dirs+=(--system-dir "$d")
    done ;;
  macos)
    system_dirs=(--system-dir "$SDKROOT/usr/lib") ;;
esac
bundle_py link-txt --platform "$platform" --config-mak "$(native_form "$ff/ffbuild/config.mak")" \
  --bundle-lib "$(native_form "$next/lib")" --prefix-lib "$(native_form "$prefix/lib")" \
  ${system_dirs[@]+"${system_dirs[@]}"} --out "$(native_form "$next/link.txt")" fftools $ffmpeg_libs

# The helper links from link.txt alone, which proves link.txt complete
link_args=()
while IFS='=' read -r kind value; do
  case $platform-$kind in
    *-|*-'#'*) ;;
    windows-search) link_args+=("-libpath:$(native_form "$next/$value")") ;;
    windows-static|windows-dylib) link_args+=("$value.lib") ;;
    *-search) link_args+=("-L$next/$value") ;;
    *-static|*-dylib) link_args+=("-l$value") ;;
    macos-framework) link_args+=(-framework "$value") ;;
    *) die "link.txt: no rule for $kind" ;;
  esac
done < "$next/link.txt"

helper=$next/bin/remuxkit-ffmpeg-tool$exesuf
case $platform in
  windows)
    bundle_py check-msvc-libs --crt "$crt" --dumpbin "$(native_form "$msvc_bin/dumpbin.exe")" \
      $(native_form "$next"/lib/*.lib)
    run_logged helper-link "$msvc_bin/link.exe" -nologo -stack:2097152 -out:"$(native_form "$helper")" \
      "$(native_form "$ff/remuxkit/tool_main.o")" "${link_args[@]}"
    bundle_py check-imports --platform windows --crt "$crt" --dumpbin "$(native_form "$msvc_bin/dumpbin.exe")" \
      --link-txt "$(native_form "$next/link.txt")" "$(native_form "$helper")"
    # MSVC has no documented way to strip paths from __FILE__, so a build
    # tree under the user's profile would put it in the binaries
    [ -z "${USERPROFILE:-}" ] || bundle_py check-paths --warn --forbid "$(native_form "$USERPROFILE")" \
      $(native_form "$next"/lib/*.lib "$helper") ;;
  linux)
    bundle_py check-linux-libs --readelf "$(command -v readelf)" "$next"/lib/*.a
    # Linked as rustc links remuxkit's binaries, as a PIE with --as-needed
    run_logged helper-link gcc -pie -Wl,--as-needed -o "$helper" "$ff/remuxkit/tool_main.o" "${link_args[@]}"
    glibc_floor=()
    if $portable; then glibc_floor=(--glibc-floor 2.28); fi
    bundle_py check-imports --platform linux --readelf "$(command -v readelf)" \
      ${glibc_floor[@]+"${glibc_floor[@]}"} --link-txt "$next/link.txt" "$helper"
    # nasm names each source by its full path in the object's file symbol.
    # No compiler option maps that path. In the image the path is under
    # /work, never a user's home
    bundle_py check-paths --forbid "$HOME/" "$next"/lib/*.a "$helper" ;;
  macos)
    bundle_py check-macos-libs --minos "$MACOS_TARGET" "$next"/lib/*.a
    run_logged helper-link clang -mmacosx-version-min=$MACOS_TARGET -o "$helper" \
      "$ff/remuxkit/tool_main.o" "${link_args[@]}"
    bundle_py check-imports --platform macos --minos "$MACOS_TARGET" \
      --link-txt "$next/link.txt" "$helper"
    bundle_py check-paths --forbid "$HOME/" "$next"/lib/*.a "$helper" ;;
esac

for tool in ffmpeg ffprobe; do
  version=$("$helper" "--run-$tool" -version) || die "the helper's $tool -version failed"
  first_line=${version%%$'\n'*}
  case $first_line in
    "$tool version $ffmpeg_version "*) echo "$first_line" ;;
    *) die "the helper's $tool says: $first_line" ;;
  esac
done
for kind in encoders decoders filters muxers demuxers bsfs hwaccels protocols; do
  "$helper" --run-ffmpeg -hide_banner "-$kind" | tr -d '\r' > "$next/listings/$kind.txt" \
    || die "the helper's -$kind failed"
done
bundle_py check-components --list "$(native_form "$HERE/components.txt")" \
  --listings "$(native_form "$next/listings")" --helper "$(native_form "$helper")" \
  --platform "$platform"

# --- Licences and notices -----------------------------------------------

stage "licences"
built=$(date -u +%Y-%m-%d)
configure_line=$(sed -n 's/^#define FFMPEG_CONFIGURATION "\(.*\)"$/\1/p' "$ff/config.h" | sed 's/\\"/"/g')
[ -n "$configure_line" ] || die "config.h has no FFMPEG_CONFIGURATION"

copy_licences() {
  local name=$1 f
  shift
  mkdir -p "$next/licences/$name"
  for f in "$@"; do cp "$src/$name/$f" "$next/licences/$name/"; done
}
mkdir -p "$next/licences/ffmpeg"
cp "$ff/src/LICENSE.md" "$ff"/src/COPYING.* "$next/licences/ffmpeg/"
copy_licences x265 COPYING
copy_licences svt-av1 LICENSE.md LICENSE-BSD2.md PATENTS.md
copy_licences dav1d COPYING doc/PATENTS
copy_licences opus COPYING
copy_licences zimg COPYING
case $platform in
  windows|linux)
    copy_licences zlib LICENSE
    copy_licences vulkan-headers LICENSE.md LICENSES/Apache-2.0.txt LICENSES/MIT.txt
    copy_licences libvpl LICENSE third-party-programs.txt ;;
esac
if [ "$platform" = linux ]; then
  copy_licences libva COPYING
  copy_licences implib-so LICENSE.txt
  # libstdc++ and libatomic are GCC's runtime: GPLv3 with the GCC Runtime
  # Library Exception. Distributions other than the RHEL family keep the
  # texts elsewhere, and a bundle for one machine goes without them
  if [ -f /usr/share/licenses/gcc/COPYING.RUNTIME ]; then
    mkdir -p "$next/licences/gcc-runtime"
    cp /usr/share/licenses/gcc/COPYING3 /usr/share/licenses/gcc/COPYING.RUNTIME "$next/licences/gcc-runtime/"
  else
    echo "warning: no licence texts of the GCC runtime; this bundle is for this machine only"
  fi
fi

cat > "$next/licences/ffmpeg/MODIFIED.txt" <<EOF
This build of FFmpeg is modified, as section 5(a) of the GNU General Public
License version 3 asks a modified work to state.

FFmpeg $ffmpeg_version, from $(pin ffmpeg 3),
was compiled on $built with remuxkit's glue, which is in ci/ffmpeg/fftools/
of remuxkit's source:

- the main functions of ffmpeg and ffprobe are renamed remuxkit_ffmpeg_main
  and remuxkit_ffprobe_main, so that one program carries both tools;
- ffprobe has its own copy of fftools/cmdutils.c and fftools/opt_common.c;
  every global that this copy and fftools/ffprobe.c define is renamed with
  an ffprobe_ prefix;
- fftools/cmdutils.c is compiled with HAVE_COMMANDLINETOARGVW set to 0, so
  the tools take the arguments they are given;
- fftools/fftoolsres (the programs' version resource and manifest) is left
  out;
- before a tool runs, remuxkit's run_tool.c prepares the process: on
  Windows it turns off the Windows Error Reporting dialog and abort()'s
  report, makes the process count as input-idle, and attaches to the
  parent's console when it has no standard handles; elsewhere it restores
  SIGPIPE's default. After the tool it flushes every stream and exits with
  the tool's code.

No file of FFmpeg's source is changed. The configure line:

$configure_line
EOF
cat > "$next/licences/ffmpeg/IJG.txt" <<EOF
This software is based in part on the work of the Independent JPEG Group.
EOF
cat > "$next/licences/README.txt" <<EOF
Each folder holds a library's own licence texts.

permissive-notices.txt holds the notice of every BSD, MIT, ISC or IJG file
that the build compiles, or that a compiled file includes: ffmpeg's, and
those of the libraries built with Ninja (all but zimg, whose files are all
under its COPYING). It also holds the licence files of code those
libraries bundle in folders of their own, such as SVT-AV1's fastfeat.
Header-only libraries without a licence file of their own, such as
nv-codec-headers, have their notices in their headers, so they are there
too.
EOF
ninja_builds=(opus=opus svt-av1=svt-av1 dav1d=dav1d x265=x265/8bit x265=x265/10bit x265=x265/12bit)
case $platform in
  windows) ninja_builds+=(zlib=zlib libvpl=libvpl) ;;
  linux) ninja_builds+=(zlib=zlib libvpl=libvpl libdrm=libdrm) ;;
esac
build_args=()
for b in "${ninja_builds[@]}"; do
  build_args+=(--build "${b%%=*}=$(native_form "$bld/${b#*=}")=$(native_form "$src/${b%%=*}")")
done
bundle_py notices --tree "$(native_form "$ff")" --prefix "$(native_form "$prefix")" \
  --ninja "$(native_tool_path ninja)" "${build_args[@]}" \
  --out "$(native_form "$next/licences/permissive-notices.txt")"

# --- The manifest -------------------------------------------------------

! grep -q '^#define CONFIG_FFV1_VULKAN_ENCODER 1' "$ff/config_components.h" \
  || die "configure found a SPIR-V compiler"
{
  echo "bundle=$bundle_id"
  echo "target=$target"
  echo "ffmpeg=$ffmpeg_version"
  [ "$platform" != windows ] || echo "crt=$crt"
  [ "$platform" != linux ] || echo "portable=$portable"
  [ "$platform" != macos ] || echo "macos_target=$MACOS_TARGET"
  echo "built=$built"
  echo "compiler=$cc_version"
  echo "spirv_compiler=no"
  echo "configure=$configure_line"
  for s in $sources; do echo "source=$(pin_line "$s")"; done
} > "$next/manifest.txt"

# The old bundle is deleted only once the new one is in place. A failed
# move (a running helper locks its file on Windows) leaves the old one.
rm -rf "$out.old"
if [ -e "$out" ]; then mv "$out" "$out.old"; fi
mv "$next" "$out"
rm -rf "$out.old"
stage "done"
echo "$out"
du -sh "$out/lib" "$out/bin"
