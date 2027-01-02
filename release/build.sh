#!/bin/bash
# Builds a self-contained underchat release inside a build image: glibc
# (release/Containerfile, Ubuntu 24.04: runs on Ubuntu 24.04, Debian 13,
# Fedora 40 and newer) or musl (release/Containerfile.musl, Alpine 3.24: runs
# on Alpine and other musl systems). Run by release/make.sh; /src is the source (read-only), /cache keeps every
# finished step, /out gets the archive. Each stage leaves a mark in /cache and
# is skipped the next time, so a failed run continues where it stopped.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive HOME=/cache/home
mkdir -p "$HOME" /cache/marks
done_() { [ -f "/cache/marks/$1" ]; }
mark() { touch "/cache/marks/$1"; }
jobs=${JOBS:-12}
musl=false
[ -f /etc/alpine-release ] && musl=true

P=/cache/prefix
export PKG_CONFIG_PATH=$P/lib/pkgconfig:$P/lib/x86_64-linux-gnu/pkgconfig CMAKE_PREFIX_PATH=$P
mkdir -p "$P" /cache/src

# Rust and Go
if ! done_ toolchains; then
    # Alpine's own Rust links dynamically against musl, as needed here
    $musl || curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain stable >/dev/null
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
    cmake --build yyjson/b > /cache/yyjson.log 2>&1 || { tail -20 /cache/yyjson.log; exit 1; } && cmake --install yyjson/b >/dev/null
    mark yyjson
fi

# curl with WebSockets, for Discord: Ubuntu 24.04's is built without them, and
# then neither the QR login nor the chats work (Alpine's has them)
CURL=8.23.0
CURL_SHA512=69cf0feafdc79fbad007cf2fc977b777ce6ccb05d01afd17b5a42f8bedbfcc342fc3a48193faa7f3eafe6800cd7d07948916e8733db1b9de60287ed06219b840
if ! $musl && ! done_ curl; then
    cd /cache/src && rm -rf curl-$CURL
    curl -fsSLO https://curl.se/download/curl-$CURL.tar.xz
    echo "$CURL_SHA512  curl-$CURL.tar.xz" | sha512sum -c --quiet
    tar xf curl-$CURL.tar.xz && cd curl-$CURL
    { ./configure --prefix=$P --disable-static --enable-versioned-symbols --enable-websockets \
        --with-openssl --with-nghttp2 --with-zlib --with-brotli --with-zstd --without-libpsl --without-libidn2 \
        --with-ca-bundle=/etc/ssl/certs/ca-certificates.crt --with-ca-path=/etc/ssl/certs \
        --disable-ldap --disable-ldaps --disable-manual --disable-docs \
        --disable-dict --disable-file --disable-ftp --disable-gopher --disable-imap --disable-mqtt --disable-pop3 \
        --disable-rtsp --disable-smb --disable-smtp --disable-telnet --disable-tftp \
        && make -j "$jobs" && make install; } > /cache/curl.log 2>&1 || { tail -20 /cache/curl.log; exit 1; }
    mark curl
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
        -DBUILD_SHARED_LIBS=OFF -DTG_OWT_USE_X11=OFF -DTG_OWT_USE_PIPEWIRE=OFF \
        -DCMAKE_CXX_FLAGS="-include cstdint" >/dev/null # GCC 15: some files forget <cstdint>
    cmake --build tg_owt/b -j "$jobs" > /cache/tg_owt.log 2>&1 || { grep -E ' error: ' /cache/tg_owt.log | head; exit 1; }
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
    for net in whatsapp reddit viber; do
        (cd helpers/$net && CGO_ENABLED=0 go build -trimpath -o $O/uc-$net .)
    done
    mark helpers
fi
if ! done_ tgcall; then
    helpers/telegram/call/fetch-tgcalls.sh
    cmake -S helpers/telegram/call -B target/tgcall -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DTGCALLS_DIR=$TGCALLS_DIR -DCMAKE_CXX_FLAGS="-I$P/include" -DCMAKE_C_FLAGS="-I$P/include" -DCMAKE_EXE_LINKER_FLAGS="-L$P/lib" >/dev/null
    cmake --build target/tgcall -j "$jobs" > /cache/tgcall.log 2>&1 || { grep -E ' error: ' /cache/tgcall.log | head; exit 1; }
    cp target/tgcall/uc-tgcall $O/
    mark tgcall
fi

# the folder: programs, their libraries in lib/ (everything but glibc and
# ALSA, whose plugins must match the system's; GPU drivers are loaded from
# the system by the bundled loaders), tools/ with ffmpeg,
# ffprobe, pango-view and the emoji font
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=underchat-$version-linux-x86_64
$musl && name=$name-musl
D=/cache/$name
rm -rf "$D" && mkdir -p "$D/lib" "$D/tools/fonts" "$D/licenses"
for f in chat uc-telegram uc-tgs uc-tgcall uc-discord uc-dcvoice uc-whatsapp uc-wavoice uc-reddit uc-viber; do
    install -m755 $O/$f "$D/$f"
done
install -m755 helpers/discord/uc-captcha "$D/uc-captcha"
cp -L "$tdlib"/lib/libtdjson.so.* "$D/lib/"
$musl || cp -L $P/lib/libcurl.so.4 "$D/lib/" # ours, before bundle() finds the system's
install -m755 /usr/bin/ffmpeg /usr/bin/ffprobe /usr/bin/pango-view "$D/tools/"
cp "$(find /usr/share/fonts -name NotoColorEmoji.ttf | head -1)" "$D/tools/fonts/"
cat > "$D/tools/fonts.conf" <<'EOF'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<!-- the system's fonts, and the emoji font that comes with underchat -->
<fontconfig>
  <include ignore_missing="yes">/etc/fonts/fonts.conf</include>
  <dir prefix="relative">fonts</dir>
</fontconfig>
EOF
# "only my voice" in calls: the model, and ONNX Runtime (its own build for
# glibc, Alpine's for musl)
voxlock=$(helpers/common/get-voxlock.sh)
mkdir -p "$D/voxlock"
cp "$voxlock"/voxlock/*.onnx "$D/voxlock/"
if $musl; then cp -L /usr/lib/libonnxruntime.so.1 "$D/voxlock/libonnxruntime.so"; else cp "$voxlock/voxlock/libonnxruntime.so" "$D/voxlock/"; fi
skip='^(linux-vdso|ld-linux-x86-64|ld-musl-x86_64|libc|libc\.musl-x86_64|libm|libdl|libpthread|librt|libresolv|libutil|libasound)\.so'
bundle() { # copy the libraries $1 needs (and theirs) into lib/
    # musl's ldd fails on a library not found yet (TDLib, before the rpath)
    { ldd "$1" 2>/dev/null || true; } | awk '/=> \//{print $1, $3}' | while read -r soname path; do
        echo "$soname" | grep -Eq "$skip" && continue
        [ -e "$D/lib/$soname" ] || cp -L "$path" "$D/lib/$soname"
    done
}
for f in "$D"/chat "$D"/uc-* "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view "$D"/voxlock/*.so; do
    if file "$f" | grep -q 'ELF.*dynamic'; then bundle "$f"; fi
done
for f in "$D"/lib/*.so*; do bundle "$f"; done
for f in "$D"/chat "$D"/uc-*; do
    if file "$f" | grep -q 'ELF.*dynamic'; then patchelf --set-rpath '$ORIGIN/lib' "$f"; fi
done
for f in "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view "$D"/voxlock/*.so; do patchelf --set-rpath '$ORIGIN/../lib' "$f"; done
for f in "$D"/lib/*.so*; do patchelf --set-rpath '$ORIGIN' "$f"; done
strip --strip-unneeded "$D"/lib/*.so* "$D"/chat "$D"/uc-telegram "$D"/uc-tgs "$D"/uc-tgcall "$D"/uc-discord "$D"/uc-dcvoice "$D"/uc-wavoice 2>/dev/null || true

# licences of what is inside
cp LICENSE "$D/licenses/underchat.txt"
if $musl; then
    # Alpine keeps no licence texts: the packages inside with their licences
    for f in "$D"/lib/*.so* /usr/lib/libonnxruntime.so.1 "$D"/tools/ffmpeg "$D"/tools/pango-view /usr/share/fonts/noto/NotoColorEmoji.ttf; do
        real=$(readlink -f "/usr/lib/$(basename "$f")" 2>/dev/null || true)
        [ -e "$real" ] || real=$(readlink -f "/lib/$(basename "$f")" 2>/dev/null || true)
        [ -e "$real" ] || real=/usr/bin/$(basename "$f")
        [ -e "$f" ] && case $f in /usr/*) real=$f ;; esac
        apk info -q --who-owns "$real" 2>/dev/null | sed 's/.* is owned by //' || true
    done | sort -u | while read -r pkg; do
        apk info -a "${pkg%-[0-9]*-r[0-9]*}" 2>/dev/null | awk -v p="$pkg" '/license:$/ && !told {getline; print p ": " $0; told = 1}'
    done > "$D/licenses/alpine-packages.txt"
else
    for pkg in $(for f in "$D"/lib/*.so* "$D"/tools/ffmpeg "$D"/tools/pango-view; do dpkg -S "$(readlink -f /usr/lib/x86_64-linux-gnu/$(basename "$f") 2>/dev/null || echo /usr/bin/$(basename "$f"))" 2>/dev/null | cut -d: -f1; done | sort -u); do
        if [ -f "/usr/share/doc/$pkg/copyright" ]; then cp "/usr/share/doc/$pkg/copyright" "$D/licenses/$pkg.txt"; fi
    done
    cp /usr/share/doc/fonts-noto-color-emoji/copyright "$D/licenses/fonts-noto-color-emoji.txt"
fi
cp "/cache/build/src/td-"*/LICENSE_1_0.txt "$D/licenses/tdlib.txt" 2>/dev/null || true
cp $TGCALLS_DIR/LICENSE "$D/licenses/tgcalls.txt" 2>/dev/null || true
cp /cache/src/tg_owt/LICENSE "$D/licenses/tg_owt.txt" 2>/dev/null || true
cp /cache/src/rnnoise/COPYING "$D/licenses/rnnoise.txt" 2>/dev/null || true
cp /cache/src/curl-$CURL/COPYING "$D/licenses/curl.txt" 2>/dev/null || true
cp /cache/src/yyjson/LICENSE "$D/licenses/yyjson.txt" 2>/dev/null || true
cp /cache/build/src/libdave/LICENSE "$D/licenses/libdave.txt" 2>/dev/null || true
cp /cache/build/src/mlspp/LICENSE "$D/licenses/mlspp.txt" 2>/dev/null || true
cat "$voxlock/voxlock-NOTICE" "$voxlock/voxlock-LICENSE" > "$D/licenses/voxlock.txt"
cp "$voxlock/LICENSE" "$D/licenses/onnxruntime.txt"
cp "$voxlock/ThirdPartyNotices.txt" "$D/licenses/onnxruntime-third-party.txt"
go_mod=$(go env GOMODCACHE)
cp "$go_mod"/go.mau.fi/whatsmeow@*/LICENSE "$D/licenses/whatsmeow.txt" 2>/dev/null || true
cp helpers/whatsapp/meowcaller/LICENSE "$D/licenses/meowcaller.txt"
install -m755 release/install.sh "$D/install.sh"
cp README.md "$D/"

# checks: every program finds all its libraries, and the glibc it needs
for f in "$D"/chat "$D"/uc-* "$D"/tools/ffmpeg "$D"/tools/ffprobe "$D"/tools/pango-view "$D"/voxlock/*.so; do
    file "$f" | grep -q 'ELF.*dynamic' || continue
    if ldd "$f" 2>&1 | grep -Eq 'not found|Error loading'; then echo "MISSING for $f:"; ldd "$f" 2>&1 | grep -E 'not found|Error loading'; exit 1; fi
done
# and the curl inside speaks WebSocket (Discord's login and chats need it)
LD_LIBRARY_PATH=$D/lib python3 - <<'EOF'
import ctypes
c = ctypes.CDLL("libcurl.so.4")
c.curl_url.restype = ctypes.c_void_p
if c.curl_url_set(ctypes.c_void_p(c.curl_url()), 0, b"wss://discord.com/", 0):
    raise SystemExit("the bundled libcurl has no WebSockets: Discord would not work")
EOF
$musl || echo "needs glibc $(for f in "$D"/chat "$D"/uc-* "$D"/lib/*.so* "$D"/voxlock/*.so "$D"/tools/*; do objdump -T "$f" 2>/dev/null; done | grep -o 'GLIBC_[0-9.]*' | sort -V | uniq | tail -1)"
cd /cache && tar cf - "$name" | xz -T0 -9 > "/out/$name.tar.xz"
(cd /out && sha256sum "$name.tar.xz" > "$name.tar.xz.sha256")
du -sh "$D" "/out/$name.tar.xz"
