#!/bin/sh
# Brings meowcaller (WhatsApp's calls in Go, MIT) into ./meowcaller, for a new
# version of it: change the commit here, run this, look at the diff, build.
# It is a copy, not a module we depend on, because upstream builds on its own
# fork of whatsmeow; here it runs on go.mau.fi/whatsmeow, as the chats do.
# Left out: tests, examples, documents, the MP3/WAV/Opus file readers. The
# diagnostics recorder, which can write call keys to files, is emptied.
set -eu
commit=c1b157f
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
git clone -q https://github.com/purpshell/meowcaller.git "$tmp/src"
git -C "$tmp/src" checkout -q "$commit"
to=$tmp/meowcaller
mkdir "$to"
(
    cd "$tmp/src"
    {
        find . -maxdepth 1 -name '*.go'
        find mlow relay rtp signaling srtp stun util internal/e2ehook -name '*.go' -o -path 'mlow*' -name '*.bin' -o -path 'mlow*' -name '*.pb'
    } | grep -v -e '_test\.go$' -e '^\./source\.go$' | while read -r f; do
        mkdir -p "$to/$(dirname "$f")"
        cp "$f" "$to/$f"
    done
    cp LICENSE "$to/LICENSE"
)
find "$to" -name '*.go' -exec sed -i \
    -e 's#github.com/polymorfa/hypermeow#go.mau.fi/whatsmeow#g' \
    -e 's#github.com/purpshell/meowcaller#underchat/uc-whatsapp/meowcaller#g' \
    -e 's#https://underchat/uc-whatsapp/meowcaller#https://github.com/purpshell/meowcaller#g' {} +
mkdir "$to/diag"
cat > "$to/diag/diag.go" <<'EOF'
// Package diag stands in for meowcaller's diagnostics recorder, which writes
// call keys and sound to files. This one writes nothing.
package diag

// Recorder records nothing.
type Recorder struct{}

// Emit does nothing.
func (*Recorder) Emit(string, map[string]any) {}
EOF
gofmt -w "$to"
echo "meowcaller $commit, https://github.com/purpshell/meowcaller (see ../get-meowcaller.sh)" > "$to/VERSION"
mkdir -p "$here/meowcaller"
cp -R "$to/." "$here/meowcaller/"
echo "meowcaller $commit is in $here/meowcaller (files upstream removed stay: check git status)"
