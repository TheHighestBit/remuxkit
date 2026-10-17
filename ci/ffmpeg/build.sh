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
# Windows: MSYS2's bash inside Visual Studio's build environment; start it
#   with ci\ffmpeg\msvc-env.bat.
# Linux: the pinned manylinux_2_28 image (glibc 2.28, GCC 14); start it
#   with ci/ffmpeg/linux-docker.sh.
# macOS: Apple clang with Xcode's SDK, on Apple silicon; meson, ninja,
#   pkgconf, autoconf, automake and libtool from Homebrew or a venv.
#
# A library is built again only when its pin, the C runtime, the tools'
# versions or its build function changed since the last run in the same
# build tree.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
DL=$HERE/dl
MESON_VERSION=1.12.1
MACOS_TARGET=11.0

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
case $platform-$(uname -m) in
  windows-x86_64|linux-x86_64|macos-arm64) ;;
  *) die "no $platform bundle for $(uname -m)" ;;
esac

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
case $platform in
  windows) w() { cygpath -m "$1"; }; PY=python ;;
  *) w() { printf '%s\n' "$1"; }; PY=python3 ;;
esac
bundle_py() { "$PY" "$(w "$HERE/bundle.py")" "$@"; }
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
# headers installs the header-only sources.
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
    # macOS links its own libz; it has no QSV, and no NVIDIA, AMD or Vulkan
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
    # The SDK `xcrun --sdk macosx` names: on the M3 the Command Line Tools'
    # own SDK did not link
    SDKROOT=$(xcrun --sdk macosx --show-sdk-path) || die "xcrun finds no macOS SDK; install Xcode"
    export SDKROOT
    export MACOSX_DEPLOYMENT_TARGET=$MACOS_TARGET
    native_path=$PATH ;;
  *)
    native_path=$PATH ;;
esac
native() { PATH="$native_path" "$@"; }

stage "tools"
missing=()
for t in make pkg-config curl tar xz gzip git "$PY"; do
  command -v "$t" >/dev/null || missing+=("$t")
done
for t in cmake ninja; do
  native command -v "$t" >/dev/null || missing+=("native $t")
done
case $platform in
  windows)
    # nasm twice: ffmpeg's configure runs in this shell, the native build
    # systems with native_path
    for t in nasm sha256sum cygpath; do
      command -v "$t" >/dev/null || missing+=("$t")
    done
    native command -v nasm >/dev/null || missing+=("native nasm")
    # MSYS2's bash adds .exe to lower-case names only
    for t in cl MSBuild.exe; do
      native command -v "$t" >/dev/null || missing+=("$t")
    done
    for t in link lib dumpbin; do
      [ -x "$msvc_bin/$t.exe" ] || missing+=("$msvc_bin/$t.exe")
    done ;;
  linux)
    for t in gcc nasm autoconf automake libtool readelf nm ar bzip2 sha256sum; do
      command -v "$t" >/dev/null || missing+=("$t")
    done ;;
  macos)
    for t in clang autoconf automake glibtoolize otool nm libtool shasum; do
      command -v "$t" >/dev/null || missing+=("$t")
    done ;;
esac
[ ${#missing[@]} -eq 0 ] || die "missing tools: ${missing[*]}"
case $platform in
  windows)
    # bundle.py reads Windows paths, which MSYS2's own python cannot
    "$PY" -c 'import sys; sys.exit(sys.platform != "win32")' \
      || die "$(command -v "$PY") is not a Windows Python; put one ahead of it on PATH" ;;
  linux)
    # The bundle carries GCC 14's libstdc++.a, so the link never takes a
    # host's older or newer one
    [ "$(gcc -dumpversion | cut -d. -f1)" = 14 ] || die "the Linux bundle needs GCC 14, not $(gcc -dumpversion)"
    # The licence of the GCC runtime that the bundle carries
    for f in COPYING3 COPYING.RUNTIME; do
      [ -f "/usr/share/licenses/gcc/$f" ] || die "/usr/share/licenses/gcc/$f is missing"
    done ;;
  macos)
    # Homebrew names GNU libtool's libtoolize glibtoolize, beside Apple's libtool
    export LIBTOOLIZE=glibtoolize ;;
esac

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
# Assembly on x86_64; Apple silicon's libraries assemble with clang
nasm=
[ "$platform" = macos ] || nasm=$(native_tool nasm)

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
case $platform in
  windows) crt=mt ;;
  *) crt=none ;;
esac
case $crt in
  mt) crt_flag=MT crt_static=ON crt_msvc=MultiThreaded ;;
  md) crt_flag=MD crt_static=OFF crt_msvc=MultiThreadedDLL ;;
  none) crt_static=OFF ;;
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

case $platform in
  windows)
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

# Flags for the libraries' own build systems, which add their own
# optimisation:
# - the PIE that rustc links needs every object position-independent, and
#   only SVT-AV1, libvpl and x265 turn that on themselves;
# - SVT-AV1 and libopus are compiled by absolute path, so their assertion
#   messages would name this build tree, a user's home on a Mac.
library_env() {
  local flags="-ffile-prefix-map=$work/="
  case $platform in
    linux) CFLAGS="-fPIC $flags" CXXFLAGS="-fPIC $flags" "$@" ;;
    macos) CFLAGS="$flags" CXXFLAGS="$flags" "$@" ;;
    *) "$@" ;;
  esac
}

cmake_build() {
  local s=$1 b=$2
  shift 2
  rm -rf "$b"
  library_env native cmake -S "$(w "$s")" -B "$(w "$b")" "${cmake_common[@]}" "$@"
  native cmake --build "$(w "$b")" -j "$jobs"
  native cmake --install "$(w "$b")"
}

# A static library merged from several, as x265's own multilib scripts do
merge_libraries() {
  local into=$1
  shift
  case $platform in
    windows)
      native "$msvc_bin/lib.exe" -nologo -ignore:4006 -ignore:4221 -out:"$(w "$into")" \
        $(for l in "$@"; do w "$l"; done) ;;
    linux)
      { echo "CREATE $into"; for l in "$@"; do echo "ADDLIB $l"; done; echo SAVE; echo END; } | ar -M ;;
    macos)
      libtool -static -o "$into" "$@" ;;
  esac
}

build_zlib() {
  cmake_build "$src/zlib" "$bld/zlib" -DZLIB_BUILD_SHARED=OFF -DZLIB_BUILD_TESTING=OFF
  if [ "$platform" = windows ]; then
    # The static library is zs.lib, but zlib.pc names -lz
    sed -i 's/ -lz$/ -lzs/' "$prefix/lib/pkgconfig/zlib.pc"
  fi
}

build_opus() {
  # libopus sets CMAKE_MSVC_RUNTIME_LIBRARY itself, from OPUS_STATIC_RUNTIME,
  # over the one given
  cmake_build "$src/opus" "$bld/opus" -DOPUS_STATIC_RUNTIME=$crt_static \
    -DOPUS_BUILD_TESTING=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_SHARED_LIBRARY=OFF
}

build_svt-av1() {
  cmake_build "$src/svt-av1" "$bld/svt-av1" ${nasm:+-DCMAKE_ASM_NASM_COMPILER="$nasm"} \
    -DBUILD_APPS=OFF -DBUILD_TESTING=OFF -DSVT_AV1_LTO=OFF
}

build_dav1d() {
  local options=(--prefix="$prefix_n" --libdir=lib --buildtype=release --default-library=static
    -Denable_tools=false -Denable_tests=false -Denable_examples=false)
  rm -rf "$bld/dav1d"
  if [ "$platform" = windows ]; then
    CC=cl native meson setup "$(w "$bld/dav1d")" "$(w "$src/dav1d")" "${options[@]}" -Db_vscrt=$crt
  else
    library_env native meson setup "$bld/dav1d" "$src/dav1d" "${options[@]}"
  fi
  native meson compile -C "$(w "$bld/dav1d")" -j "$jobs"
  native meson install -C "$(w "$bld/dav1d")"
  if [ "$platform" = windows ]; then
    # Meson names the static library libdav1d.a with MSVC too; ffmpeg looks for dav1d.lib
    mv -f "$prefix/lib/libdav1d.a" "$prefix/lib/dav1d.lib"
  fi
}

build_zimg() {
  # zimg has no CMake or Meson build, only autotools and a Visual Studio project
  if [ "$platform" != windows ]; then
    (cd "$src/zimg" && ./autogen.sh)
    rm -rf "$bld/zimg"
    mkdir -p "$bld/zimg"
    # zimg.pc names its C++ runtime from STL_LIBS: -lstdc++ unless told,
    # which macOS lacks
    (cd "$bld/zimg" && library_env "$src/zimg/configure" --prefix="$prefix" --libdir="$prefix/lib" \
      --enable-static --disable-shared --with-pic $([ "$platform" = macos ] && echo STL_LIBS=-lc++))
    make -C "$bld/zimg" -j "$jobs"
    make -C "$bld/zimg" install
    if [ "$platform" = linux ]; then
      # zimg calls libm, which a static libstdc++ does not bring along
      sed -i '/^Libs.private:/ s/$/ -lm/' "$prefix/lib/pkgconfig/zimg.pc"
    fi
    return
  fi
  local toolset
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
  local options=()
  # On Linux the dispatcher looks for Intel's runtime by its bare name, then
  # in MFX_MODULES_DIR, by default the prefix's lib folder of this build
  [ "$platform" = linux ] && options+=(-DMFX_MODULES_DIR=/usr/lib/x86_64-linux-gnu)
  cmake_build "$src/libvpl" "$bld/libvpl" ${options[@]+"${options[@]}"} \
    -DBUILD_TESTS=OFF -DBUILD_EXAMPLES=OFF -DINSTALL_EXAMPLES=OFF -DBUILD_EXPERIMENTAL=ON
  local pc=$prefix/lib/pkgconfig/vpl.pc
  case $platform in
    windows)
      # vpl.pc finds itself through ${pcfiledir}, which MSYS2's pkgconf gives as /f/...; cl cannot read that
      sed -i "s|^prefix=.*|prefix=$prefix_n|; s|^libdir=.*|libdir=\${prefix}/lib|; s|^includedir=.*|includedir=\${prefix}/include|" "$pc"
      # The static dispatcher reads the registry (advapi32) and calls StringFromGUID2 (ole32)
      sed -i 's|^Libs.private:.*|Libs.private: -ladvapi32 -lole32|' "$pc" ;;
    linux)
      # The dispatcher is C++ and loads the runtime with dlopen; vpl.pc lists neither
      grep -v '^Libs.private:' "$pc" > "$pc.new"
      echo "Libs.private: -lstdc++ -ldl -lpthread" >> "$pc.new"
      mv "$pc.new" "$pc" ;;
  esac
}

build_x265() {
  local s=$src/x265/source b=$bld/x265 lib=libx265.a
  local common=(${nasm:+-DCMAKE_ASM_NASM_COMPILER="$nasm"} -DENABLE_SHARED=OFF -DENABLE_CLI=OFF)
  [ "$platform" = windows ] && lib=x265-static.lib
  # x265 compiles with -ffast-math when the compiler takes it. Against
  # glibc 2.28's headers that calls __pow_finite and its kin, which glibc
  # 2.31 and later keep for old programs only, so a link on a newer
  # distribution would fail.
  [ "$platform" = linux ] && common+=(-DCC_HAS_FAST_MATH=OFF)
  rm -rf "$b"
  library_env native cmake -S "$(w "$s")" -B "$(w "$b/12bit")" "${cmake_common[@]}" "${common[@]}" \
    -DHIGH_BIT_DEPTH=ON -DMAIN12=ON -DEXPORT_C_API=OFF
  native cmake --build "$(w "$b/12bit")" -j "$jobs"
  library_env native cmake -S "$(w "$s")" -B "$(w "$b/10bit")" "${cmake_common[@]}" "${common[@]}" \
    -DHIGH_BIT_DEPTH=ON -DEXPORT_C_API=OFF
  native cmake --build "$(w "$b/10bit")" -j "$jobs"
  cp "$b/12bit/$lib" "$b/main12-$lib"
  cp "$b/10bit/$lib" "$b/main10-$lib"
  library_env native cmake -S "$(w "$s")" -B "$(w "$b/8bit")" "${cmake_common[@]}" "${common[@]}" \
    -DEXTRA_LIB="$(w "$b/main10-$lib");$(w "$b/main12-$lib")" -DLINKED_10BIT=ON -DLINKED_12BIT=ON
  native cmake --build "$(w "$b/8bit")" -j "$jobs"
  native cmake --install "$(w "$b/8bit")"
  # One library holds all three bit depths
  case $platform in
    windows)
      merge_libraries "$prefix/lib/x265.lib" "$b/8bit/$lib" "$b/main10-$lib" "$b/main12-$lib"
      rm -f "$prefix/lib/x265-static.lib"
      # x265 reads the registry since 4.2 (RegOpenKeyExA), and x265.pc lists no advapi32
      sed -i 's|^Libs.private:.*|Libs.private: -ladvapi32|' "$prefix/lib/pkgconfig/x265.pc" ;;
    *)
      merge_libraries "$prefix/lib/libx265.a.merged" "$b/8bit/$lib" "$b/main10-$lib" "$b/main12-$lib"
      mv "$prefix/lib/libx265.a.merged" "$prefix/lib/libx265.a" ;;
  esac
  if [ "$platform" = linux ]; then
    # glibc 2.28 keeps pthread_create in libpthread, and x265.pc lists it not
    sed -i '/^Libs.private:/ s/$/ -lpthread/' "$prefix/lib/pkgconfig/x265.pc"
  fi
}

build_headers() {
  make -C "$src/nv-codec-headers" PREFIX="$prefix" install
  if [ "$platform" = windows ]; then
    rm -rf "$prefix/include/AMF"
    cp -r "$src/amf-headers/AMF" "$prefix/include/AMF"
  fi
  rm -rf "$bld/vulkan-headers"
  native cmake -S "$(w "$src/vulkan-headers")" -B "$(w "$bld/vulkan-headers")" -G Ninja \
    -DCMAKE_INSTALL_PREFIX="$prefix_n" -DVULKAN_HEADERS_ENABLE_MODULE=OFF -DVULKAN_HEADERS_ENABLE_TESTS=OFF
  native cmake --install "$(w "$bld/vulkan-headers")"
}

# libdrm's core, static; it loads no drivers
build_libdrm() {
  rm -rf "$bld/libdrm"
  library_env native meson setup "$bld/libdrm" "$src/libdrm" --prefix="$prefix" --libdir=lib \
    --buildtype=release -Ddefault_library=static -Dintel=disabled -Dradeon=disabled \
    -Damdgpu=disabled -Dnouveau=disabled -Dvmwgfx=disabled -Dfreedreno=disabled -Dvc4=disabled \
    -Detnaviv=disabled -Dexynos=disabled -Domap=disabled -Dtegra=disabled -Dcairo-tests=disabled \
    -Dvalgrind=disabled -Dman-pages=disabled -Dtests=false -Dudev=false
  native meson compile -C "$bld/libdrm" -j "$jobs"
  native meson install -C "$bld/libdrm"
}

# libva, shared: ffmpeg is configured and built against it, and the
# bundle's stubs are made from it once ffmpeg is built (libva_stubs below)
build_libva() {
  rm -rf "$bld/libva"
  native meson setup "$bld/libva" "$src/libva" --prefix="$prefix" --libdir=lib --buildtype=release \
    -Ddefault_library=shared -Ddisable_drm=false -Dwith_x11=no -Dwith_glx=no -Dwith_wayland=no \
    -Denable_docs=false
  native meson compile -C "$bld/libva" -j "$jobs"
  native meson install -C "$bld/libva"
  # The stubs call dlopen and pthread_once, which glibc 2.28 keeps in libdl
  # and libpthread
  sed -i 's|^Libs: \(.*\)$|Libs: \1 -ldl -lpthread|' "$prefix/lib/pkgconfig/libva.pc"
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
    declare -f "build_$name" cmake_build library_env merge_libraries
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
      "--extra-cflags=-$crt_flag -I../prefix/include" "--extra-cxxflags=-$crt_flag"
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
    fftools_lib=fftools.lib
    rm -f "$ff/$fftools_lib"
    (cd "$ff" && "$msvc_bin/lib.exe" -nologo -out:$fftools_lib "${members[@]}") ;;
  linux)
    fftools_lib=libfftools.a
    rm -f "$ff/$fftools_lib"
    (cd "$ff" && ar rcs $fftools_lib "${members[@]}") ;;
  macos)
    fftools_lib=libfftools.a
    rm -f "$ff/$fftools_lib"
    (cd "$ff" && libtool -static -o $fftools_lib "${members[@]}") ;;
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
# The libva stubs. Implib.so turns libva.so.2 and libva-drm.so.2 into
# static libraries that hold just the libva functions the bundle calls, and
# no libdrm function, which libva-drm.so.2 also exports. On their first call
# they load the system's libva through libva_loader.c, which falls back
# where libva is missing or older than 2.24: the binaries start without
# libva, and a VA-API call then fails with an error instead of aborting.
libva_stubs() {
  local stubs=$bld/libva-stubs called lib
  rm -rf "$stubs"
  mkdir -p "$stubs"
  called=$(for a in "$next"/lib/*.a "$prefix/lib/libvpl.a"; do nm -u "$a"; done \
    | awk '{ print $2 }' | grep -E '^va[A-Z]' | sort -u)
  for name in $called; do
    grep -q "\"$name\"" "$HERE/libva_loader.c" || die "libva_loader.c has no fallback for $name"
  done
  for lib in libva libva-drm; do
    mkdir -p "$stubs/$lib"
    # Versioned names by their bare name, once: libva exports
    # vaCreateSurfaces@VA_API_0.32.0 and vaCreateSurfaces@@VA_API_0.33.0,
    # and dlsym finds the default one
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
    # GCC 14's own libstdc++.a and libatomic.a, where -lstdc++ and -latomic
    # find them before the system's. ffmpeg's configure adds -latomic to
    # every library, and libatomic.so.1 is GCC's, which a system may lack.
    cp "$(gcc -print-file-name=libstdc++.a)" "$(gcc -print-file-name=libatomic.a)" "$next/lib/"
    for d in $(gcc -print-search-dirs | sed -n 's/^libraries: =//p' | tr ':' ' '); do
      [ -d "$d" ] && system_dirs+=(--system-dir "$d")
    done ;;
  macos)
    system_dirs=(--system-dir "$SDKROOT/usr/lib") ;;
esac
# shellcheck disable=SC2086
bundle_py link-txt --platform "$platform" --config-mak "$(w "$ff/ffbuild/config.mak")" \
  --bundle-lib "$(w "$next/lib")" --prefix-lib "$(w "$prefix/lib")" ${system_dirs[@]+"${system_dirs[@]}"} \
  --out "$(w "$next/link.txt")" fftools $ffmpeg_libs

# The helper links from link.txt alone, which proves link.txt complete
link_args=()
while IFS='=' read -r kind value; do
  case $platform-$kind in
    *-|*-'#'*) ;;
    windows-search) link_args+=("-libpath:$(w "$next/$value")") ;;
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
    bundle_py check-msvc-libs --crt "$crt" --dumpbin "$(w "$msvc_bin/dumpbin.exe")" \
      $(for l in "$next"/lib/*.lib; do w "$l"; done)
    run_logged helper-link "$msvc_bin/link.exe" -nologo -stack:2097152 -out:"$(w "$helper")" \
      "$(w "$ff/remuxkit/tool_main.o")" "${link_args[@]}"
    bundle_py check-imports --platform windows --crt "$crt" --dumpbin "$(w "$msvc_bin/dumpbin.exe")" \
      --link-txt "$(w "$next/link.txt")" "$(w "$helper")"
    # MSVC has no documented way to strip paths from __FILE__, so a build
    # tree under the user's profile would put it in the binaries
    [ -z "${USERPROFILE:-}" ] || bundle_py check-paths --warn --forbid "$(w "$USERPROFILE")" \
      $(for l in "$next"/lib/*.lib "$helper"; do w "$l"; done) ;;
  linux)
    bundle_py check-linux-libs --readelf "$(command -v readelf)" "$next"/lib/*.a
    # A PIE, with only the shared libraries it uses, as rustc links
    run_logged helper-link gcc -pie -Wl,--as-needed -o "$helper" "$ff/remuxkit/tool_main.o" "${link_args[@]}"
    bundle_py check-imports --platform linux --readelf "$(command -v readelf)" \
      --link-txt "$next/link.txt" "$helper"
    # nasm names each source by its full path in the object's file symbol,
    # which no flag maps; in the image that is /work, never a user's home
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
case $platform in
  windows|linux)
    licence zlib LICENSE
    licence vulkan-headers LICENSE.md LICENSES/Apache-2.0.txt LICENSES/MIT.txt
    licence libvpl LICENSE third-party-programs.txt ;;
esac
if [ "$platform" = linux ]; then
  licence libva COPYING
  licence implib-so LICENSE.txt
  # libstdc++ and libatomic are GCC's runtime: GPLv3 with the GCC Runtime
  # Library Exception
  mkdir -p "$next/licences/gcc-runtime"
  cp /usr/share/licenses/gcc/COPYING3 /usr/share/licenses/gcc/COPYING.RUNTIME "$next/licences/gcc-runtime/"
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
case $platform in
  windows)
    ninja_builds=(zlib=zlib opus=opus svt-av1=svt-av1 dav1d=dav1d libvpl=libvpl
      x265=x265/8bit x265=x265/10bit x265=x265/12bit) ;;
  linux)
    ninja_builds=(zlib=zlib opus=opus svt-av1=svt-av1 dav1d=dav1d libvpl=libvpl libdrm=libdrm
      x265=x265/8bit x265=x265/10bit x265=x265/12bit) ;;
  macos)
    ninja_builds=(opus=opus svt-av1=svt-av1 dav1d=dav1d
      x265=x265/8bit x265=x265/10bit x265=x265/12bit) ;;
esac
build_args=()
for b in "${ninja_builds[@]}"; do
  build_args+=(--build "${b%%=*}=$(w "$bld/${b#*=}")=$(w "$src/${b%%=*}")")
done
bundle_py notices --tree "$(w "$ff")" --prefix "$(w "$prefix")" --ninja "$(native_tool ninja)" \
  "${build_args[@]}" --out "$(w "$next/licences/permissive-notices.txt")"

# --- The manifest -------------------------------------------------------

compiler=$cc_version
if grep -q '^#define CONFIG_FFV1_VULKAN_ENCODER 1' "$ff/config_components.h"; then spirv=yes; else spirv=no; fi
[ "$spirv" = no ] || die "configure found a SPIR-V compiler"
{
  echo "bundle=$bundle_id"
  echo "target=$target"
  echo "ffmpeg=$ffmpeg_version"
  [ "$platform" != windows ] || echo "crt=$crt"
  [ "$platform" != macos ] || echo "macos_target=$MACOS_TARGET"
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
