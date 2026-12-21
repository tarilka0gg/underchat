/* Video for uc-dcvoice (dcvideo.c): RTP → frames → decoded → frame files. */
#ifndef DCVIDEO_H
#define DCVIDEO_H
#include <stddef.h>
#include <stdint.h>

enum { VID_H264 = 1, VID_VP8, VID_VP9, VID_AV1, VID_H265 };

/* frame files go into `dir`; `say` reports {"video":user,"path"} when a
 * person's video starts and {"video_off":user} when it stops */
void vid_init(const char *dir, void (*say)(const char *fmt, ...));
/* one RTP packet's payload (decrypted, header extension skipped): the whole
 * encoded frame (malloc'd, to decrypt and decode) once its last packet
 * came, else NULL; ask_keyframe set when a whole picture should be asked
 * for (a lost packet, a new stream) */
uint8_t *vid_rtp(uint32_t ssrc, int codec, uint16_t seq, uint32_t ts, int marker, const uint8_t *p, size_t n, size_t *frame_len, int *ask_keyframe);
/* decode a frame (end-to-end decrypted) of `user`'s stream; -1 on errors */
int vid_decode(uint32_t ssrc, const char *user, const uint8_t *frame, size_t n);
/* a picture of ours (I420, w x h) into stream `ssrc`'s frame file (our
 * camera's preview) */
int vid_put_i420(uint32_t ssrc, const char *user, const uint8_t *planes, int w, int h);
/* drop streams that went quiet (call now and then) */
void vid_tick(void);
void vid_forget(uint32_t ssrc);
void vid_close(void);
#endif
