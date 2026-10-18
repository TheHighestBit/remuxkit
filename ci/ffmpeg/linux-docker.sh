#!/usr/bin/env bash
# Builds the Linux bundle with build.sh in ci/ffmpeg/linux.Dockerfile's image,
# passing its arguments on. Runs from Git Bash on Windows or from a shell
# with Docker on Linux or macOS.
#
# The build tree lives in the Docker volume remuxkit-ffmpeg-linux, where it
# stays between runs. The bundle and the downloads land in the repository.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)

command -v docker >/dev/null || { echo "linux-docker.sh: docker is missing" >&2; exit 1; }

# The image's tag is a hash of the Dockerfile, so an edit builds a new image.
# macOS has shasum, not sha256sum
tag=remuxkit-ffmpeg-linux:$( (sha256sum 2>/dev/null || shasum -a 256) < "$HERE/linux.Dockerfile" | cut -c1-12)
if ! docker image inspect "$tag" >/dev/null 2>&1; then
  docker build -t "$tag" - < "$HERE/linux.Dockerfile"
fi

owner=
case $(uname -s) in
  MSYS_NT*|MINGW*)
    # Git Bash would turn /repo into a Windows path
    export MSYS_NO_PATHCONV=1
    repo=$(cygpath -m "$REPO") ;;
  Linux)
    # The build runs as the image's root. On a Linux host the files it
    # writes into the repository are handed back to the caller.
    repo=$REPO
    owner="$(id -u):$(id -g)" ;;
  *) repo=$REPO ;;
esac
docker run --rm -e OWNER="$owner" -v "$repo:/repo" -v remuxkit-ffmpeg-linux:/work "$tag" bash -c '
  bash /repo/ci/ffmpeg/build.sh --portable --work /work "$@"
  rc=$?
  [ -z "$OWNER" ] || chown -R "$OWNER" /repo/ffmpeg-bundle /repo/ci/ffmpeg/dl
  exit $rc' build.sh "$@"
