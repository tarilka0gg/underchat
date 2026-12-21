#!/bin/sh
# Build TDLib (Boost licence) at a pinned upstream commit, for uc-telegram
# only: messages of kinds newer than the system TDLib knows show up as
# "unsupported" there. Into ~/.cache/underchat-build/tdlib-<rev>; install.sh
# puts libtdjson next to the helper (found through its rpath $ORIGIN). The
# system TDLib is not touched. Prints the prefix.
set -eu
rev=8644103bf68c369840f5a63bc24a81aae795f709 # 1.8.72
base=${UNDERCHAT_BUILD:-$HOME/.cache/underchat-build}
prefix=$base/tdlib-$rev
if [ ! -f "$prefix/lib/libtdjson.so" ]; then
    src=$base/src/td-$rev
    if [ ! -f "$src/CMakeLists.txt" ]; then
        mkdir -p "$base/src"
        tmp=$(mktemp -d)
        curl -sL "https://codeload.github.com/tdlib/td/tar.gz/$rev" | tar xz -C "$tmp"
        mv "$tmp/td-$rev" "$src"
        rmdir "$tmp"
    fi
    # about 2 GB of memory a compile job: not more jobs than that allows
    mem=$(awk '/MemAvailable/ {print int($2 / 2000000)}' /proc/meminfo)
    jobs=$(nproc)
    [ "$mem" -lt "$jobs" ] && jobs=$mem
    [ "$jobs" -lt 1 ] && jobs=1
    cmake -S "$src" -B "$base/td-build-$rev" -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX="$prefix" -DTD_ENABLE_LTO=OFF -DTD_INSTALL_STATIC_LIBRARIES=OFF >&2
    cmake --build "$base/td-build-$rev" --target tdjson -j "$jobs" >&2
    b=$base/td-build-$rev
    mkdir -p "$prefix/lib" "$prefix/include/td/telegram"
    cp -P "$b"/libtdjson.so* "$prefix/lib/"
    cp "$src/td/telegram/td_json_client.h" "$b/td/telegram/tdjson_export.h" "$prefix/include/td/telegram/"
fi
echo "$prefix"
