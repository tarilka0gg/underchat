/* Telegram voice calls (tgcall.c): TDLib setup + the uc-tgcall engine. */
#ifndef TGCALL_H
#define TGCALL_H
#include <stdbool.h>
#include <stdint.h>
#include <yyjson.h>

/* ask uc-tgcall which call versions it speaks (once, at start) */
void tg_call_init(void);
/* updateCall / updateNewCallSignalingData; false when it isn't one */
bool tg_call_update(const char *type, yyjson_val *obj);
void tg_cmd_call(int64_t user, bool video);
/* our picture in the call: camera | screen | test | off */
void tg_cmd_video(const char *mode);
void tg_cmd_answer(int64_t call);
void tg_cmd_hangup(int64_t call);
void tg_cmd_mute(bool on);
/* hear nothing (and the speaker silent) */
void tg_cmd_deafen(bool on);
void tg_cmd_noise(bool off); /* take the noise out of our microphone */
/* PulseAudio device names ("" = default; NULL = unchanged) */
void tg_cmd_devices(const char *input, const char *output);
/* hang up and stop the engine (quitting) */
void tg_call_quit(void);
#endif
