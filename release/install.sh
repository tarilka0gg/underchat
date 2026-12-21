#!/bin/sh
# Copies this folder to ~/.local/lib/underchat and links ~/.local/bin/chat to
# it. Run again with a newer archive to update: accounts and settings
# (~/.local/share/underchat, ~/.config/underchat) stay.
set -e
here=$(cd "$(dirname "$0")" && pwd)
dest=${UNDERCHAT_PREFIX:-$HOME/.local/lib/underchat}
bin=$HOME/.local/bin
[ -x "$here/chat" ] || { echo "install.sh: no chat beside this script" >&2; exit 1; }
if [ "$here" != "$dest" ]; then
	rm -rf "$dest.new"
	mkdir -p "$dest.new"
	cp -R "$here/." "$dest.new/"
	rm -rf "$dest.old"
	[ -e "$dest" ] && mv "$dest" "$dest.old"
	mv "$dest.new" "$dest"
	rm -rf "$dest.old"
fi
mkdir -p "$bin"
ln -sf "$dest/chat" "$bin/chat"
echo "chat is in $dest, linked as $bin/chat"
case ":$PATH:" in
	*":$bin:"*) ;;
	*) echo "note: $bin is not on your PATH; add it, or run $bin/chat" ;;
esac
