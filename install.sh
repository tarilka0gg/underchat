#!/bin/sh
# Build chat and its helpers, and install them into ~/.local/lib/underchat/.
# Run as your normal user; then run ~/.local/lib/underchat/chat (or put it on
# your PATH).
set -eu
src=$(cd "$(dirname "$0")" && pwd)
dest=${UNDERCHAT_PREFIX:-$HOME/.local/lib/underchat}
cd "$src" || exit 1

echo "building chat…"
cargo build --release --quiet
echo "building TDLib (once; takes a while the first time)…"
tdlib=$(helpers/telegram/build-tdlib.sh)
echo "building the Telegram and Discord helpers…"
make -s -C helpers OUT="$src/target/release" TDLIB="$tdlib"
echo "building the WhatsApp, Reddit and Viber helpers…"
for net in whatsapp reddit viber; do
    (cd "helpers/$net" && CGO_ENABLED=0 go build -trimpath -o "$src/target/release/uc-$net" .)
done
echo "building the Telegram call engine…"
# tgcalls (Telegram's call code) over the system tg_owt; fetched once
helpers/telegram/call/fetch-tgcalls.sh
cmake -S helpers/telegram/call -B "$src/target/tgcall" -G Ninja -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$src/target/tgcall" >/dev/null
cp "$src/target/tgcall/uc-tgcall" "$src/target/release/uc-tgcall"

mkdir -p "$dest"
for f in chat uc-telegram uc-tgs uc-tgcall uc-discord uc-dcvoice uc-whatsapp uc-wavoice uc-reddit uc-viber; do
    # copy then rename, so a running chat keeps its old file
    cp "target/release/$f" "$dest/.$f.new"
    mv -f "$dest/.$f.new" "$dest/$f"
done
# the newer TDLib uc-telegram loads from beside itself (rpath $ORIGIN)
for f in "$tdlib"/lib/libtdjson.so.*; do
    cp "$f" "$dest/.tdjson.new"
    mv -f "$dest/.tdjson.new" "$dest/$(basename "$f")"
done
# the Discord captcha window (python, GTK 4 + WebKitGTK)
cp helpers/discord/uc-captcha "$dest/.uc-captcha.new"
chmod 755 "$dest/.uc-captcha.new"
mv -f "$dest/.uc-captcha.new" "$dest/uc-captcha"
# "only my voice" in calls: the model and what runs it
voxlock=$(helpers/common/get-voxlock.sh)/voxlock
mkdir -p "$dest/voxlock"
for f in "$voxlock"/*; do
    cmp -s "$f" "$dest/voxlock/${f##*/}" && continue
    cp "$f" "$dest/voxlock/.new"
    mv -f "$dest/voxlock/.new" "$dest/voxlock/${f##*/}"
done
echo "installed to $dest"
