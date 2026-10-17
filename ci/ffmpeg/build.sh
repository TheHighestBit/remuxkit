#!/usr/bin/env bash
# Builds the ffmpeg bundle that remuxkit links: ffmpeg's static libraries
# and the external ones, the fftools archive with remuxkit's glue, the
# tests' helper, and the bundle's link lines, listings, licences and
# manifest.
#
# Usage: ci/ffmpeg/build.sh [--offline] [--work DIR] [--out DIR] [--jobs N]
#   --offline   fetch nothing: the sources must already be in ci/ffmpeg/dl/
#   --work DIR  the build tree, by default target/ffmpeg-build/<target>
#   --out DIR   the bundle, by default ffmpeg-bundle/<target>
#   --jobs N    parallel jobs, by default one per CPU
#
# On Windows it runs in MSYS2's bash inside Visual Studio's build
# environment: start it with ci\ffmpeg\msvc-env.bat.
#
# A library is built again only when its pin, the C runtime, the tools'
# versions or its build function changed since the last run in the same
# build tree.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
DL=$HERE/dl
MESON_VERSION=1.12.1

die() { echo "build.sh: $*" >&2; exit 1; }
stage() { echo; echo "=== $* ($(date +%H:%M:%S))"; }

offline=false
work=
out=
jobs=$(nproc 2>/dev/null || sysctl -n hw.ncpu)
while [ $# -gt 0 ]; do
  case $1 in
    --offline) offline=true ;;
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
# TODO: the Linux and macOS bundles (step 2)
[ "$platform" = windows ] || die "this script builds no $platform bundle"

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

# A path as the platform's native tools read it
if [ "$platform" = windows ]; then
  w() { cygpath -m "$1"; }
  PY=python
else
  w() { printf '%s\n' "$1"; }
  PY=python3
fi
bundle_py() { "$PY" "$(w "$HERE/bundle.py")" "$@"; }
sha256() { sha256sum "$@" | cut -d' ' -f1; }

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

case $platform in
  windows) sources="ffmpeg x265 svt-av1 dav1d opus zimg libvpl zlib nv-codec-headers amf-headers vulkan-headers" ;;
esac
ffmpeg_version=$(pin ffmpeg 2)

# --- Tools --------------------------------------------------------------

if [ "$platform" = windows ]; then
  [ -n "${VCToolsInstallDir:-}" ] || die "run through ci\\ffmpeg\\msvc-env.bat, which sets up Visual Studio's build environment"
  msvc_bin=$(cygpath -u "$VCToolsInstallDir")bin/Hostx64/x64
  # MSYS2's /usr/bin holds coreutils' link.exe and an MSYS nasm. CMake,
  # Meson and MSBuild must never see that folder.
  native_path=$(printf '%s' "$PATH" | tr ':' '\n' \
    | grep -v -E '^(/usr/local/bin|/usr/bin|/bin|/opt/bin|/usr/bin/(site|vendor|core)_perl)$' \
    | paste -sd: -)
else
  native_path=$PATH
fi
native() { PATH="$native_path" "$@"; }

stage "tools"
missing=()
# nasm twice: ffmpeg's configure runs in this shell, the native build
# systems with native_path
for t in make pkg-config nasm curl tar xz gzip git sha256sum "$PY"; do
  command -v "$t" >/dev/null || missing+=("$t")
done
for t in cmake ninja nasm; do
  native command -v "$t" >/dev/null || missing+=("native $t")
done
if [ "$platform" = windows ]; then
  command -v cygpath >/dev/null || missing+=(cygpath)
  # MSYS2's bash adds .exe to lower-case names only
  for t in cl MSBuild.exe; do
    native command -v "$t" >/dev/null || missing+=("$t")
  done
  for t in link lib dumpbin; do
    [ -x "$msvc_bin/$t.exe" ] || missing+=("$msvc_bin/$t.exe")
  done
fi
[ ${#missing[@]} -eq 0 ] || die "missing tools: ${missing[*]}"
if [ "$platform" = windows ]; then
  # bundle.py reads Windows paths, which MSYS2's own python cannot
  "$PY" -c 'import sys; sys.exit(sys.platform != "win32")' \
    || die "$(command -v "$PY") is not a Windows Python; put one ahead of it on PATH"
fi

# A native tool's path, as its own build system takes it
native_tool() {
  local p
  p=$(native command -v "$1")
  [ -f "$p" ] || p=$p.exe
  w "$p"
}

# Meson from PATH, else a pinned one in a venv of the build tree
if ! native command -v meson >/dev/null; then
  venv=$work/venv
  if [ "$platform" = windows ]; then venv_bin=$venv/Scripts; else venv_bin=$venv/bin; fi
  if [ "$("$venv_bin/meson" --version 2>/dev/null)" != "$MESON_VERSION" ]; then
    $offline && die "meson is missing, and --offline installs nothing"
    [ -x "$venv_bin/python" ] || [ -x "$venv_bin/python.exe" ] || "$PY" -m venv "$(w "$venv")"
    "$venv_bin/python" -m pip install --quiet --disable-pip-version-check "meson==$MESON_VERSION"
  fi
  native_path=$venv_bin:$native_path
fi
nasm=$(native_tool nasm)

# The tools' versions, part of every stamp
case $platform in
  # cl prints its banner on stderr
  windows) cc_version=$(cl 2>&1 >/dev/null | head -1 | tr -d '\r' || true) ;;
esac
tool_versions="$cc_version; cmake $(native cmake --version | head -1 | awk '{ print $3 }'); meson $(native meson --version); ninja $(native ninja --version); nasm $(native nasm -v | awk '{ print $3 }')"
echo "$tool_versions"

# --- Sources ------------------------------------------------------------

# Whether a tarball is the archive of a pinned commit: git archive writes
# the commit id into the tar's header, and the tar's bytes are pinned
git_archive_matches() {
  local file=$1 commit=$2 tar_sha256=$3
  [ "$(gzip -dc "$file" 2>/dev/null | git get-tar-commit-id)" = "$commit" ] &&
    [ "$(gzip -dc "$file" | sha256 -)" = "$tar_sha256" ]
}

# Puts a pinned source's tarball in dl/ and checks it. Prints its path.
# A tarball in dl/ that does not match is fetched again, unless --offline.
fetch() {
  local name=$1 version url hash file repo
  version=$(pin "$name" 2)
  url=$(pin "$name" 3)
  hash=$(pin "$name" 4)
  mkdir -p "$DL"
  case $url in
    git+*)
      local tar_sha256
      tar_sha256=$(pin "$name" 5)
      file=$DL/$name-$version-${hash:0:12}.tar.gz
      if [ -f "$file" ] && ! git_archive_matches "$file" "$hash" "$tar_sha256"; then
        $offline && die "$file does not match its pin"
        rm -f "$file"
      fi
      if ! [ -f "$file" ]; then
        $offline && die "--offline: $file is missing"
        repo=$(mktemp -d "$work/git.XXXXXX")
        git init -q "$repo"
        git -C "$repo" fetch -q --depth 1 "${url#git+}" "$hash"
        # LF line ends whatever the machine's git config says
        git -C "$repo" -c core.autocrlf=false -c core.eol=lf -c tar.umask=0002 \
          archive --format=tar --prefix="$name-$version/" FETCH_HEAD | gzip -n > "$file.part"
        rm -rf "$repo"
        git_archive_matches "$file.part" "$hash" "$tar_sha256" \
          || die "the archive of $name's commit $hash does not match its pinned SHA-256"
        mv "$file.part" "$file"
      fi
      ;;
    *)
      file=$DL/${url##*/}
      if [ -f "$file" ] && [ "$(sha256 "$file")" != "$hash" ]; then
        $offline && die "$file does not match its SHA-256"
        rm -f "$file"
      fi
      if ! [ -f "$file" ]; then
        $offline && die "--offline: $file is missing"
        curl -fsSL --retry 3 -A remuxkit-build -o "$file.part" "$url"
        [ "$(sha256 "$file.part")" = "$hash" ] || die "$url does not match its pinned SHA-256"
        mv "$file.part" "$file"
      fi
      ;;
  esac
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

# The C runtime on Windows: mt links it into the binaries, so they need no
# Visual C++ Redistributable, and remuxkit's Rust code is built with
# +crt-static to match (.cargo/config.toml). md is the fallback
# (linked-ffmpeg.md, question 1), which also needs the flag taken out of
# .cargo/config.toml. CMake builds take it from CMAKE_MSVC_RUNTIME_LIBRARY,
# the others each their own way, and libopus from its own switch.
crt=mt
case $crt in
  mt) crt_flag=MT crt_static=ON crt_msvc=MultiThreaded ;;
  md) crt_flag=MD crt_static=OFF crt_msvc=MultiThreadedDLL ;;
esac
prefix_n=$(w "$prefix")

# Runs a build step with its output in a log. On failure it shows the
# log's end and stops.
run_logged() {
  local log=$logs/$1.log
  shift
  set +e
  ( set -e; "$@" ) > "$log" 2>&1
  local rc=$?
  set -e
  if [ $rc -ne 0 ]; then
    tail -40 "$log" >&2
    die "$1 failed, see $log"
  fi
}

if [ "$platform" = windows ]; then
  cmake_common=(
    -G Ninja
    -DCMAKE_BUILD_TYPE=Release
    -DCMAKE_C_COMPILER=cl
    -DCMAKE_CXX_COMPILER=cl
    # x265's CMakeLists leaves policy CMP0091 unset; this default makes it
    # honour CMAKE_MSVC_RUNTIME_LIBRARY too
    -DCMAKE_POLICY_DEFAULT_CMP0091=NEW
    -DCMAKE_MSVC_RUNTIME_LIBRARY=$crt_msvc
    -DCMAKE_INSTALL_PREFIX="$prefix_n"
    -DBUILD_SHARED_LIBS=OFF
  )
  # MSYS2's pkgconf splits its search path at ':', so the path is MSYS2's
  export PKG_CONFIG_PATH=$prefix/lib/pkgconfig
  export PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig
fi

cmake_build() {
  local s=$1 b=$2
  shift 2
  rm -rf "$b"
  native cmake -S "$(w "$s")" -B "$(w "$b")" "${cmake_common[@]}" "$@"
  native cmake --build "$(w "$b")" -j "$jobs"
  native cmake --install "$(w "$b")"
}

build_zlib() {
  cmake_build "$src/zlib" "$bld/zlib" -DZLIB_BUILD_SHARED=OFF -DZLIB_BUILD_TESTING=OFF
  # The static library is zs.lib, but zlib.pc names -lz
  sed -i 's/ -lz$/ -lzs/' "$prefix/lib/pkgconfig/zlib.pc"
}

build_opus() {
  # libopus sets CMAKE_MSVC_RUNTIME_LIBRARY itself, from OPUS_STATIC_RUNTIME,
  # over the one given
  cmake_build "$src/opus" "$bld/opus" -DOPUS_STATIC_RUNTIME=$crt_static \
    -DOPUS_BUILD_TESTING=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_SHARED_LIBRARY=OFF
}

build_svt-av1() {
  cmake_build "$src/svt-av1" "$bld/svt-av1" -DCMAKE_ASM_NASM_COMPILER="$nasm" \
    -DBUILD_APPS=OFF -DBUILD_TESTING=OFF -DSVT_AV1_LTO=OFF
}

build_dav1d() {
  rm -rf "$bld/dav1d"
  CC=cl native meson setup "$(w "$bld/dav1d")" "$(w "$src/dav1d")" \
    --prefix="$prefix_n" --libdir=lib --buildtype=release --default-library=static \
    -Db_vscrt=$crt -Denable_tools=false -Denable_tests=false -Denable_examples=false
  native meson compile -C "$(w "$bld/dav1d")" -j "$jobs"
  native meson install -C "$(w "$bld/dav1d")"
  # Meson names the static library libdav1d.a with MSVC too; ffmpeg looks for dav1d.lib
  mv -f "$prefix/lib/libdav1d.a" "$prefix/lib/dav1d.lib"
}

build_zimg() {
  local toolset
  # zimg has no CMake or Meson build, only autotools and a Visual Studio project
  case ${VisualStudioVersion:-} in
    16.0) toolset=v142 ;;
    17.0) toolset=v143 ;;
    18.0) toolset=v145 ;;
    *) die "no zimg toolset for Visual Studio ${VisualStudioVersion:-?}" ;;
  esac
  rm -rf "$bld/zimg"
  mkdir -p "$bld/zimg"
  # The project sets no C runtime, and compiles with /Zi, whose objects
  # name a PDB of this build tree; a link without it warns (LNK4099). This
  # file, imported after the project's own settings, sets both.
  cat > "$bld/zimg/runtime.props" <<EOF
<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <ItemDefinitionGroup>
    <ClCompile>
      <RuntimeLibrary>$crt_msvc</RuntimeLibrary>
      <DebugInformationFormat>None</DebugInformationFormat>
    </ClCompile>
  </ItemDefinitionGroup>
</Project>
EOF
  # The project compiles Release with /GL, whose objects link.exe would compile again
  native MSBuild.exe "$(cygpath -w "$src/zimg/_msvc/zimg/zimg.vcxproj")" -nologo -m -v:minimal \
    -p:Configuration=Release -p:Platform=x64 -p:PlatformToolset=$toolset \
    -p:WholeProgramOptimization=false \
    -p:ForceImportBeforeCppTargets="$(cygpath -w "$bld/zimg/runtime.props")" \
    -p:OutDir="$(cygpath -w "$bld/zimg")\\" -p:IntDir="$(cygpath -w "$bld/zimg/obj")\\"
  # The project names its library z.lib
  cp "$bld/zimg/z.lib" "$prefix/lib/zimg.lib"
  mkdir -p "$prefix/include" "$prefix/lib/pkgconfig"
  cp "$src/zimg/src/zimg/api/zimg.h" "$src/zimg/src/zimg/api/zimg++.hpp" "$prefix/include/"
  cat > "$prefix/lib/pkgconfig/zimg.pc" <<EOF
prefix=$prefix_n
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: zimg
Description: Scaling, colorspace conversion, and dithering library
Version: $(pin zimg 2)
Libs: -L\${libdir} -lzimg
Cflags: -I\${includedir}
EOF
}

build_libvpl() {
  cmake_build "$src/libvpl" "$bld/libvpl" \
    -DBUILD_TESTS=OFF -DBUILD_EXAMPLES=OFF -DINSTALL_EXAMPLES=OFF -DBUILD_EXPERIMENTAL=ON
  # vpl.pc finds itself through ${pcfiledir}, which MSYS2's pkgconf gives as /f/...; cl cannot read that
  sed -i "s|^prefix=.*|prefix=$prefix_n|; s|^libdir=.*|libdir=\${prefix}/lib|; s|^includedir=.*|includedir=\${prefix}/include|" \
    "$prefix/lib/pkgconfig/vpl.pc"
  # The static dispatcher reads the registry (advapi32) and calls StringFromGUID2 (ole32)
  sed -i 's|^Libs.private:.*|Libs.private: -ladvapi32 -lole32|' "$prefix/lib/pkgconfig/vpl.pc"
}

build_x265() {
  local s=$src/x265/source b=$bld/x265
  local common=(-DCMAKE_ASM_NASM_COMPILER="$nasm" -DENABLE_SHARED=OFF -DENABLE_CLI=OFF)
  rm -rf "$b"
  native cmake -S "$(w "$s")" -B "$(w "$b/12bit")" "${cmake_common[@]}" "${common[@]}" \
    -DHIGH_BIT_DEPTH=ON -DMAIN12=ON -DEXPORT_C_API=OFF
  native cmake --build "$(w "$b/12bit")" -j "$jobs"
  native cmake -S "$(w "$s")" -B "$(w "$b/10bit")" "${cmake_common[@]}" "${common[@]}" \
    -DHIGH_BIT_DEPTH=ON -DEXPORT_C_API=OFF
  native cmake --build "$(w "$b/10bit")" -j "$jobs"
  cp "$b/12bit/x265-static.lib" "$b/x265-main12.lib"
  cp "$b/10bit/x265-static.lib" "$b/x265-main10.lib"
  native cmake -S "$(w "$s")" -B "$(w "$b/8bit")" "${cmake_common[@]}" "${common[@]}" \
    -DEXTRA_LIB="$(w "$b/x265-main10.lib");$(w "$b/x265-main12.lib")" -DLINKED_10BIT=ON -DLINKED_12BIT=ON
  native cmake --build "$(w "$b/8bit")" -j "$jobs"
  native cmake --install "$(w "$b/8bit")"
  # One library holds all three bit depths
  native "$msvc_bin/lib.exe" -nologo -ignore:4006 -ignore:4221 -out:"$(w "$prefix/lib/x265.lib")" \
    "$(w "$b/8bit/x265-static.lib")" "$(w "$b/x265-main10.lib")" "$(w "$b/x265-main12.lib")"
  rm -f "$prefix/lib/x265-static.lib"
  # x265 reads the registry since 4.2 (RegOpenKeyExA), and x265.pc lists no advapi32
  sed -i 's|^Libs.private:.*|Libs.private: -ladvapi32|' "$prefix/lib/pkgconfig/x265.pc"
}

build_headers() {
  make -C "$src/nv-codec-headers" PREFIX="$prefix" install
  rm -rf "$prefix/include/AMF"
  cp -r "$src/amf-headers/AMF" "$prefix/include/AMF"
  rm -rf "$bld/vulkan-headers"
  native cmake -S "$(w "$src/vulkan-headers")" -B "$(w "$bld/vulkan-headers")" -G Ninja \
    -DCMAKE_INSTALL_PREFIX="$prefix_n" -DVULKAN_HEADERS_ENABLE_MODULE=OFF -DVULKAN_HEADERS_ENABLE_TESTS=OFF
  native cmake --install "$(w "$bld/vulkan-headers")"
}

# What a build step depends on, as one hash: its sources' pins, the C
# runtime, the tools' versions and its functions
stamp_key() {
  local name=$1 s
  shift
  {
    for s in "$@"; do pin_line "$s"; done
    echo "$crt"
    echo "$tool_versions"
    declare -f "build_$name" cmake_build
    declare -p cmake_common 2>/dev/null || true
  } | sha256 -
}

# Builds a step from its sources (by default the source of its name),
# unless the last build of it in this tree had the same key and its
# unpacked sources are still there
build_library() {
  local name=$1 key s start=$SECONDS
  shift
  local sources=("$@")
  [ ${#sources[@]} -gt 0 ] || sources=("$name")
  key=$(stamp_key "$name" "${sources[@]}")
  if [ -f "$stamps/$name" ] && [ "$(cat "$stamps/$name")" = "$key" ]; then
    local have=true
    for s in "${sources[@]}"; do [ -d "$src/$s" ] || have=false; done
    if $have; then
      echo "$name: as built before"
      return
    fi
  fi
  rm -f "$stamps/$name"
  for s in "${sources[@]}"; do unpack "$s" "$src/$s"; done
  run_logged "$name" "build_$name"
  echo "$key" > "$stamps/$name"
  echo "$name: $((SECONDS - start)) s"
}

stage "libraries"
case $platform in
  windows) libraries="headers zlib opus svt-av1 dav1d zimg libvpl x265" ;;
esac
for lib in $libraries; do
  case $lib in
    headers) build_library headers nv-codec-headers amf-headers vulkan-headers ;;
    *) build_library "$lib" ;;
  esac
done

# --- ffmpeg -------------------------------------------------------------

ffmpeg_args=(
  --enable-gpl --enable-version3 --enable-static --disable-shared
  --disable-autodetect --disable-iconv --disable-network --disable-doc
  --disable-debug --disable-ffplay --disable-indevs --enable-indev=lavfi
  --disable-outdevs --enable-zlib --enable-libx265 --enable-libsvtav1
  --enable-libdav1d --enable-libopus --enable-libzimg
  --pkg-config-flags=--static
)
case $platform in
  windows)
    # The paths are relative to the build tree, so no path of this machine
    # reaches the configure line that ffmpeg -version prints
    ffmpeg_args+=(
      --toolchain=msvc --arch=x86_64 --target-os=win64 --enable-w32threads
      --enable-d3d11va --enable-ffnvcodec --enable-nvenc --enable-cuda --enable-amf
      --enable-vulkan --enable-libvpl --disable-filter=gfxcapture
      "--extra-cflags=-$crt_flag -I../prefix/include" "--extra-cxxflags=-$crt_flag"
      "--extra-ldflags=-libpath:../prefix/lib"
    )
    exesuf=.exe
    ;;
esac

# PATH without a GLSL compiler. configure looks for glslc, glslang and
# glslangValidator whatever --disable-autodetect says, and one would add a
# SPIR-V compiler with the encoders and filters that use it. Each folder
# that holds one leaves PATH, compared by its real path.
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
for o in $(glue_make -s remuxkit-print-OBJS-ffmpeg); do
  case $o in
    fftools/ffmpeg.o) member remuxkit/ffmpeg_tool.o ;;
    fftools/cmdutils.o) member remuxkit/cmdutils_ffmpeg.o ;;
    fftools/fftoolsres.o) ;;
    *) member "$o" ;;
  esac
done
for o in $(glue_make -s remuxkit-print-OBJS-ffprobe); do
  case $o in
    fftools/ffprobe.o) member remuxkit/ffprobe_tool.o ;;
    fftools/cmdutils.o) member remuxkit/cmdutils_ffprobe.o ;;
    fftools/opt_common.o) member remuxkit/opt_common_ffprobe.o ;;
    fftools/fftoolsres.o) ;;
    *) member "$o" ;;
  esac
done
member remuxkit/run_tool.o
(cd "$ff" && bundle_py check-archive \
  --main remuxkit_ffmpeg_main --main remuxkit_ffprobe_main --main remuxkit_run_tool \
  --renamed remuxkit/ffprobe_tool.o --renamed remuxkit/cmdutils_ffprobe.o \
  --renamed remuxkit/opt_common_ffprobe.o "${members[@]}")

case $platform in
  windows)
    rm -f "$ff/fftools.lib"
    (cd "$ff" && "$msvc_bin/lib.exe" -nologo -out:fftools.lib "${members[@]}")
    ;;
esac

# --- The bundle ---------------------------------------------------------

stage "bundle"
next=$out.next
rm -rf "$next"
mkdir -p "$next/lib" "$next/bin" "$next/licences" "$next/listings"

ffmpeg_libs="avdevice avfilter avformat avcodec swresample swscale avutil"
case $platform in
  windows)
    cp "$ff/fftools.lib" "$next/lib/"
    for l in $ffmpeg_libs; do cp "$ff/lib$l/$l.lib" "$next/lib/"; done
    ;;
esac
# shellcheck disable=SC2086
bundle_py link-txt --config-mak "$(w "$ff/ffbuild/config.mak")" --bundle-lib "$(w "$next/lib")" \
  --prefix-lib "$(w "$prefix/lib")" --out "$(w "$next/link.txt")" fftools $ffmpeg_libs

helper=$next/bin/remuxkit-ffmpeg-tool$exesuf
case $platform in
  windows)
    bundle_py check-msvc-libs --crt "$crt" --dumpbin "$(w "$msvc_bin/dumpbin.exe")" \
      $(for l in "$next"/lib/*.lib; do w "$l"; done)
    # The helper links from link.txt alone, which proves link.txt complete
    link_args=()
    while IFS='=' read -r kind value; do
      case $kind in
        ''|'#'*) ;;
        search) link_args+=("-libpath:$(w "$next/$value")") ;;
        static|dylib) link_args+=("$value.lib") ;;
        *) die "link.txt: no rule for $kind" ;;
      esac
    done < "$next/link.txt"
    run_logged helper-link "$msvc_bin/link.exe" -nologo -stack:2097152 -out:"$(w "$helper")" \
      "$(w "$ff/remuxkit/tool_main.o")" "${link_args[@]}"
    bundle_py check-imports --crt "$crt" --dumpbin "$(w "$msvc_bin/dumpbin.exe")" \
      --link-txt "$(w "$next/link.txt")" "$(w "$helper")"
    ;;
esac

for tool in ffmpeg ffprobe; do
  version=$("$helper" "--run-$tool" -version) || die "the helper's $tool -version failed"
  case ${version%%$'\n'*} in
    "$tool version $ffmpeg_version "*) echo "${version%%$'\n'*}" ;;
    *) die "the helper's $tool says: ${version%%$'\n'*}" ;;
  esac
done
for kind in encoders decoders filters muxers demuxers bsfs hwaccels protocols; do
  "$helper" --run-ffmpeg -hide_banner "-$kind" | tr -d '\r' > "$next/listings/$kind.txt" \
    || die "the helper's -$kind failed"
done
bundle_py check-components --list "$(w "$HERE/components.txt")" --listings "$(w "$next/listings")" \
  --platform "$platform"

# --- Licences and notices -----------------------------------------------

stage "licences"
built=$(date -u +%Y-%m-%d)
configure_line=$(sed -n 's/^#define FFMPEG_CONFIGURATION "\(.*\)"$/\1/p' "$ff/config.h" | sed 's/\\"/"/g')
[ -n "$configure_line" ] || die "config.h has no FFMPEG_CONFIGURATION"

licence() {
  local name=$1 f
  shift
  mkdir -p "$next/licences/$name"
  for f in "$@"; do cp "$src/$name/$f" "$next/licences/$name/"; done
}
mkdir -p "$next/licences/ffmpeg"
cp "$ff/src/LICENSE.md" "$ff"/src/COPYING.* "$next/licences/ffmpeg/"
licence x265 COPYING
licence svt-av1 LICENSE.md LICENSE-BSD2.md PATENTS.md
licence dav1d COPYING doc/PATENTS
licence opus COPYING
licence zimg COPYING
licence zlib LICENSE
licence vulkan-headers LICENSE.md LICENSES/Apache-2.0.txt LICENSES/MIT.txt
[ "$platform" = macos ] || licence libvpl LICENSE third-party-programs.txt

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
libraries bundle in folders of its own, such as SVT-AV1's fastfeat.
nv-codec-headers and the AMF headers have no licence file of their own:
their notices are in their headers, so they are there too.
EOF
case $platform in
  windows)
    ninja_builds=(zlib=zlib opus=opus svt-av1=svt-av1 dav1d=dav1d libvpl=libvpl
      x265=x265/8bit x265=x265/10bit x265=x265/12bit) ;;
esac
build_args=()
for b in "${ninja_builds[@]}"; do
  build_args+=(--build "${b%%=*}=$(w "$bld/${b#*=}")=$(w "$src/${b%%=*}")")
done
bundle_py notices --tree "$(w "$ff")" --prefix "$(w "$prefix")" --ninja "$(native_tool ninja)" \
  "${build_args[@]}" --out "$(w "$next/licences/permissive-notices.txt")"

# --- The manifest -------------------------------------------------------

case $platform in
  windows) compiler=$(sed -n 's/^CC_IDENT=//p' "$ff/ffbuild/config.mak") ;;
esac
if grep -q '^#define CONFIG_FFV1_VULKAN_ENCODER 1' "$ff/config_components.h"; then spirv=yes; else spirv=no; fi
[ "$spirv" = no ] || die "configure found a SPIR-V compiler"
{
  echo "bundle=$bundle_id"
  echo "target=$target"
  echo "ffmpeg=$ffmpeg_version"
  echo "crt=$crt"
  echo "built=$built"
  echo "compiler=$compiler"
  echo "spirv_compiler=$spirv"
  echo "configure=$configure_line"
  for s in $sources; do echo "source=$(pin_line "$s")"; done
} > "$next/manifest.txt"

# The old bundle goes only once the new one is in place. A failed move
# (a running helper locks its file on Windows) leaves the old one.
rm -rf "$out.old"
if [ -e "$out" ]; then mv "$out" "$out.old"; fi
mv "$next" "$out"
rm -rf "$out.old"
stage "done"
echo "$out"
du -sh "$out/lib" "$out/bin"
