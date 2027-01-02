# chat ⇄ helper protocol (v0: login)

Each network helper (`uc-telegram`, `uc-whatsapp`, `uc-discord`, `uc-reddit`,
`uc-viber`) is a child
process of `chat`. It reads commands on stdin and writes events on stdout,
one JSON object per line (UTF-8, no raw newlines inside a line). It writes logs
to stderr, which `chat` sends to `<dir>/helper.log`. A helper never touches the
terminal.

Usage: `uc-<net> <dir>`. `<dir>` is the account's private data directory
(`~/.local/share/underchat/<net>/<account-id>/`, mode 0700). The helper keeps
its session there (TDLib database, whatsmeow sqlite, Discord token file).

## Commands (chat → helper)
| cmd | fields | meaning |
|---|---|---|
| `start` | Telegram only: `api_id` (int), `api_hash` (str) | First command. The helper opens its session and reports an `auth` event. |
| `login` | `method`: `"qr"`, `"phone"` or (Telegram) `"bot"`; `phone` (str, with "+") when the method is phone, `token` when it is bot | Begin login. Discord: `qr` (the desktop app's remote-auth gateway; the code rotates every few minutes) or anything else for the method picker. Reddit: `browser` (the cookie of a browser of this computer). Viber: `qr`. |
| `code` | `value` | Telegram login code. |
| `password` | `value` | Telegram 2FA password. |
| `token` | `value` | Discord token, Reddit cookie. |
| `logout` | | Log out and wipe the session. Ends with `auth` `logged_out`. |
| `quit` | | Close cleanly and exit 0. |

A helper that ends on its own (not told to `quit`, not logged out) is started
again by the hub after 1, 5, 20, 60 and 300 seconds, with the same `start`; it
says everything anew, and its file ids may be other ones.

## Events (helper → chat)
`{"ev":"auth","state":...}`; the states are:
| state | extra fields | chat shows |
|---|---|---|
| `need_login` | `methods`: e.g. `["qr","phone"]` or `["token"]` | method picker |
| `qr` | `link` (string to encode as a QR code); may repeat when the code rotates | QR code + instructions |
| `pairing_code` | `code` (e.g. `"ABCD-EFGH"`) | WhatsApp "link with phone number" code |
| `code` | `hint` (optional, where the code was sent) | code input |
| `password` | `hint` (optional) | masked password input |
| `ready` | `name` (display name), `id` (own user id / phone) | login done; account is saved |
| `logged_out` | | account removed |

`{"ev":"error","text":"..."}`: a human-readable error. The current prompt
stays, so the user can retry (wrong code, bad token, network down).

`{"ev":"log","text":"..."}`: optional status text for the bottom line.

Unknown commands get an `error` event. Unknown events are ignored by `chat`.

# v1: chats and messages

## Commands
| cmd | fields | meaning |
|---|---|---|
| `history` | `chat`, optional `before` (message id), `limit` (default 50) | Send messages older than `before` (newest when absent), then `history_done`. |
| `send` | `chat`, `text` | Send a text message. It comes back as a `message` event. |
| `read` | `chat`, `message` | Mark the chat read up to this message. |

## Events
`{"ev":"chat","id","title","order","unread","last":{"id","from","text","time","mine"}}`:
a chat appeared or changed. `order` is the sort key (higher first, 0 = not in
the main list). `time` is unix seconds. All ids are strings.

`{"ev":"message","chat","id","from","mine","text","time","replaces"?}`: a
message from history or a new one. `replaces` names a temporary id that this
message takes over (a sent message once the server confirms it). Media is a
`[photo]`/`[sticker 😀]`/`[GIF]`… label in `text` for now.

`{"ev":"history_done","chat"}`: the end of a `history` answer.

# v2: pictures
`message` events may carry `"media":{"kind","file","w","h","path"?}`: `kind` is
`photo`, `sticker`, `gif` or `video` (for GIFs and videos the file is a still
thumbnail for now), `file` is the helper's file id, `w`/`h` the picture size,
and `path` is present once the file is on disk.

Command `{"cmd":"download","file"}` fetches a file; the helper answers
`{"ev":"file","file","path"}` when it's on disk (at once if it already is).

# v3: profile pictures
`chat` events may carry `"photo":"<file id>"` (the chat's small picture) and
`message` events `"avatar":"<file id>"` (the sender's). The UI fetches them
with `download` like any other file.

`message` events also carry `"sender":"<id>"`. `{"ev":"avatar","sender","file"}`: a photo found later for a sender (Telegram: the public photo of someone who hides theirs); it applies to their messages and their private chat.

# v4: answers, files, animations
- `message` events may carry `"reply_to":"<id>"` (the message it answers, same
  chat) and `"quote"` (the part of it quoted). Command `{"cmd":"get","chat","message"}`
  fetches one message; it arrives as a `message` event with `"context":true`,
  which the UI keeps aside rather than in the history.
- `send` takes an optional `reply_to`. `{"cmd":"send_file","chat","path","caption"?,"reply_to"?}`
  sends a file from disk (pictures as photos, .gif as animations, videos as
  videos, else a document).
- `media` may carry `"anim":{"file","format"}`: the moving version of a
  sticker (`webm`, `tgs`) or GIF (`mp4`). The UI plays webm/mp4 with ffmpeg;
  tgs needs rlottie.
- `{"cmd":"info","chat"}` → `{"ev":"info","chat","text","members"?}`: the group description or the person's bio, and the member count, for the right pane.
- TDLib 1.8.66: sent files are wrapped (`inputMessagePhoto.photo` is an `inputPhoto` whose `photo` is the InputFile; likewise inputAnimation, inputVideo, inputDocument).

## v5 (2026-12-20)
- media `kind` may be `round` (video message), `voice`, `audio`; `file` is "" when there is no still picture (voice, audio, GIFs whose preview is MPEG4) — draw from `anim` then.
- media `play`: `{"file","duration","size"}` — the whole video/round/voice/audio file; the UI downloads it when the viewer plays it.
- `{"cmd":"stickers"}` → `{"ev":"stickers","section":"recent"|"favorite"|"gifs","title","items":[{"send","kind":"sticker"|"gif","w","h","duration","emoji","media"}]}` (three of them) and `{"ev":"sticker_sets","sets":[{"id","title"}]}`.
- `{"cmd":"sticker_set","set"}` → `{"ev":"stickers","section":"set:<id>","title","items"}`.
- `{"cmd":"send_sticker"|"send_gif","chat","file","w","h","duration","emoji","reply_to"?}`: a sticker/GIF TDLib already knows, by file id (inputSticker / inputAnimation wrapping inputFileId in TDLib 1.8.66).
- message `tag`: the sender's member tag in the group (TDLib message.sender_tag), shown after the name.
- v6: message `edited` (bool); `{"ev":"deleted","chat","ids"}`; `{"cmd":"edit","chat","message","text","caption"}` (editMessageText / editMessageCaption); `{"cmd":"delete","chat","message","revoke"}` (deleteMessages). Edits from anywhere come back as the whole message again (getMessage, extra "refetch").
- v7: message `reactions` [{emoji,count,mine}] (emoji "custom"/"paid" for custom-emoji/star reactions); `{"ev":"reactions","chat","message","reactions"}` (updateMessageInteractionInfo); `{"cmd":"react","chat","message","emoji","on"}` (add/removeMessageReaction); `{"cmd":"reaction_choices","chat","message"}` → `{"ev":"reaction_choices","for","emojis"}` (getMessageAvailableReactions, non-premium emoji only).
- v8: `{"ev":"presence","user","state":"online|offline|recently|week|month|long","was"}` (updateUser / updateUserStatus; a private chat id = user id); `{"ev":"action","chat","user","who","action":"typing|voice|round|video|photo|file|sticker|location|contact|game|"}` (updateChatAction; "" = stopped; the UI ends one after 6 s without a repeat).
- v9: reaction emoji "custom:<id>"; `{"cmd":"custom_emoji","ids":"1,2"}` → `{"ev":"custom_emoji","id","emoji","media"}` per emoji (getCustomEmojiStickers, extra "emoji").

## WhatsApp (uc-whatsapp, 2026-12-21)
- Same events and commands. Ids: chats/people are JIDs (`<number>@s.whatsapp.net`, `<id>@g.us`; hidden "LID" ids are turned into phone ids when known). File ids: `m:<chat>|<msg>` media, `t:<chat>|<msg>` its JPEG preview, `p:<jid>` a profile picture.
- WhatsApp has no history request: the helper keeps chats, messages (protobuf), reactions and names in `<dir>/chat.db`. History comes from the phone once after linking; `history` answers from the store and, when it runs short, asks the phone for 50 older (they arrive later as messages + `history_done`).
- Not on WhatsApp: stickers picker, custom emoji. `reaction_choices` answers WhatsApp's six.

## Discord (uc-discord, 2026-12-21)
- Chats are channels: DMs, group DMs and the text/announcement channels of servers the account can see (VIEW_CHANNEL worked out from roles and overwrites). Server channels are titled `#name · Server`.
- Live events come from the gateway (v9, JSON, no compression; resumes after drops). History, sending, reading, edits, deletes and reactions use REST v10; a reaction change refetches the message (only in chats whose history was opened).
- File ids: `u:<url>` attachment/embed/sticker pictures, `a:<user>/<hash>` avatars, `g:<guild>/<hash>` server icons, `c:<channel>/<hash>` group icons, `e:<emoji id>` custom emoji.
- `presence` uses the DM's channel id as `user` (friends only). Not on Discord yet: the sticker/GIF picker, calls.
- QR login: when Discord wants a captcha, `uc-captcha` (GTK 4 + WebKitGTK, next to the helper) shows it; the person solves it and the answer is sent with the ticket.

## v10: topics and threads (2026-12-21)
- `chat` events may carry `"parent":"<chat id>"` (a Telegram forum topic, a Discord thread or forum post: listed under that chat) and `"forum":true` (a Telegram forum / Discord forum channel: made of topics, no messages of its own).
- `{"cmd":"topics","chat"}` → `chat` events for its topics/threads (each with `parent`), then `{"ev":"topics_done","chat"}`.
- Telegram topic ids are `"<chat>:<topic>"` (forum_topic_id). `history` (getForumTopicHistory) and `send`/`send_file`/`send_sticker`/`send_gif` (topic_id messageTopicForum) use the topic; the other commands read the chat number before the `:`. Messages of forums arrive with the topic id as `chat`; `reactions` and `deleted` name the group, and the UI applies them to its topics too.
- Discord: each server is a row `g<server id>` (forum) with its channels under it (`parent`, ordered by category and position, `threads`:true for text channels); threads (types 10-12) have `parent` = their channel; `topics` asks threads/search (active, then archived) and falls back to threads/archived/public.
- UI: space shows/hides a chat's topics; enter on a forum does the same; h/← on a topic folds its chat.
- v11: `chat` events may carry `"channel":true` (a Telegram broadcast channel, a WhatsApp channel `@newsletter`, a Discord server row); the UI lists those in a "channels" section below people and groups.

## v12: voice calls (Telegram, 2026-12-21)

One call at a time; a second incoming call is turned down by the helper.

Commands: `{"cmd":"call","chat"}` (a person's chat), `{"cmd":"answer","call"}`,
`{"cmd":"hangup","call"}` (also turns a ringing call down),
`{"cmd":"mute","on":bool}`.

Event: `{"ev":"call","call","chat","who","incoming","state","reason"?,"emojis"?}`
with `state` one of `ringing` (incoming), `calling` (outgoing, waiting),
`connecting`, `active`, `ending`, `ended`, `failed`. `emojis` (four of them)
come with the keys: both sides see the same four when nobody is in between.
`reason` on `ended`: missed, declined, disconnected, hung up.

The sound runs in `uc-tgcall` (C++, Telegram's tgcalls over the system
tg_owt, PulseAudio/PipeWire), started by uc-telegram once the call is ready.
Its stdin/stdout lines are described at the top of
helpers/telegram/call/uc-tgcall.cpp.

## v13: Discord calls (2026-12-21)

The same commands and `call` event as v12, for DMs and group DMs; `call` is
the channel id. Instead of `emojis` the event may carry `code`: Discord's
30-digit privacy code (the same on every side means nobody is in between).
Sound: `uc-dcvoice` (C: voice gateway v8, UDP AES-GCM / XChaCha20, DAVE
end-to-end encryption via libdave, Opus, PulseAudio), started by uc-discord
once Discord says where the call's voice server is. libdave and mlspp are
built once by helpers/discord/build-dave.sh.

## v14: the call view (2026-12-21)

`call` events also carry `mic_off` / `sound_off` (ours) and
`people`: [{"id","name","avatar","me","mic_off","sound_off"}] (Telegram: id
"me" for us, the other person's id = their chat; name and avatar may be empty,
the UI fills them from the account and the chat). `{"ev":"call_speaking",
"call","user","on"}` as people talk ("me" for us on Telegram).
Commands: `{"cmd":"deafen","on"}` (hear nothing; Discord shows it to the
others, and mute too), `{"cmd":"call_devices","input","output"}` (PulseAudio
names, "" = default; applied at once, and to the next calls).

## v15: calls going on (2026-12-21)

`{"ev":"voice_here","chat","call":bool,"people":[…]}`: who is in a chat's call
or voice channel now (we needn't be in it) and whether a DM call is going on
there; sent on changes and when the chat's `info` is asked for. The hub keeps
the newest per chat (and the live `call` event) for windows opened later.
Discord call messages (type 3) come as text: "📞 call · 12 min", "📞 missed
call", "📞 call · no answer", "📞 call going on — c joins" (+ `in_call`).
`call` on a DM with a call going on joins it without ringing again.

## v16: @ mentions and inline bots (2026-12-21)

`{"cmd":"members","chat","query"}` → `{"ev":"members","chat","query",
"people":[{"id","name","username"?,"avatar"?}]}` (Telegram: searchChatMembers;
Discord: gateway op 8 — an empty query finds nobody there, the UI adds who
wrote lately; WhatsApp: group participants). `send` takes
`"mentions":[{"text","id"}]`: the exact text put in for each person, in order.
Telegram makes text entities (@username → mention, else mention-by-id),
Discord `<@id>`, WhatsApp `@<number>` + MentionedJID.
Telegram inline bots: `{"cmd":"inline","chat","bot","query"}` → results as the
picker section "inline" (`stickers` event, items' `send` = "inline:<query
id>:<result id>") then `{"ev":"inline","chat","bot","query","count","none"?}`;
`{"cmd":"send_inline","chat","query_id","result_id","reply_to"?}`.

## v17: polls, inline bot hints and pages (2026-12-21)

Messages may carry `"poll":{"question","options":[{"id","text","votes",
"percent","mine"}],"total","multiple","quiz"?,"closed","readonly"?}` (WhatsApp:
readonly, votes are encrypted to the phone). `{"cmd":"vote","chat","message",
"options":[ids]}` (none = take the vote back); the message comes again with
the new counts (Telegram updatePoll, Discord MESSAGE_POLL_VOTE_*).
`{"cmd":"inline_hint","chat","bot"}` → `{"ev":"inline_hint","bot","inline",
"placeholder"?}`. `inline` events carry `next` (the next page's offset);
`{"cmd":"inline_more","chat","bot","query","offset"}` → a `stickers` event with
`"append":true` and an `inline` event with `"more":true`.

## v18: delivery marks (2026-12-21)

Our messages carry `"status"`: sending | sent | delivered | read | failed
(Telegram: sending_state + last_read_outbox_message_id; WhatsApp: receipts,
kept in chat.db; Discord: sent only). `{"ev":"read_up_to","chat","message"}`
(Telegram: ours up to that id are read), `{"ev":"status","chat","ids",
"status"}` (WhatsApp receipts). A status only moves on.

## v19: forwards (2026-12-21)

Messages may carry `"forwarded"`: who or where from ("" when the network
hides it: WhatsApp keeps a forward's sender private, naming only a WhatsApp
channel). Discord forwards take their text and pictures from
`message_snapshots`; the origin is the referenced channel when it is known.

## v20: bots, Discord GIFs, previews, animated stickers (2026-12-21)

Messages may carry `"buttons"`: rows of {"text","kind" (callback | url |
switch | copy | other),"data","app"?}; `"keyboard"`: rows of texts (a bot's
keyboard) or `"keyboard_off"`. `{"cmd":"press","chat","message","data",
"app"?}` (Telegram getCallbackQueryAnswer → `{"ev":"bot_answer","text","url",
"alert"}`; Discord POST /interactions). `{"cmd":"commands","chat"}` →
`{"ev":"commands","chat","commands":[{"command","description"}]}`.
Inline results without a picture: media kind "text", the words in `emoji`.
Discord: `stickers` → pages "server_emoji" (send "text:<:name:id>") and
"gifs" (Tenor trending; send "gif:<url>"); `{"cmd":"gif_search","query"}`;
`{"cmd":"previews","chats":"id,id"}` fetches last messages for the list.
Telegram .tgs: uc-tgs (rlottie) renders frames for the picture worker.

## v21: Telegram video calls (2026-12-21)

`call` takes `"video":true` (createCall is_video). `{"cmd":"video","mode":
"camera|screen|test|off"}`: our picture (screen through PipeWire, the desktop
asks what; test = a moving chessboard, our tgcalls patch
helpers/telegram/call/test-pattern.patch). `call` events carry `video_them`
/ `video_me` (frame files in $XDG_RUNTIME_DIR: 32-byte header "UCV1", frame
number u64, width, height u32, then I420; the number moves on after the
picture), `my_video`, `their_video` (active | paused | inactive).

## v22: Discord video and screen watching; image style (2026-12-21)

uc-dcvoice identifies with video, offers H264/VP8/VP9/AV1 (decode only) in
select_protocol, maps others' video streams from op 12, asks for them (op 15
any=100), reassembles RTP (H264 single/STAP-A/FU-A, VP8), decrypts frames
with DAVE (video), decodes with libavcodec into frame files, and sends RTCP
PLI for keyframes. Events {"video":user,"path"} / {"video_off":user}.
Call events carry `videos`: [{"user","path","screen"}] and `watching`;
people carry `streaming` / `camera`. `{"cmd":"watch","user"}` → gateway op
20 STREAM_WATCH (key call:<channel>:<user> or guild:<g>:<channel>:<user>);
STREAM_CREATE (rtc_server_id) + STREAM_SERVER_UPDATE (endpoint, token) start a
listen-only uc-dcvoice (DAVE group = rtc_server_id - 1); `unwatch` → op 19.
Config style may be `image` (plain pictures), the fourth in g / G.

## v23: Discord camera (2026-12-21)

uc-dcvoice sends video: ffmpeg (v4l2 camera, or lavfi testsrc2 for tests)
encodes VP8 640x480@15 to IVF; each frame is DAVE-encrypted (codec VP8),
cut into RTP (PT 105, VP8 descriptor with picture id), sealed like audio; op
12 announces the stream (ready's streams[0].ssrc); a 320x240 preview goes to
a frame file (our user id in `videos`). Engine in: {"camera":bool},
{"test_video":bool}, {"camera_device":path}; out {"my_video":"camera|test|off"}.
Helper: `{"cmd":"video","mode"}`; op 4 self_video follows it.

## v24: requests with an id, search (2026-12-22)

`history`, `search` and `send` take an optional `"id"` (up to 40 characters).
Every event that answers such a command carries it as `"for"`, and the hub
gives those events to the window that asked, no other: a script paging through
a chat leaves no holes in an open window. The hub puts the window's number
before the id on its way to the helper and takes it off again.

- `history` with an id: its `message` events and `history_done` carry `for`.
  `history_done` may have `"note"`: what the reader should know (WhatsApp:
  older messages were asked from the phone and come later).
- `{"cmd":"search","id","chat"?,"query","limit"}` → `message` events with
  `for`, then `{"ev":"search_done","for","note"?}`. Without `chat`, in all
  chats. Telegram searches on its servers (searchChatMessages /
  searchMessages); WhatsApp what chat.db holds, and `note` says so. Discord
  has none: `chat --cli` reads the newest messages with `history` instead.
- `send` with an id: the message comes to every window as before, then
  `{"ev":"sent","for","chat","message":"<id>"}` once the network has it
  (Telegram: updateMessageSendSucceeded, not the temporary message).
- What goes wrong with any of them is an `error` with `for`, and it is the last
  answer.

- `send_file` with an id: as `send`.
- A `chat` event with `"gone":true` (and order 0): the chat has left the list
  (left, deleted or archived; Telegram).
- Telegram: `{"cmd":"td","id","request":{"@type":…}}` makes any TDLib request.
  The answer is `{"ev":"td","for","result"}`, or `sent` when the request puts a
  message out (with `"scheduled":"1"` for one that waits for its time; that one
  comes as a `message` only when it goes out), or an `error`. The helper checks
  nothing: what scripts may ask is up to `chat --cli` (`NEVER` in
  src/cli/telegram.rs).
- Telegram, signed in as a bot: `{"ev":"bot_update","update"}` with TDLib's
  updateNewCallbackQuery, updateNewInlineQuery, updateNewChatJoinRequest or
  updateChatMember.

`{"op":"linger","seconds"}` from a window to the hub: stay that long (up to 600)
after the last window has left.

`{"ev":"caught_up","up":<seconds>}` comes from the hub, not a helper: the end
of what a window that joins a running helper is told, and how long that helper
has been running.

WhatsApp `media` and its `play` and `anim`, and Discord's, may carry `"path"`
when the file is on disk already, as Telegram's do.

## v25: the list's search (2026-12-22)

- `{"cmd":"find","id","query","more"?}`: what the network finds with these
  words. Answers, all with `for`:
  - `{"ev":"found","kind":"person"|"bot"|"group"|"channel","chat","title",
    "sub","photo"?}`; `sub` is the line under the name (@name, number,
    members). A person there is no chat with yet has `"user"` in place of
    `chat` (Discord): `open_person` makes one.
  - `message` events with `"in":"messages"|"files"`, `"chat_title"`,
    `"chat_photo"?` and `"channel"?`: the window may not know the chat.
  - `{"ev":"find_done","for","note"?}` at the end; a part that fails is left
    out.
- The window asks when typing pauses, and with `"more":true` when enter is
  pressed: only then is a phone number asked of the network (whole, not digit
  by digit), and are Discord's servers and chats searched (8 and 6 newest, one
  after another).
- Telegram: searchContacts, searchChatsOnServer, searchPublicChats,
  searchPublicChat, searchMessages (all, documents, audio),
  searchUserByPhoneNumber. WhatsApp: the address book and chat.db;
  IsOnWhatsApp. Discord: friends and people with a chat;
  /guilds/<id>/messages/search and /channels/<id>/messages/search.
- `{"cmd":"open_person","id","user"}` → the `chat` event, then
  `{"ev":"opened","for","chat"}`.
- `history` with `"around":"<message>"` (half older, half newer) or
  `"after":"<message>"`: a part of a chat around a found message. Always with
  an id, so that other windows' histories get no holes.

## v26: cleaning the microphone in calls (2026-12-23)

`{"cmd":"call_voice","mode"?,"sample"?,"learn"?}`: `mode` is `off`, `noise`
(fans, keys, the room; the start) or `mine` (other people too: only the voice
in the file `sample` stays); `"learn":true` records that file anew from the
next 3 s of speech. Applied at once, and to the next calls.
`{"ev":"call_voice","what"}`: `loading`, `on`, `learning`, `learned`,
`no sample`, `slow` (the computer is too busy: `noise` for now, tried again every 5 s) or what went wrong.
See helpers/common/voice.h.

## v27: notifications (2026-12-23)

A `message` event that just came in carries `"notify":"text"` when the user's
settings on that network let it notify, or `"notify":"name"` when they also say
not to show what it says. Without the field it stays quiet: muted, ours, an
edit, history, in the archive.
- Telegram: the topic's, the chat's, or its kind's settings; a mention in a
  muted group still notifies unless that is off too.
- Discord: the server's, category's and channel's settings, mutes that ran out,
  @silent, blocked people and "do not disturb" (READY, USER_GUILD_SETTINGS_UPDATE,
  SESSIONS_REPLACE). In threads only what is to the user.
- WhatsApp: muted chats, as the phone synced them; a mention or an answer to the
  user in a muted group notifies.

Between hub and windows: `{"op":"looking","account","chat","focused"}` says what
a window shows. The hub sends `{"ev":"notify","of":{the message or call}}` to the
window used last, unless the chat is open in one with the keyboard or the message
is older than 5 minutes. That window shows it over D-Bus
(org.freedesktop.Notifications), see src/notify.rs.

## v28: WhatsApp calls (2027-01-02)

The commands and events of v12, v14 and v26, for a person's chat (voice only).
Group and video calls, and a second call during one, are left alone: they ring
on the phone. `reason` may also be `no answer` (after a minute),
`answered on another device` and `declined on another device`; `call` of an
outgoing call is `out-…`. `connecting` turns `active` with the first sound from
the other side; ours goes out from `connecting` on.

The call is in uc-whatsapp (meowcaller, copied into helpers/whatsapp/meowcaller
by get-meowcaller.sh, on the same whatsmeow as the chats). Microphone and
speakers are `uc-wavoice` (C, PulseAudio, helpers/common/voice.h), started when
the call is answered; its pipes and lines are described at the top of
helpers/whatsapp/sound/uc-wavoice.c.

## Reddit (uc-reddit, 2026-12-29)

- Reddit's chat is a Matrix server (matrix.redditspace.com). The chat page of
  reddit.com, loaded with the browser's `reddit_session` cookie, has a key for
  it that is good for a day; the helper fetches a new one before it ends.
  Cookie and key are in `<dir>/session.json` (0600). Log out forgets them here
  and tells Reddit nothing: that would sign the browser out too.
- Chats are rooms (`!id:reddit.com`), messages events (`$id`), people
  `@t2_id:reddit.com`. A chat with somebody new is `new:<person>` until the
  first message makes the room. Requests are chats titled `… (request)`:
  writing into one accepts it, reading does not.
- `edit` is an error: Reddit has none. Reactions are `custom:<mxc address>`;
  `reaction_choices` has those seen so far, and may be empty.
- File ids: `u:<address>`, `a:<person>`, `e:<reaction>`.

## Viber (uc-viber, 2026-12-29)

- A linked computer, as Viber for Linux is: the phone stays signed in and both
  get everything. Messages are end-to-end encrypted for each device; the
  account's keys, sessions and messages are in `<dir>/viber.db` (0600).
- `need_login` has `["qr"]`; `qr` links are `viber://auth?…`. `log` events say
  when the code was scanned. When the phone unlinks the computer: `error`, then
  `need_login`.
- Messages from before linking are only on the phone. Once after linking, and
  for the command `{"cmd":"old_chats"}`, the phone is asked for them; `log`
  events say that its owner has to agree there, and how far it is. When they
  are stored: `{"ev":"history_new"}`, and `chat` loads the histories anew.
  They come without `message` events. Until then `history` ends with a `note`.
- Chats are member ids, groups `g<number>`; messages are the server's tokens,
  numbers that grow with time (`out-…` until sent, then `replaces`).
- A message no key is here for shows as such, is asked for again, and is
  replaced when it comes (the same id). It notifies at once when it comes, or
  after 30 s when it does not.
- After a lost connection the same encrypted bytes go out again, under the same
  number. What was still `sending` when the helper ended is `failed` at the
  next start: it may have got there, so nothing is sent twice by itself.
- File ids: `m:<chat>|<message>` a file, `t:<chat>|<message>` its small picture,
  `p:person|group|community:<id>`, `s:<sticker>`, `u:<address>` a GIF (only of
  giphy.com, tenor.com and viber.com).
- Not there: calls (they ring on the phone), stickers and voice messages to
  send, making groups and polls, the phone's mutes.
