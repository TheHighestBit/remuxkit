# The build functions of the bundle's libraries. build.sh sources this file
# and runs each build_<name> through build_library. The functions read
# build.sh's globals, such as platform, src, bld, prefix and cmake_common.

# Runs a library's build system with extra C and C++ compiler options.
# Each build system picks its own optimisation level.
# Linux gets -fPIC. The PIE that rustc links needs every object to be
# position-independent. Only SVT-AV1, libvpl and x265 turn that on
# themselves.
# -ffile-prefix-map keeps this build tree out of __FILE__. SVT-AV1 and
# libopus are compiled by absolute path. Their assertion messages would
# otherwise name the build tree. On a Mac that is under the user's home.
library_env() {
  local options="-ffile-prefix-map=$work/="
  case $platform in
    linux) CFLAGS="-fPIC $options" CXXFLAGS="-fPIC $options" "$@" ;;
    macos) CFLAGS="$options" CXXFLAGS="$options" "$@" ;;
    *) "$@" ;;
  esac
}

# Configures and compiles a CMake project with cmake_common
cmake_compile() {
  local s=$1 b=$2
  shift 2
  library_env native cmake -S "$(native_form "$s")" -B "$(native_form "$b")" "${cmake_common[@]}" "$@"
  native cmake --build "$(native_form "$b")" -j "$jobs"
}

cmake_build() {
  rm -rf "$2"
  cmake_compile "$@"
  native cmake --install "$(native_form "$2")"
}

meson_build() {
  local s=$1 b=$2
  shift 2
  rm -rf "$b"
  native meson setup "$(native_form "$b")" "$(native_form "$s")" --prefix="$prefix_native" --libdir=lib \
    --buildtype=release "$@"
  native meson compile -C "$(native_form "$b")" -j "$jobs"
  native meson install -C "$(native_form "$b")"
}

# A static library merged from several, as x265's own multilib scripts do
merge_libraries() {
  local into=$1
  shift
  case $platform in
    windows)
      native "$msvc_bin/lib.exe" -nologo -ignore:4006 -ignore:4221 -out:"$(native_form "$into")" \
        $(native_form "$@") ;;
    linux)
      { echo "CREATE $into"; for l in "$@"; do echo "ADDLIB $l"; done; echo SAVE; echo END; } | ar -M ;;
    macos)
      libtool -static -o "$into" "$@" ;;
  esac
}

build_zlib() {
  cmake_build "$src/zlib" "$bld/zlib" -DZLIB_BUILD_SHARED=OFF -DZLIB_BUILD_TESTING=OFF
  if [ "$platform" = windows ]; then
    # The static library is libzs.lib, but zlib.pc names -lz
    sed -i 's/ -lz$/ -llibzs/' "$prefix/lib/pkgconfig/zlib.pc"
  fi
}

build_opus() {
  # libopus overrides CMAKE_MSVC_RUNTIME_LIBRARY with its own value, taken
  # from OPUS_STATIC_RUNTIME
  cmake_build "$src/opus" "$bld/opus" -DOPUS_STATIC_RUNTIME=$crt_static \
    -DOPUS_BUILD_TESTING=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_SHARED_LIBRARY=OFF
}

build_svt-av1() {
  cmake_build "$src/svt-av1" "$bld/svt-av1" ${nasm:+-DCMAKE_ASM_NASM_COMPILER="$nasm"} \
    -DBUILD_APPS=OFF -DBUILD_TESTING=OFF -DSVT_AV1_LTO=OFF
  if [ "$platform" = windows ]; then
    # SvtAv1Enc.pc undefines EB_DLL for a static link, and nothing defines
    # it. ffmpeg's configure hands -UEB_DLL to link.exe too. link.exe warns
    # of an option it does not know. Since ffmpeg 9.0, configure takes that
    # warning for a failed check
    sed -i '/^Cflags.private:/d' "$prefix/lib/pkgconfig/SvtAv1Enc.pc"
  fi
}

build_dav1d() {
  local options=(--default-library=static -Denable_tools=false -Denable_tests=false -Denable_examples=false)
  if [ "$platform" = windows ]; then
    CC=cl meson_build "$src/dav1d" "$bld/dav1d" "${options[@]}" -Db_vscrt=$crt
    # Meson names the static library libdav1d.a with MSVC too. ffmpeg looks
    # for dav1d.lib
    mv -f "$prefix/lib/libdav1d.a" "$prefix/lib/dav1d.lib"
  else
    library_env meson_build "$src/dav1d" "$bld/dav1d" "${options[@]}"
  fi
}

build_zimg() {
  # zimg has no CMake or Meson build, only autotools and a Visual Studio project
  if [ "$platform" != windows ]; then
    (cd "$src/zimg" && ./autogen.sh)
    rm -rf "$bld/zimg"
    mkdir -p "$bld/zimg"
    # zimg.pc takes its C++ runtime from STL_LIBS. The default is -lstdc++,
    # and macOS has no libstdc++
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
  # The project sets no C runtime. It compiles with /Zi, so its objects
  # name a PDB in this build tree. A link without that tree warns LNK4099.
  # This props file is imported after the project's own settings. It sets
  # the runtime and turns off debug information.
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
  # The project compiles Release with /GL. link.exe would compile those
  # objects again at remuxkit's link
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
prefix=$prefix_native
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
  # in MFX_MODULES_DIR. MFX_MODULES_DIR defaults to this build's prefix/lib
  [ "$platform" = linux ] && options+=(-DMFX_MODULES_DIR=/usr/lib/x86_64-linux-gnu)
  cmake_build "$src/libvpl" "$bld/libvpl" ${options[@]+"${options[@]}"} \
    -DBUILD_TESTS=OFF -DBUILD_EXAMPLES=OFF -DINSTALL_EXAMPLES=OFF -DBUILD_EXPERIMENTAL=ON
  local pc=$prefix/lib/pkgconfig/vpl.pc
  case $platform in
    windows)
      # vpl.pc locates itself through ${pcfiledir}. MSYS2's pkgconf expands
      # that to /f/..., and cl cannot read such a path
      sed -i "s|^prefix=.*|prefix=$prefix_native|; s|^libdir=.*|libdir=\${prefix}/lib|; s|^includedir=.*|includedir=\${prefix}/include|" "$pc"
      # The static dispatcher reads the registry (advapi32) and calls StringFromGUID2 (ole32)
      sed -i 's|^Libs.private:.*|Libs.private: -ladvapi32 -lole32|' "$pc" ;;
    linux)
      # The dispatcher is C++ and loads the runtime with dlopen. vpl.pc
      # lists neither libstdc++ nor libdl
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
  # glibc 2.28's headers, -ffast-math calls __pow_finite and its kin. glibc
  # 2.31 and later keep those for old programs only. A link on a newer
  # distribution would fail.
  [ "$platform" = linux ] && common+=(-DCC_HAS_FAST_MATH=OFF)
  rm -rf "$b"
  cmake_compile "$s" "$b/12bit" "${common[@]}" -DHIGH_BIT_DEPTH=ON -DMAIN12=ON -DEXPORT_C_API=OFF
  cmake_compile "$s" "$b/10bit" "${common[@]}" -DHIGH_BIT_DEPTH=ON -DEXPORT_C_API=OFF
  cp "$b/12bit/$lib" "$b/main12-$lib"
  cp "$b/10bit/$lib" "$b/main10-$lib"
  cmake_compile "$s" "$b/8bit" "${common[@]}" \
    -DEXTRA_LIB="$(native_form "$b/main10-$lib");$(native_form "$b/main12-$lib")" \
    -DLINKED_10BIT=ON -DLINKED_12BIT=ON
  native cmake --install "$(native_form "$b/8bit")"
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
    # glibc 2.28 keeps pthread_create in libpthread. x265.pc does not list
    # libpthread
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
  native cmake -S "$(native_form "$src/vulkan-headers")" -B "$(native_form "$bld/vulkan-headers")" -G Ninja \
    -DCMAKE_INSTALL_PREFIX="$prefix_native" -DVULKAN_HEADERS_ENABLE_MODULE=OFF -DVULKAN_HEADERS_ENABLE_TESTS=OFF
  native cmake --install "$(native_form "$bld/vulkan-headers")"
}

# libdrm's core, static. It loads no drivers
build_libdrm() {
  library_env meson_build "$src/libdrm" "$bld/libdrm" -Ddefault_library=static \
    -Dintel=disabled -Dradeon=disabled -Damdgpu=disabled -Dnouveau=disabled -Dvmwgfx=disabled \
    -Dfreedreno=disabled -Dvc4=disabled -Detnaviv=disabled -Dexynos=disabled -Domap=disabled \
    -Dtegra=disabled -Dcairo-tests=disabled -Dvalgrind=disabled -Dman-pages=disabled -Dtests=false \
    -Dudev=false
}

# libva, shared. ffmpeg is configured and built against it. libva_stubs in
# build.sh makes the bundle's stubs from it once ffmpeg is built
build_libva() {
  meson_build "$src/libva" "$bld/libva" -Ddefault_library=shared -Ddisable_drm=false \
    -Dwith_x11=no -Dwith_glx=no -Dwith_wayland=no -Denable_docs=false
  # The stubs call dlopen and pthread_once, which glibc 2.28 keeps in libdl
  # and libpthread
  sed -i 's|^Libs: \(.*\)$|Libs: \1 -ldl -lpthread|' "$prefix/lib/pkgconfig/libva.pc"
}
