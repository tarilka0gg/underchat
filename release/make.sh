#!/bin/sh
# Builds the release archive in an Ubuntu 24.04 container (podman):
#   release/make.sh [work dir]   (default /var/tmp/underchat-release)
# The archive and its checksum land in <work dir>/out. Needs ~25 GB there
# the first time (WebRTC, TDLib); later runs reuse the finished steps — delete
# <work dir>/cache/marks/src (and chat, helpers, tgcall) to build new code.
set -eu
src=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-/var/tmp/underchat-release}
mkdir -p "$work/cache" "$work/out"
# the build image, once (/dev/mqueue: kernels without POSIX message queues)
if ! podman image exists underchat-build; then
    mkdir -p "$work/mq"
    podman build -q -t underchat-build -v "$work/mq:/dev/mqueue" -f "$src/release/Containerfile" "$src/release"
fi
exec podman run --rm --memory 20g --mount type=tmpfs,destination=/dev/mqueue \
    -e JOBS="${JOBS:-12}" -v "$src:/src:ro" -v "$work/cache:/cache" -v "$work/out:/out" \
    underchat-build bash /src/release/build.sh
