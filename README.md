<p align="center"><img src="assets/logo.svg" width="128" alt="underchat logo"></p>

# underchat

Telegram, WhatsApp, Discord, Reddit chat and Viber in one terminal window,
with pictures, stickers, GIFs and calls. The command is `chat`.

![A tour: Telegram chats, a poll, WhatsApp, a GIF playing in Discord](assets/screens/tour.gif)

Pictures are drawn by [underlay](https://github.com/tarilka0gg/underlay): in
terminals with kitty graphics (Ghostty, kitty, [underterm](https://github.com/tarilka0gg/underterm))
they are real pictures under the text, elsewhere text art. The look and the keys
follow [ytcli](https://github.com/tarilka0gg/ytcli), and the keys work in any
keyboard layout.

> **Unofficial.** underchat is not made by or affiliated with Telegram,
> WhatsApp (Meta), Discord, Reddit or Viber. WhatsApp, Discord and Viber do not
> allow third-party clients, and Reddit has no chat interface for them: using
> one can get an account limited or banned. Use it at your own risk.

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

- **All accounts in one list.** Tabs for All and each network (Reddit and Viber
  once you add an account); several accounts per network. Groups' topics and Discord servers' channels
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
  voice channels, with video and watching others' screens; WhatsApp voice
  calls with one person (new: tell us how yours went; group and video calls
  ring on the phone). A call view shows
  who is in the call, who talks, mic and sound, and lets you pick devices.
  Noise (fans, keys, the room) is taken out of your microphone; `n` in the
  call view goes one further and removes other people near you too, keeping
  only your voice (`N` records it once, 3 seconds, kept on your computer). All
  of it runs locally; the second takes about half a processor core.
- **Reddit** is its chat: direct messages, group chats, chat channels and
  requests, not the posts. No editing (Reddit has none), and its own picture
  reactions: the ones seen in your chats are offered.
- **Viber** is a computer linked to your phone: end-to-end encrypted chats and
  groups, communities, photos, videos, files, GIFs, polls, reactions, edits,
  disappearing messages. The chats from before linking come from the phone,
  once you agree there. Calls ring on the phone; missed ones are shown.
- **Notifications.** New messages and calls through the desktop's own
  notifications, one per chat, by the mute settings each network has already.
  None for the chat you are looking at; it goes away when the chat is read,
  here or on the phone. A click opens the chat (and on niri brings the window
  to the front). `n` in the list: with the text, only who wrote, or off. They
  come while a `chat` window is open.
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
| `uc-whatsapp`, `uc-wavoice` | Go, C | [whatsmeow](https://github.com/tulir/whatsmeow); calls: [meowcaller](https://github.com/purpshell/meowcaller) (a copy is in `helpers/whatsapp/meowcaller`), microphone and speakers in C |
| `uc-reddit` | Go | Reddit's Matrix chat server |
| `uc-viber` | Go | the protocol as [Nova](https://github.com/damjankakak3/nova) found it out (see [NOTICE](helpers/viber/NOTICE)) |
| `uc-discord`, `uc-dcvoice` | C | libcurl; [libdave](https://github.com/discord/libdave), Opus, libsodium, FFmpeg for calls; microphone: [RNNoise](https://github.com/xiph/rnnoise), [VoxLock](https://github.com/arbazsiddiqui/voxlock) on ONNX Runtime |

The helpers speak JSON lines over stdin/stdout: see [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Install from a release

The [release archives](https://github.com/tarilka0gg/underchat/releases/latest)
for Linux x86_64 have `chat`, its helpers and every library and tool they use
(TDLib, WebRTC, FFmpeg, pango-view, the emoji font and the model for "only my
voice"). Pick the one for your
system:

- `underchat-<version>-linux-x86_64.tar.xz`: glibc 2.39 or newer (Ubuntu
  24.04, Debian 13, Fedora 40, Arch and later);
- `underchat-<version>-linux-x86_64-musl.tar.xz`: musl (Alpine, Void musl,
  Chimera).

Both need a CPU from about 2009 on (x86-64-v2), the ALSA library (`libasound.so.2`;
`alsa-lib` on Alpine; desktops have it) and PulseAudio or PipeWire for sound.

```sh
tar xf underchat-0.5.0-linux-x86_64.tar.xz
underchat-0.5.0-linux-x86_64/install.sh
chat
```

`install.sh` copies the folder to `~/.local/lib/underchat` and links
`~/.local/bin/chat` to it. The Discord captcha window (rarely needed) uses the
system's Python 3 with GTK 4 and WebKitGTK.

## Build from source

Linux only. You need:

- Rust 1.88+, Go 1.27+, a C and C++ compiler, CMake, Ninja, gperf, git, curl
- libraries: OpenSSL, zlib, yyjson, libcurl with WebSockets (8.11+), Opus, RNNoise, libsodium, PulseAudio
  (or PipeWire's pulse layer), FFmpeg (libavcodec, libavutil, libswscale),
  rlottie, tg_owt (Telegram Desktop's WebRTC)
- at run time: `ffmpeg` and `ffprobe`, `pango-view` and the Noto Color Emoji
  font (emoji pictures), Python 3 with GTK 4 and WebKitGTK (only for a Discord
  captcha)

Arch has all but two of them in its repositories: `pacman -S --needed rust go
base-devel cmake ninja gperf git curl yyjson opus rnnoise libsodium libpulse
ffmpeg pango noto-fonts-emoji`, and from the AUR `rlottie` and
`libtg_owt-git`.

```sh
./install.sh
~/.local/lib/underchat/chat
```

`install.sh` builds everything and installs it into `~/.local/lib/underchat`.
The first run also builds TDLib and libdave into `~/.cache/underchat-build`,
which takes a while; later runs reuse them.

`cargo test` (needs Python 3), `go test` in `helpers/whatsapp`,
`helpers/reddit` and `helpers/viber`, and `make -C helpers check` (the C
helpers against stand-ins for Telegram and Discord, with memory checks) run
without an account.

The build targets x86-64-v2 (about 2009 and newer): see `.cargo/config.toml`. `release/make.sh` builds the release archive in an
Ubuntu 24.04 container (podman); `FLAVOR=musl release/make.sh` the musl one in
Alpine 3.24.

## Signing in

`a` opens the accounts page. Each network signs in with a QR code you scan in
its phone app, or: Telegram and WhatsApp with your phone number and the code
they send, Discord with a token. Reddit has no code: it takes the login of a
browser where you are signed in (Firefox and its relatives), or the
`reddit_session` cookie you paste. For Viber keep the app open on the phone until
the computer is linked; to end it, log out here and remove the computer in the
phone app's settings (Account). The phone then asks whether to give the computer
the older chats: keep Viber open there until they have come. `h` on the account
in the accounts page asks again.

Telegram needs an app id: get your own at <https://my.telegram.org> and put
`<api_id> <api_hash>` into `~/.config/underchat/telegram-app` (or set
`TG_APIID` and `TG_APIHASH`).

Everything an account keeps (sessions, the message cache, downloaded files)
is in `~/.local/share/underchat`; settings are in `~/.config/underchat`.

## Scripting

`chat --cli` reads, searches and sends without the window, with the same
accounts, and beside open windows:

```sh
chat --cli accounts                                # id, network, name
chat --cli chats telegram-1766200000 --limit 5     # id, unread, last time, title, last text
chat --cli find telegram-1766200000 ann            # chats by title
chat --cli history telegram-1766200000 12345 --since 2h
chat --cli search telegram-1766200000 12345 "train tickets"
echo "build done" | chat --cli send telegram-1766200000 12345 -
```

`--json` prints one JSON object a line with the fields of
[docs/PROTOCOL.md](docs/PROTOCOL.md) (message ids for `--before` too). `send`
ends with 0 only once the network has the message; errors go to stderr, with
status 1. Without a CHAT, `search` looks in all of them. Telegram searches on
its servers, WhatsApp and Viber in what this computer has, Reddit in what was
read here, Discord in the newest messages
(1000 of a chat; without a CHAT, 100 of each of the 10 newest direct chats).
`chat --cli help` has the rest. After a command the sessions stay up for 90
seconds, so the next one answers at once (`UC_LINGER=5` for less).

On Telegram there is everything else as well:

```sh
chat --cli poll ACC @group "Lunch?" Pizza Soup --public --for 2h
chat --cli votes ACC @group '#812' --voters       # who voted for what
chat --cli mute ACC @group '#812' --for 1d        # whoever wrote message 812
chat --cli ban ACC @group @spammer --purge
chat --cli permissions ACC @group -photos         # what members may do
chat --cli set ACC @channel about "News, daily"
chat --cli send ACC @channel "Good morning" --at 09:00 --silent
chat --cli press ACC @somebot '#40' Yes           # a bot's button
chat --cli td ACC getChatStatistics '{"chat_id":-1001234567890}'
```

`help polls`, `help people`, `help groups`, `help bots` and so on show one part.
`td` makes any TDLib request that reads, `td-do` any other, except those about
signing in, passwords, sessions, money and calls.

**Bots.** Use one as you do in the window (`start`, `commands`, `buttons`,
`press`, `inline`), or be one: add a Telegram account and choose "bot token".
`watch` then also gives the buttons people press and the requests to join,
`answer` answers a press, `send --buttons 'Yes=yes,No=no'` adds buttons and
`bot-commands` sets the commands. (Telegram gives bots no chat list and no old
messages.)

## AI agents

`chat --mcp` offers the same commands to an AI agent over MCP. The sessions stay
open, so a call takes milliseconds, and answers are short (`--compact`, texts cut
after 400 letters; `--brief N` changes that). For Claude Code:

```sh
claude mcp add chat -- chat --mcp
```

An agent can be told of new messages instead of looking for them:

- `follow ACCOUNT CHAT`: new messages of that chat come with the answer to its
  next call, whatever that was.
- `chat --cli watch ACCOUNT CHAT --after MSG --seconds 3600`, run in the
  background, ends as soon as something newer than MSG is there: Claude Code
  wakes the agent then. Nothing is missed between two of them.
- `chat --mcp --push` sends followed messages into the running session at once,
  as a Claude Code [channel](https://code.claude.com/docs/en/channels). Those are
  a preview still: `claude --dangerously-load-development-channels server:chat`.

Follow chats of people you trust: what they write reaches the agent by itself.

It has three tools, so that you can allow reading for good and be asked about the
rest: `chat_read`, `chat_send` and `chat_admin`.

`~/.config/underchat/agents` says what agents and scripts may do. Without it:

```ini
# read, send, admin (groups, channels, td-do), files (send files of this computer)
allow = read, send, admin
# only these accounts, only these chats (ids), and never these
accounts = all
chats = all
hide_chats =
# login codes in messages, phone numbers (WhatsApp ids too: w:1a2b3c4d)
hide = codes, phones
```

With `chats` or `hide_chats`, `td`, `td-do` and invite links are off, as they
could reach past them. A mistake in the file allows nothing. This is a fence for a
helpful agent, not a wall: a program that runs as you can read your files.

## Keys

`?` shows them all. The main ones:

| list | |
|---|---|
| `enter`, `l` | open the chat |
| `i` | open and write |
| `j` `k`, arrows | move |
| `/` | search with the account shown (`A` switches): chats, people, @names, numbers, bots, groups, channels, messages, files; `tab` next kind, `enter` more (Discord messages, who has a number) |
| `1`-`6`, `tab` | tabs |
| `X` | leave the Telegram group or channel (asks first) |
| `a` | accounts, `A` the next one |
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
WhatsApp calls are [meowcaller](helpers/whatsapp/meowcaller/LICENSE) by Rajeh Taher (MIT).
The Viber helper is a port of Nova's protocol code (MIT).
