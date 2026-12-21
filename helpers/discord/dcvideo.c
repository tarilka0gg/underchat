/* Video for uc-dcvoice: RTP packets → whole encoded frames (H264, VP8;
 * VP9 / AV1 passed whole as they come), the caller decrypts them (DAVE),
 * then libavcodec decodes them into frame files the chat window reads (the
 * same files Telegram's calls use: 32-byte header "UCV1", frame number u64,
 * width, height u32, then I420 at most VID_MAX wide). */
#define _GNU_SOURCE
#include "dcvideo.h"
#include <fcntl.h>
#include <libavcodec/avcodec.h>
#include <libavutil/frame.h>
#include <libswscale/swscale.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define VID_MAX 960
#define HDR 32
#define MAX_BYTES ((size_t)VID_MAX * VID_MAX * 3 / 2)
#define MAX_STREAMS 16

typedef struct {
    uint32_t ssrc;
    int codec;
    /* the frame being put together */
    uint8_t *buf;
    size_t n, cap;
    uint32_t ts;
    uint16_t next_seq;
    int have, broken;
    /* decoding and the file */
    AVCodecContext *dec;
    AVFrame *pic;
    struct SwsContext *sws;
    int sw, sh, sfmt, dw, dh;
    uint8_t *mem;
    uint64_t number;
    char path[600], user[32];
    long last_ms;
} stream;

static stream streams[MAX_STREAMS];
static char dir[512] = "/tmp";
static void (*say)(const char *fmt, ...);

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000L + t.tv_nsec / 1000000;
}

void vid_init(const char *where, void (*say_fn)(const char *fmt, ...)) {
    if (where && *where) snprintf(dir, sizeof dir, "%s", where);
    say = say_fn;
}

static stream *get(uint32_t ssrc, int make) {
    for (int i = 0; i < MAX_STREAMS; i++)
        if (streams[i].ssrc == ssrc && (streams[i].buf || streams[i].dec || streams[i].mem)) return &streams[i];
    if (!make) return NULL;
    for (int i = 0; i < MAX_STREAMS; i++)
        if (!streams[i].buf && !streams[i].dec && !streams[i].mem) {
            memset(&streams[i], 0, sizeof streams[i]);
            streams[i].ssrc = ssrc;
            return &streams[i];
        }
    return NULL;
}

static void put(stream *s, const uint8_t *p, size_t n) {
    if (s->n + n > s->cap) {
        size_t cap = (s->n + n) * 2 + 4096;
        uint8_t *b = realloc(s->buf, cap);
        if (!b) { s->broken = 1; return; }
        s->buf = b;
        s->cap = cap;
    }
    memcpy(s->buf + s->n, p, n);
    s->n += n;
}

static const uint8_t START[4] = {0, 0, 0, 1};

/* one packet's share of the frame, as WebRTC's depacketizers rebuild it */
static void depacketize(stream *s, const uint8_t *p, size_t n) {
    if (!n) return;
    if (s->codec == VID_H264) {
        int t = p[0] & 0x1f;
        if (t >= 1 && t <= 23) {
            put(s, START, 4);
            put(s, p, n);
        } else if (t == 24) {
            /* STAP-A: several NAL units, each with its size */
            size_t i = 1;
            while (i + 2 <= n) {
                size_t len = (size_t)p[i] << 8 | p[i + 1];
                i += 2;
                if (i + len > n) { s->broken = 1; break; }
                put(s, START, 4);
                put(s, p + i, len);
                i += len;
            }
        } else if (t == 28 && n >= 2) {
            /* FU-A: one NAL unit in pieces */
            if (p[1] & 0x80) {
                uint8_t h = (uint8_t)((p[0] & 0xe0) | (p[1] & 0x1f));
                put(s, START, 4);
                put(s, &h, 1);
            }
            put(s, p + 2, n - 2);
        }
    } else if (s->codec == VID_VP8) {
        /* the payload descriptor goes, the rest is the frame */
        size_t i = 1;
        if (p[0] & 0x80) {
            if (n < 2) return;
            uint8_t x = p[1];
            i = 2;
            if (x & 0x80) i += (i < n && (p[i] & 0x80)) ? 2 : 1;
            if (x & 0x40) i++;
            if (x & 0x30) i++;
        }
        if (i < n) put(s, p + i, n - i);
    } else {
        put(s, p, n);
    }
}

uint8_t *vid_rtp(uint32_t ssrc, int codec, uint16_t seq, uint32_t ts, int marker, const uint8_t *p, size_t n, size_t *frame_len, int *ask_keyframe) {
    *frame_len = 0;
    *ask_keyframe = 0;
    stream *s = get(ssrc, 1);
    if (!s) return NULL;
    if (s->codec != codec) {
        /* a new stream or a codec change: start over, ask for a whole picture */
        s->codec = codec;
        s->n = 0;
        s->have = 0;
        if (s->dec) avcodec_free_context(&s->dec);
        *ask_keyframe = 1;
    }
    if (!s->have || ts != s->ts) {
        /* a new frame starts (the last one never ended: lost) */
        if (s->have && s->n) *ask_keyframe = 1;
        s->n = 0;
        s->broken = 0;
        s->ts = ts;
        s->have = 1;
    } else if (seq != s->next_seq) {
        s->broken = 1; /* a packet of this frame went missing */
    }
    s->next_seq = (uint16_t)(seq + 1);
    depacketize(s, p, n);
    if (!marker) return NULL;
    s->have = 0;
    if (s->broken || !s->n) {
        *ask_keyframe = 1;
        return NULL;
    }
    uint8_t *f = malloc(s->n);
    if (!f) return NULL;
    memcpy(f, s->buf, s->n);
    *frame_len = s->n;
    return f;
}

static int open_file(stream *s) {
    snprintf(s->path, sizeof s->path, "%s/dcvideo-%d-%u.yuv", dir, (int)getpid(), s->ssrc);
    int fd = open(s->path, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    if (ftruncate(fd, HDR + MAX_BYTES) == 0) {
        void *m = mmap(NULL, HDR + MAX_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m != MAP_FAILED) s->mem = m;
    }
    close(fd);
    if (!s->mem) return -1;
    memcpy(s->mem, "UCV1", 4);
    return 0;
}

int vid_decode(uint32_t ssrc, const char *user, const uint8_t *f, size_t n) {
    stream *s = get(ssrc, 0);
    if (!s) return -1;
    if (user && *user) snprintf(s->user, sizeof s->user, "%s", user);
    if (!s->dec) {
        enum AVCodecID id = s->codec == VID_H264 ? AV_CODEC_ID_H264 : s->codec == VID_VP8 ? AV_CODEC_ID_VP8
                          : s->codec == VID_VP9 ? AV_CODEC_ID_VP9 : s->codec == VID_AV1 ? AV_CODEC_ID_AV1 : AV_CODEC_ID_HEVC;
        const AVCodec *c = avcodec_find_decoder(id);
        if (!c) return -1;
        s->dec = avcodec_alloc_context3(c);
        s->dec->thread_count = 2;
        if (avcodec_open2(s->dec, c, NULL) < 0) {
            avcodec_free_context(&s->dec);
            return -1;
        }
        if (!s->pic) s->pic = av_frame_alloc();
    }
    AVPacket *pkt = av_packet_alloc();
    if (!pkt) return -1;
    pkt->data = (uint8_t *)f;
    pkt->size = (int)n;
    int bad = avcodec_send_packet(s->dec, pkt) < 0;
    av_packet_free(&pkt);
    while (avcodec_receive_frame(s->dec, s->pic) == 0) {
        AVFrame *pic = s->pic;
        int w = pic->width, h = pic->height;
        if (w <= 0 || h <= 0) continue;
        int dw = w, dh = h;
        if (dw > VID_MAX || dh > VID_MAX) {
            double k = (double)VID_MAX / (dw > dh ? dw : dh);
            dw = (int)(dw * k);
            dh = (int)(dh * k);
        }
        dw &= ~1;
        dh &= ~1;
        if (!s->sws || s->sw != w || s->sh != h || s->sfmt != pic->format || s->dw != dw || s->dh != dh) {
            sws_freeContext(s->sws);
            s->sws = sws_getContext(w, h, pic->format, dw, dh, AV_PIX_FMT_YUV420P, SWS_BILINEAR, NULL, NULL, NULL);
            s->sw = w, s->sh = h, s->sfmt = pic->format, s->dw = dw, s->dh = dh;
        }
        if (!s->sws) continue;
        if (!s->mem && open_file(s) == 0 && say) say("{\"video\":\"%s\",\"path\":\"%s\"}", s->user, s->path);
        if (!s->mem) continue;
        uint8_t *y = s->mem + HDR, *u = y + (size_t)dw * dh, *v = u + (size_t)(dw / 2) * (dh / 2);
        uint8_t *dst[3] = {y, u, v};
        int stride[3] = {dw, dw / 2, dw / 2};
        sws_scale(s->sws, (const uint8_t *const *)pic->data, pic->linesize, 0, h, dst, stride);
        uint32_t dims[2] = {(uint32_t)dw, (uint32_t)dh};
        memcpy(s->mem + 16, dims, 8);
        __atomic_store_n((uint64_t *)(s->mem + 8), ++s->number, __ATOMIC_RELEASE);
        s->last_ms = now_ms();
    }
    return bad ? -1 : 0;
}

int vid_put_i420(uint32_t ssrc, const char *user, const uint8_t *planes, int w, int h) {
    /* a picture of ours (the camera's preview), already I420 */
    stream *s = get(ssrc, 1);
    if (!s || w <= 0 || h <= 0 || (size_t)w * h * 3 / 2 > MAX_BYTES) return -1;
    if (user && *user) snprintf(s->user, sizeof s->user, "%s", user);
    if (!s->mem && open_file(s) == 0 && say) say("{\"video\":\"%s\",\"path\":\"%s\"}", s->user, s->path);
    if (!s->mem) return -1;
    memcpy(s->mem + HDR, planes, (size_t)w * h * 3 / 2);
    uint32_t dims[2] = {(uint32_t)w, (uint32_t)h};
    memcpy(s->mem + 16, dims, 8);
    __atomic_store_n((uint64_t *)(s->mem + 8), ++s->number, __ATOMIC_RELEASE);
    s->last_ms = now_ms();
    s->buf = s->buf ? s->buf : malloc(1); /* marks the slot as taken */
    return 0;
}

void vid_tick(void) {
    /* a stream that stopped (camera off, gone): its file goes */
    long now = now_ms();
    for (int i = 0; i < MAX_STREAMS; i++) {
        stream *s = &streams[i];
        if (s->mem && s->last_ms && now - s->last_ms > 3000) {
            if (say) say("{\"video_off\":\"%s\"}", s->user);
            vid_forget(s->ssrc);
        }
    }
}

void vid_forget(uint32_t ssrc) {
    stream *s = get(ssrc, 0);
    if (!s) return;
    if (s->mem) {
        munmap(s->mem, HDR + MAX_BYTES);
        unlink(s->path);
    }
    if (s->dec) avcodec_free_context(&s->dec);
    if (s->pic) av_frame_free(&s->pic);
    sws_freeContext(s->sws);
    free(s->buf);
    memset(s, 0, sizeof *s);
}

void vid_close(void) {
    for (int i = 0; i < MAX_STREAMS; i++)
        if (streams[i].buf || streams[i].dec || streams[i].mem) vid_forget(streams[i].ssrc);
}
