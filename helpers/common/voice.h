/* Cleans our microphone in calls. Three ways:
 *   VOICE_OFF    as it comes
 *   VOICE_NOISE  fans, keys, the room taken out (RNNoise; +20 ms)
 *   VOICE_MINE   other people too: only the voice of a saved 3 s sample stays
 *                (VoxLock on ONNX Runtime, loaded when asked for; +34 ms)
 * Everything runs on this computer. One thread calls voice_clean(); the rest
 * may be called from any. */
#pragma once
#include <stdbool.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
enum { VOICE_OFF, VOICE_NOISE, VOICE_MINE };
enum { VOICE_BLOCK = 960 }; /* 20 ms at 48 kHz, mono */

typedef struct Voice Voice;
/* sample: where the voice sample is kept. told(): "loading", "on", "learning",
 * "learned", "no sample", "slow" (too slow just now: noise removal alone, tried again every 5 s) or
 * what went wrong; from any thread. The model is looked for beside the
 * program, in voxlock/. */
Voice *voice_new(const char *sample, void (*told)(const char *what));
void voice_free(Voice *v);
void voice_mode(Voice *v, int mode);
int voice_mode_named(const char *name); /* off | noise | mine */
/* take a new sample from the next 3 s of speech */
void voice_learn(Voice *v);
/* cleans VOICE_BLOCK samples in place */
void voice_clean(Voice *v, int16_t *pcm);
#ifdef __cplusplus
}
#endif
