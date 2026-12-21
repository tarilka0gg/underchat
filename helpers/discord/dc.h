/* Shared between the Discord helper's parts. */
#ifndef DC_H
#define DC_H
#include "../common/uc.h"
#include <stddef.h>

/* (`make check` builds with others: a stand-in on this machine) */
#ifndef API
#define API "https://discord.com/api/v10"
#define GATEWAY "wss://gateway.discord.gg"
#endif
#define UA "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"

typedef struct { char *p; size_t n; } buf;
/* curl write callback appending to a buf (NUL-terminated) */
size_t on_body(char *d, size_t s, size_t n, void *u);

/* chats (dcchat.c): start with a working token and the account dir */
void dc_start(const char *token, const char *dir);
/* stop the live connection (logout, quit) */
void dc_stop(void);
/* a chat command (history, send, …); 0 when it isn't one */
int dc_cmd(const char *cmd, yyjson_val *c);

/* for calls (dccall.c) */
/* send a gateway message (queued; the gateway loop sends it) */
void dc_gw_send(const char *json);
/* our user id ("" before READY) */
const char *dc_me(void);
/* a chat's title, copied into out ("" when unknown) */
void dc_chat_title(const char *chat, char *out, size_t cap);
/* the people in a channel's voice (up to max); how many */
typedef struct { char id[24], name[128], avatar[160]; int mic_off, sound_off, streaming, camera; } dc_person;
int dc_voice_people(const char *chan, dc_person *out, int max);
/* a channel's voice people changed (dccall.c shows it when it's the call) */
void dc_call_people_changed(const char *chan);
/* the server of a voice channel ("" for DMs and the rest) */
void dc_chat_guild(const char *chat, char *out, size_t cap);
/* a REST call; the HTTP status (0 = unreachable) */
long dc_rest(const char *method, const char *path, const char *json);
/* the account's folder */
const char *dc_dir(void);

/* calls: gateway events (1 = handled), commands (1 = handled), quitting */
int dc_call_event(const char *t, yyjson_val *d);
int dc_call_cmd(const char *cmd, yyjson_val *c);
void dc_call_quit(void);
#endif
