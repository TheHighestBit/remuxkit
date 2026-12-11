# 1.0 blockers
- Chapter editing.
- Bump ffmpeg to 9.1 and svt-av1-hdr to 4.3.1.
- Create an "expert" mode encoder options editor.
- Go over user facing strings.
- Clean up CI pipeline.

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
   Binaries you give away need the Rust crates' notices first: install
   cargo-about with `cargo install cargo-about --version 0.9.3 --locked --features cli`
   and run `bash ci/notices/crates.sh` before the build.

# Licence

remuxkit's source code is licensed under either of

- the MIT licence ([LICENSE-MIT](LICENSE-MIT)), or
- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)),

at your option.

The `remuxkit` and `remuxkit-cli` binaries link ffmpeg and x265. Both are
licensed under the GPL, so each binary as a whole is licensed under the GNU
General Public License, version 3 or later ([COPYING](COPYING)).
`remuxkit-cli licences` prints the notices of what remuxkit's binaries link
and embed. Each release publishes remuxkit's source beside the binaries. It
also publishes the source of the ffmpeg build the binaries link.

The binaries contain encoders and decoders for HEVC, H.264, AAC, AC-3 and
other formats. These codecs may be covered by patents in some countries.
None of this is legal advice.
