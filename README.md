# Backlog
- Explore DV P7 encoding that combines FEL into the base layer. Like vapoursynth does it.
- DV and HDR10+ with AV1

# Building from source

1. Get the ffmpeg bundle. When `ci/ffmpeg/bundles.txt` lists a prebuilt bundle
   for the bundle id in `ci/ffmpeg/pins.txt`, fetch it with
   `bash ci/ffmpeg/fetch.sh` (from Git Bash on Windows). Otherwise build it:
   - Windows: install Visual Studio 2022 or newer with "Desktop development
     with C++", Python 3, and [MSYS2](https://www.msys2.org/) with
     `pacman -S --needed make nasm pkgconf diffutils git mingw-w64-x86_64-nasm`.
     Then run `ci\ffmpeg\msvc-env.bat`.
   - Linux: install the build tools (on Debian or Ubuntu,
     `sudo apt install build-essential nasm cmake ninja-build meson pkg-config autoconf automake libtool curl git xz-utils bzip2 python3`),
     then run `bash ci/ffmpeg/build.sh`. If you want to build as the CI does it, install Docker and run `ci/ffmpeg/linux-docker.sh`
     instead.
   - macOS: install the Command Line Tools (`xcode-select --install`) or
     Xcode, and `brew install cmake meson ninja pkgconf autoconf automake libtool`,
     then run `bash ci/ffmpeg/build.sh`.
2. Run `cargo build --release`. The binaries are in `target/release`.
