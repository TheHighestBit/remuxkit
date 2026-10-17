# The Linux bundle's build image: manylinux_2_28 (AlmaLinux 8, glibc 2.28,
# gcc-toolset-14), pinned by digest, with the tools build.sh needs that it
# lacks. ci/ffmpeg/linux-docker.sh builds and runs it.
FROM quay.io/pypa/manylinux_2_28_x86_64@sha256:1e7b8460ad8fb3fb0fbe1cd818845159ac896b4fd17452d56e892c291f3b97a8
RUN dnf install -y nasm && dnf clean all
# pipx installs meson and ninja into /usr/local/bin. meson's version is
# also pinned in build.sh
RUN pipx install meson==1.12.1 && pipx install ninja==1.13.0
