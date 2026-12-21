#!/bin/sh
# Builds the release archive in an Ubuntu 24.04 container (podman):
#   release/make.sh [work dir]          glibc build (default /var/tmp/underchat-release)
#   FLAVOR=musl release/make.sh [dir]   musl build (default /var/tmp/underchat-release-musl)
# The archive and its checksum land in <work dir>/out. Needs ~25 GB there
# the first time (WebRTC, TDLib); later runs reuse the finished steps — delete
# <work dir>/cache/marks/src (and chat, helpers, tgcall) to build new code.
set -eu
src=$(cd "$(dirname "$0")/.." && pwd)
flavor=${FLAVOR:-glibc}
case $flavor in
    glibc) image=underchat-build file=Containerfile ;;
    musl) image=underchat-build-musl file=Containerfile.musl ;;
    *) echo "FLAVOR is glibc or musl" >&2; exit 1 ;;
esac
work=${1:-/var/tmp/underchat-release$([ "$flavor" = musl ] && echo -musl)}
mkdir -p "$work/cache" "$work/out"
# the build image, once (/dev/mqueue: kernels without POSIX message queues)
if ! podman image exists $image; then
    mkdir -p "$work/mq"
    podman build -q -t $image -v "$work/mq:/dev/mqueue" -f "$src/release/$file" "$src/release"
fi
exec podman run --rm --memory 20g --mount type=tmpfs,destination=/dev/mqueue \
    -e JOBS="${JOBS:-12}" -v "$src:/src:ro" -v "$work/cache:/cache" -v "$work/out:/out" \
    $image bash /src/release/build.sh
