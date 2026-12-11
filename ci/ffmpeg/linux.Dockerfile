# The Linux bundle's build image: manylinux_2_28 (AlmaLinux 8, glibc 2.28,
# gcc-toolset-14), pinned by digest, with the tools build.sh needs that it
# lacks. ci/ffmpeg/linux-docker.sh builds and runs it.
FROM quay.io/pypa/manylinux_2_28_x86_64@sha256:0f9ea13290d1f6b5c77cffbade29e127b0b1905a240afa4d79a18f5276c1a08d
RUN dnf install -y nasm && dnf clean all
# pipx installs meson and ninja into /usr/local/bin. meson's version is
# also pinned in build.sh
RUN pipx install meson==1.12.1 && pipx install ninja==1.13.2
