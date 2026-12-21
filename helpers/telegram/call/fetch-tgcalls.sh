#!/bin/sh
# Fetch tgcalls (LGPL-3) at the commit telegram-desktop 6.6.2 uses, which
# matches the system tg_owt. Into ~/.cache/underchat-build/src/tgcalls.
set -eu
rev=24876ebca7da10f92dc972225734337f9e793054
dest=${TGCALLS_DIR:-$HOME/.cache/underchat-build/src/tgcalls}
if [ ! -f "$dest/tgcalls/Instance.h" ]; then
    mkdir -p "$(dirname "$dest")"
    tmp=$(mktemp -d)
    curl -sL "https://codeload.github.com/TelegramMessenger/tgcalls/tar.gz/$rev" | tar xz -C "$tmp"
    mv "$tmp/tgcalls-$rev" "$dest"
    rmdir "$tmp"
fi
# our change: a test-pattern camera ("uc_test_pattern"), applied once
here=$(cd "$(dirname "$0")" && pwd)
if ! grep -q uc_test_pattern "$dest/tgcalls/VideoCaptureInterfaceImpl.cpp"; then
    patch -d "$dest" -p1 -s < "$here/test-pattern.patch"
fi
