#!/bin/sh
# Build libdave (Discord's end-to-end voice encryption, MIT) and the mlspp
# version it pins (BSD-2), against the system OpenSSL, into
# ~/.cache/underchat-build/dave-prefix. Once; later runs return at once.
set -eu
top=${DAVE_BUILD:-$HOME/.cache/underchat-build}
prefix=$top/dave-prefix
[ -f "$prefix/lib/libdave.a" ] && exit 0
mkdir -p "$top/src"
cd "$top/src"
[ -d libdave ] || git clone -q https://github.com/discord/libdave.git
mls=$(sed -n 's/.*"version-string": "\([0-9a-f]*\)".*/\1/p' libdave/cpp/vcpkg-alts/overlay-ports/mlspp/vcpkg.json)
if [ ! -d mlspp ]; then
    git clone -q https://github.com/cisco/mlspp.git
    (cd mlspp && git checkout -q "$mls")
fi
# libdave doesn't use these (and they trip newer compilers), as its vcpkg port does
sed -i '/add_subdirectory(mls_ds)/d; /add_subdirectory(mls_vectors)/d' mlspp/lib/CMakeLists.txt
cmake -S mlspp -B mlspp-build -G Ninja -DCMAKE_BUILD_TYPE=Release -DDISABLE_GREASE=ON -DMLS_CXX_NAMESPACE=mlspp \
    -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DTESTING=OFF >/dev/null
cmake --build mlspp-build >/dev/null
cmake --install mlspp-build >/dev/null
cmake -S libdave/cpp -B libdave-build -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_PREFIX_PATH="$prefix" \
    -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_POSITION_INDEPENDENT_CODE=ON >/dev/null
cmake --build libdave-build >/dev/null
cmake --install libdave-build >/dev/null
