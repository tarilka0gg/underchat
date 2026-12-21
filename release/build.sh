#!/bin/bash
# Builds a self-contained underchat release inside the build image
# (release/Containerfile, Ubuntu 24.04; glibc 2.39: Ubuntu 24.04, Debian 13, Fedora 40 and newer). Run by
# release/make.sh; /src is the source (read-only), /cache keeps every
# finished step, /out gets the archive. Each stage leaves a mark in /cache and
# is skipped the next time, so a failed run continues where it stopped.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive HOME=/cache/home
mkdir -p "$HOME" /cache/marks
done_() { [ -f "/cache/marks/$1" ]; }
mark() { touch "/cache/marks/$1"; }
jobs=${JOBS:-12}

P=/cache/prefix
export PKG_CONFIG_PATH=$P/lib/pkgconfig:$P/lib/x86_64-linux-gnu/pkgconfig CMAKE_PREFIX_PATH=$P
mkdir -p "$P" /cache/src

# Rust and Go
if ! done_ toolchains; then
    curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain stable >/dev/null
    curl -fsSL https://go.dev/dl/go1.27.3.linux-amd64.tar.gz | tar xz -C /cache
    mark toolchains
fi
export PATH=$HOME/.cargo/bin:/cache/go/bin:$PATH

# yyjson (MIT), static
if ! done_ yyjson; then
    cd /cache/src && rm -rf yyjson
    git clone -q --depth 1 --branch 0.12.0 https://github.com/ibireme/yyjson.git
    cmake -S yyjson -B yyjson/b -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=$P \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DBUILD_SHARED_LIBS=OFF >/dev/null
    cmake --build yyjson/b >/dev/null && cmake --install yyjson/b >/dev/null
    mark yyjson
fi

# rnnoise (BSD-3), static, as Telegram Desktop builds it
if ! done_ rnnoise; then
    cd /cache/src && rm -rf rnnoise
    git clone -q https://github.com/desktop-app/rnnoise.git
    cmake -S rnnoise -B rnnoise/b -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_POSITION_INDEPENDENT_CODE=ON >/dev/null
    cmake --build rnnoise/b >/dev/null
    install -D -m644 rnnoise/include/rnnoise.h $P/include/rnnoise.h
    install -D -m644 "$(find rnnoise/b -name 'librnnoise.a' | head -1)" $P/lib/librnnoise.a
    echo "rnnoise $(git -C rnnoise rev-parse HEAD)" >> /cache/versions
    mark rnnoise
fi

# tg_owt (WebRTC for Telegram, BSD-3) at the commit tgcalls is used with;
# abseil, crc32c, libsrtp and libyuv from its own submodules
TG_OWT=26068e29bfa8d74a9dc9c8f7f94172fafbc262b8
if ! done_ tg_owt; then
    cd /cache/src && rm -rf tg_owt
    git clone -q https://github.com/desktop-app/tg_owt.git
    git -C tg_owt checkout -q $TG_OWT
    git -C tg_owt submodule update -q --init --recursive
    cmake -S tg_owt -B tg_owt/b -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=$P \
        -DBUILD_SHARED_LIBS=OFF -DTG_OWT_USE_X11=OFF -DTG_OWT_USE_PIPEWIRE=OFF >/dev/null
    cmake --build tg_owt/b -j "$jobs" >/dev/null
    cmake --install tg_owt/b >/dev/null
    mark tg_owt
fi

# the source, writable, without what a local build left
if ! done_ src; then
    mkdir -p /cache/uc # over the last copy: its target/ stays for an incremental build
    (cd /src && git -c safe.directory=/src ls-files -z -co --exclude-standard | xargs -0 cp --parents -t /cache/uc)
    mark src
fi
cd /cache/uc
export UNDERCHAT_BUILD=/cache/build DAVE_BUILD=/cache/build TGCALLS_DIR=/cache/build/src/tgcalls
O=/cache/uc/target/release

if ! done_ chat; then
    cargo build --release --locked --quiet
    mark chat
fi
if ! done_ tdlib; then
    helpers/telegram/build-tdlib.sh >/dev/null
    mark tdlib
fi
tdlib=$(helpers/telegram/build-tdlib.sh)
if ! done_ helpers; then
    make -s -C helpers OUT=$O TDLIB="$tdlib" DAVE=/cache/build/dave-prefix CC="cc -I$P/include -L$P/lib" LINK_CXX="c++ -L$P/lib"
    (cd helpers/whatsapp && CGO_ENABLED=0 go build -trimpath -o $O/uc-whatsapp .)
    mark helpers
fi
if ! done_ tgcall; then
    helpers/telegram/call/fetch-tgcalls.sh
    cmake -S helpers/telegram/call -B target/tgcall -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DTGCALLS_DIR=$TGCALLS_DIR -DCMAKE_CXX_FLAGS="-I$P/include" -DCMAKE_EXE_LINKER_FLAGS="-L$P/lib" >/dev/null
    cmake --build target/tgcall -j "$jobs" >/dev/null
    cp target/tgcall/uc-tgcall $O/
    mark tgcall
fi

# the folder: programs, their libraries in lib/ (everything but glibc and
# ALSA, whose plugins must match the system's; GPU drivers are loaded from
# the system by the bundled loaders), tools/ with ffmpeg,
# ffprobe, pango-view and the emoji font
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=underchat-$version-linux-x86_64
D=/cache/$name
rm -rf "$D" && mkdir -p "$D/lib" "$D/tools/fonts" "$D/licenses"
for f in chat uc-telegram uc-tgs uc-tgcall uc-discord uc-dcvoice uc-whatsapp; do
    install -m755 $O/$f "$D/$f"
done
install -m755 helpers/discord/uc-captcha "$D/uc-captcha"
cp -L "$tdlib"/lib/libtdjson.so.* "$D/lib/"
install -m755 /usr/bin/ffmpeg /usr/bin/ffprobe /usr/bin/pango-view "$D/tools/"
cp /usr/share/fonts/truetype/noto/NotoColorEmoji.ttf "$D/tools/fonts/"
cat > "$D/tools/fonts.conf" <<'EOF'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<!-- the system's fonts, and the emoji font that comes with underchat -->
<fontconfig>
  <include ignore_missing="yes">/etc/fonts/fonts.conf</include>
  <dir prefix="relative">fonts</dir>
</fontconfig>
EOF
skip='^(linux-vdso|ld-linux-x86-64|libc|libm|libdl|libpthread|librt|libresolv|libutil|libasound)\.so'
bundle() { # copy the libraries $1 needs (and theirs) into lib/
    ldd "$1" | awk '/=> \//{print $1, $3}' | while read -r soname path; do
        echo "$soname" | grep -Eq "$skip" && continue
        [ -e "$D/lib/$soname" ] || cp -L "$path" "$D/lib/$soname"
    done
}
for f in "$D"/chat "$D"/uc-* "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view; do
    if file "$f" | grep -q 'ELF.*dynamic'; then bundle "$f"; fi
done
for f in "$D"/lib/*.so*; do bundle "$f"; done
for f in "$D"/chat "$D"/uc-*; do
    if file "$f" | grep -q 'ELF.*dynamic'; then patchelf --set-rpath '$ORIGIN/lib' "$f"; fi
done
for f in "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view; do patchelf --set-rpath '$ORIGIN/../lib' "$f"; done
for f in "$D"/lib/*.so*; do patchelf --set-rpath '$ORIGIN' "$f"; done
strip --strip-unneeded "$D"/lib/*.so* "$D"/chat "$D"/uc-telegram "$D"/uc-tgs "$D"/uc-tgcall "$D"/uc-discord "$D"/uc-dcvoice 2>/dev/null || true

# licences of what is inside
cp LICENSE "$D/licenses/underchat.txt"
for pkg in $(for f in "$D"/lib/*.so* "$D"/tools/ffmpeg "$D"/tools/pango-view; do dpkg -S "$(readlink -f /usr/lib/x86_64-linux-gnu/$(basename "$f") 2>/dev/null || echo /usr/bin/$(basename "$f"))" 2>/dev/null | cut -d: -f1; done | sort -u); do
    if [ -f "/usr/share/doc/$pkg/copyright" ]; then cp "/usr/share/doc/$pkg/copyright" "$D/licenses/$pkg.txt"; fi
done
cp /usr/share/doc/fonts-noto-color-emoji/copyright "$D/licenses/fonts-noto-color-emoji.txt"
cp "/cache/build/src/td-"*/LICENSE_1_0.txt "$D/licenses/tdlib.txt" 2>/dev/null || true
cp $TGCALLS_DIR/LICENSE "$D/licenses/tgcalls.txt" 2>/dev/null || true
cp /cache/src/tg_owt/LICENSE "$D/licenses/tg_owt.txt" 2>/dev/null || true
cp /cache/src/rnnoise/COPYING "$D/licenses/rnnoise.txt" 2>/dev/null || true
cp /cache/src/yyjson/LICENSE "$D/licenses/yyjson.txt" 2>/dev/null || true
cp /cache/build/src/libdave/LICENSE "$D/licenses/libdave.txt" 2>/dev/null || true
cp /cache/build/src/mlspp/LICENSE "$D/licenses/mlspp.txt" 2>/dev/null || true
go_mod=$(go env GOMODCACHE)
cp "$go_mod"/go.mau.fi/whatsmeow@*/LICENSE "$D/licenses/whatsmeow.txt" 2>/dev/null || true
install -m755 release/install.sh "$D/install.sh"
cp README.md "$D/"

# checks: every program finds all its libraries, and the glibc it needs
for f in "$D"/chat "$D"/uc-* "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view; do
    file "$f" | grep -q 'ELF.*dynamic' || continue
    if ldd "$f" | grep -q 'not found'; then echo "MISSING for $f:"; ldd "$f" | grep 'not found'; exit 1; fi
done
echo "needs glibc $(for f in "$D"/chat "$D"/uc-* "$D"/lib/*.so* "$D"/tools/*; do objdump -T "$f" 2>/dev/null; done | grep -o 'GLIBC_[0-9.]*' | sort -V | uniq | tail -1)"
cd /cache && tar cf - "$name" | xz -T0 -9 > "/out/$name.tar.xz"
(cd /out && sha256sum "$name.tar.xz" > "$name.tar.xz.sha256")
du -sh "$D" "/out/$name.tar.xz"
