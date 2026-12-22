<p align="center"><img src="assets/logo.svg" width="128" alt="underchat logo"></p>

# underchat

Telegram, WhatsApp and Discord in one terminal window, with pictures,
stickers, GIFs and calls. The command is `chat`.

![A tour: Telegram chats, a poll, WhatsApp, a GIF playing in Discord](assets/screens/tour.gif)

Pictures are drawn by [underlay](https://github.com/tarilka0gg/underlay): in
terminals with kitty graphics (Ghostty, kitty, [underterm](https://github.com/tarilka0gg/underterm))
they are real pictures under the text, elsewhere text art. The look and the keys
follow [ytcli](https://github.com/tarilka0gg/ytcli), and the keys work in any
keyboard layout.

> **Unofficial.** underchat is not made by or affiliated with Telegram,
> WhatsApp (Meta) or Discord. WhatsApp and Discord do not allow third-party
> clients: using one can get an account limited or banned. Use it at your own
> risk.

## Screenshots

**A chat with photos.** The chat list on the left, the open chat in the
middle, who or what it is on the right. In kitty-graphics terminals the
pictures are real pictures.

![A Telegram chat with photos and reactions](assets/screens/chat.png)

**Polls and reactions**, answered with a key.

![A poll in a group](assets/screens/poll.png)

**Every network in one list**: here a WhatsApp group (`A` switches accounts).

![A WhatsApp group with a photo](assets/screens/whatsapp.png)

**Text art.** `g` switches the picture style. Over-mini draws the picture
under coloured letters; mini is letters alone and works in any terminal.

![Pictures as over-mini text art](assets/screens/over-mini.png)

![Pictures and a GIF as mini text art](assets/screens/mini.png)

<sub>Made-up chats. Photos: NASA (public domain); the GIFs are a Mandelbrot
zoom and the Game of Life, drawn with ffmpeg. Taken in Ghostty.</sub>

## What it does

- **All accounts in one list.** Tabs for All, Telegram, WhatsApp and Discord;
  several accounts per network. Groups' topics and Discord servers' channels
  and threads fold under their row.
- **Messages.** Write, answer, edit, delete, react, @mention, send files and
  clipboard pictures; forwards show where they came from. Polls, bot buttons and keyboards, inline bots
  (`@gif`, `@pic`…), Telegram's rich bot messages (tables included). Ticks
  show sent and read.
- **Pictures, stickers, GIFs.** Inline, in four styles (`g`): over-mini,
  edge-mini, mini, or the plain picture. Animated Telegram stickers (.tgs),
  video stickers and GIFs play. A picker (`s`) for emoji, stickers, GIFs and
  Discord server emoji.
- **Calls.** Telegram one-to-one voice and video calls; Discord DM calls and
  voice channels, with video and watching others' screens. A call view shows
  who is in the call, who talks, mic and sound, and lets you pick devices.
- **Light.** About 100 MB for everything with three networks signed in, no CPU
  when idle, ~5 % of one core with six GIFs playing.

## How it is built

`chat` (Rust) is the window. Each network runs in a helper process of its own,
so one crashing doesn't take the others down; a small hub keeps them running
for every window you open.

| process | language | built on |
|---|---|---|
| `chat` | Rust | underlay, image, cpal |
| `uc-telegram` | C | [TDLib](https://github.com/tdlib/td) (built by `install.sh`, pinned) |
| `uc-tgcall` | C++ | [tgcalls](https://github.com/TelegramMessenger/tgcalls) over tg_owt (WebRTC) |
| `uc-tgs` | C | rlottie (animated stickers) |
| `uc-whatsapp` | Go | [whatsmeow](https://github.com/tulir/whatsmeow) |
| `uc-discord`, `uc-dcvoice` | C | libcurl; [libdave](https://github.com/discord/libdave), Opus, libsodium, FFmpeg for calls |

The helpers speak JSON lines over stdin/stdout: see [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Install from a release

The [release archives](https://github.com/tarilka0gg/underchat/releases/latest)
for Linux x86_64 have `chat`, its helpers and every library and tool they use
(TDLib, WebRTC, FFmpeg, pango-view and the emoji font). Pick the one for your
system:

- `underchat-<version>-linux-x86_64.tar.xz`: glibc 2.39 or newer (Ubuntu
  24.04, Debian 13, Fedora 40, Arch and later);
- `underchat-<version>-linux-x86_64-musl.tar.xz`: musl (Alpine, Void musl,
  Chimera).

Both need a CPU from 2013 on (x86-64-v3), the ALSA library (`libasound.so.2`;
`alsa-lib` on Alpine; desktops have it) and PulseAudio or PipeWire for sound.

```sh
tar xf underchat-0.1.2-linux-x86_64.tar.xz
underchat-0.1.2-linux-x86_64/install.sh
chat
```

`install.sh` copies the folder to `~/.local/lib/underchat` and links
`~/.local/bin/chat` to it. The Discord captcha window (rarely needed) uses the
system's Python 3 with GTK 4 and WebKitGTK.

## Build from source

Linux only. You need:

- Rust 1.88+, Go 1.27+, a C and C++ compiler, CMake, Ninja, gperf, git, curl
- libraries: OpenSSL, zlib, yyjson, libcurl, Opus, libsodium, PulseAudio
  (or PipeWire's pulse layer), FFmpeg (libavcodec, libavutil, libswscale),
  rlottie, tg_owt (Telegram Desktop's WebRTC)
- at run time: `ffmpeg` and `ffprobe`, `pango-view` and the Noto Color Emoji
  font (emoji pictures), Python 3 with GTK 4 and WebKitGTK (only for a Discord
  captcha)

```sh
./install.sh
~/.local/lib/underchat/chat
```

`install.sh` builds everything and installs it into `~/.local/lib/underchat`.
The first run also builds TDLib and libdave into `~/.cache/underchat-build`,
which takes a while; later runs reuse them.

`cargo test`, `go test` in `helpers/whatsapp` and `make -C helpers check` (the C
helpers against stand-ins for Telegram and Discord, with memory checks) run
without an account.

The release build targets x86-64-v3 (Haswell and newer, 2013+): see
`.cargo/config.toml`. `release/make.sh` builds the release archive in an
Ubuntu 24.04 container (podman); `FLAVOR=musl release/make.sh` the musl one in
Alpine 3.24.

## Signing in

`a` opens the accounts page. Each network signs in with a QR code you scan in
its phone app, or: Telegram and WhatsApp with your phone number and the code
they send, Discord with a token.

Telegram needs an app id: get your own at <https://my.telegram.org> and put
`<api_id> <api_hash>` into `~/.config/underchat/telegram-app` (or set
`TG_APIID` and `TG_APIHASH`).

Everything an account keeps (sessions, the message cache, downloaded files)
is in `~/.local/share/underchat`; settings are in `~/.config/underchat`.

## Keys

`?` shows them all. The main ones:

| list | |
|---|---|
| `enter`, `l` | open the chat |
| `i` | open and write |
| `j` `k`, arrows | move |
| `/` | search chats |
| `1`-`4`, `tab` | tabs |
| `a` | accounts |
| `c` | call; answers a ringing call |
| `q` | quit |

| open chat | |
|---|---|
| `i`, `enter` | write (`esc` stops, `alt-enter` starts a new line) |
| `r` | answer |
| `/`, `n` `N` | search this chat, the next match older / newer |
| `y`, `L` | copy the message, open its link |
| `u` | the first new message |
| `e`, `+` | react, 👍 |
| `s` | stickers, GIFs, emoji |
| `f`, `ctrl-v` | send a file, the clipboard's picture |
| `o` | show the picture big |
| `E`, `D` | edit, delete your message |
| `g`, `z`, `b` | picture style, finer text art, picture between letter rows |
| `esc`, `h`, `q` | back to the list |

## License

MIT, see [LICENSE](LICENSE). The libraries it builds against keep their own
licences (TDLib: Boost; tgcalls: LGPL-3.0; whatsmeow: MPL-2.0; libdave: MIT).
