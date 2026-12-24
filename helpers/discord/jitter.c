/* See jitter.h. */
#include "jitter.h"
#include <math.h>
#include <opus/opus.h>
#include <stdlib.h>
#include <string.h>

enum {
    SLOTS = 128,         /* packets kept: 2.6 s */
    BINS = 32,           /* lateness, 20 ms each */
    LEAST = 3, MOST = 30, /* packets to wait for: 60 to 600 ms */
    MADE_UP = 5,         /* 20 ms pieces made up before we call it a pause */
    FADE = 240,          /* 5 ms */
    WINDOW = 480,        /* what is compared to find a place to cut */
    CUT_MIN = 96, CUT_MAX = 480,
};

struct Jitter {
    OpusDecoder *dec;
    struct { bool used; uint16_t seq; int n; uint8_t b[1276]; } slot[SLOTS];
    int count;
    bool have, playing, quiet;
    uint16_t next;
    double since; /* when the first packet after a pause came */
    int missed;   /* pieces made up in a row */
    bool fade_in;
    /* how late packets come, against the earliest of the last seconds */
    uint32_t ts0;
    double at0, low[2], turn;
    float late[BINS];
    int target;
    /* packets waiting that are never needed: cut out bit by bit */
    int least, seen, surplus;
    bool rest;
    int16_t pcm[(5760 + JIT_FRAME) * JIT_CH];
    int n_pcm, last; /* samples per channel; the length of the last packet */
    JitterStats st;
};

Jitter *jitter_new(void) {
    Jitter *j = calloc(1, sizeof *j);
    int err;
    if (!j) return NULL;
    j->dec = opus_decoder_create(JIT_RATE, JIT_CH, &err);
    if (!j->dec) {
        free(j);
        return NULL;
    }
    j->late[1] = 1;
    j->target = 3;
    j->least = SLOTS;
    j->last = JIT_FRAME;
    return j;
}

void jitter_free(Jitter *j) {
    if (!j) return;
    opus_decoder_destroy(j->dec);
    free(j);
}

JitterStats jitter_stats(const Jitter *j) {
    JitterStats s = j->st;
    s.wait_ms = j->target * 20;
    return s;
}

static void empty(Jitter *j) {
    for (int i = 0; i < SLOTS; i++) j->slot[i].used = false;
    j->count = 0;
    j->playing = false;
}

/* how long packets should wait: for 97 of 100 to be there in time */
static void measure(Jitter *j, uint32_t ts, double now) {
    double d = now - j->at0 - (int32_t)(ts - j->ts0) / (JIT_RATE / 1000.0);
    double first = j->low[0] < j->low[1] ? j->low[0] : j->low[1];
    if (!j->at0 || fabs(d - first) > 1000) { /* a new clock */
        j->at0 = now, j->ts0 = ts;
        j->low[0] = j->low[1] = 0;
        j->turn = now;
        return;
    }
    if (now - j->turn > 5000) j->low[1] = j->low[0], j->low[0] = d, j->turn = now;
    if (d < j->low[0]) j->low[0] = d;
    first = j->low[0] < j->low[1] ? j->low[0] : j->low[1];
    int bin = (int)((d - first) / 20);
    float sum = 0;
    /* a stall is learnt from at once and forgotten slowly (some 20 s) */
    float weight = bin + 2 > j->target ? 0.02f : 0.002f;
    for (int i = 0; i < BINS; i++) j->late[i] *= 1 - weight;
    j->late[bin < BINS ? bin : BINS - 1] += weight;
    int k = 0;
    while (k < BINS - 1 && (sum += j->late[k]) < 0.97f) k++;
    j->target = k + 2 < LEAST ? LEAST : k + 2 > MOST ? MOST : k + 2;
}

void jitter_put(Jitter *j, uint16_t seq, uint32_t ts, const uint8_t *b, size_t n, double now) {
    if (!n || n > sizeof j->slot[0].b) return;
    if (j->have) {
        int ahead = (int16_t)(seq - j->next);
        if (ahead >= SLOTS || ahead < -SLOTS * 4) { /* it starts over */
            empty(j);
            j->have = false;
        } else if (ahead < 0) {
            j->st.late++;
            measure(j, ts, now);
            return;
        }
    }
    measure(j, ts, now);
    if (!j->have) j->have = true, j->next = (uint16_t)(seq - (LEAST - 1)); /* those before it may still come */
    int i = seq % SLOTS;
    if (j->slot[i].used) return;
    if (!j->count && !j->playing) j->since = now;
    j->slot[i].used = true;
    j->slot[i].seq = seq;
    j->slot[i].n = (int)n;
    memcpy(j->slot[i].b, b, n);
    j->count++;
}

static void fade(int16_t *p, int n, bool in) {
    for (int i = 0; i < n; i++)
        for (int c = 0; c < JIT_CH; c++) p[i * JIT_CH + c] = (int16_t)(p[i * JIT_CH + c] * (in ? i : n - i) / n);
}

/* takes out one or more periods of the voice where both ends fit; how many
 * samples went, 0 when nothing fits */
static int shorten(int16_t *p, int n) {
    if (n < WINDOW + CUT_MAX) return 0;
    float m[WINDOW + CUT_MAX], e = 0, best = 0;
    for (int i = 0; i < WINDOW + CUT_MAX; i++) m[i] = (float)(p[i * JIT_CH] + p[i * JIT_CH + 1]) / 65536;
    for (int i = 0; i < WINDOW; i++) e += m[i] * m[i];
    int cut = 0;
    if (e < WINDOW * 1e-6f) cut = CUT_MAX; /* silence fits everywhere */
    for (int l = CUT_MIN; !(e < WINDOW * 1e-6f) && l <= CUT_MAX; l += 2) {
        float x = 0, y = 1e-9f;
        for (int i = 0; i < WINDOW; i += 2) x += m[i] * m[i + l], y += m[i + l] * m[i + l];
        float r = x / sqrtf(y * e / 2);
        if (r > best) best = r, cut = l;
    }
    if (!cut || (best < 0.6f && e >= WINDOW * 1e-6f)) return 0;
    for (int i = 0; i < WINDOW; i++)
        for (int c = 0; c < JIT_CH; c++) {
            int a = p[i * JIT_CH + c], b = p[(i + cut) * JIT_CH + c];
            p[i * JIT_CH + c] = (int16_t)(a + (b - a) * i / WINDOW);
        }
    memmove(p + WINDOW * JIT_CH, p + (WINDOW + cut) * JIT_CH, (size_t)(n - WINDOW - cut) * JIT_CH * sizeof *p);
    return cut;
}

/* one more packet's worth behind j->pcm; false: a pause */
static bool more(Jitter *j, double now) {
    int16_t *to = j->pcm + j->n_pcm * JIT_CH;
    if (!j->playing) {
        if (!j->count || (j->count < j->target && now - j->since < j->target * 20)) return false;
        j->playing = true;
        j->fade_in = true;
        j->missed = 0;
        j->least = SLOTS, j->seen = j->surplus = 0;
        while (!j->slot[j->next % SLOTS].used) j->next++;
    }
    if (j->count < j->least) j->least = j->count;
    if (++j->seen >= 25) { /* half a second in which this many were never needed */
        j->surplus = j->least > j->target ? (j->least - j->target) * JIT_FRAME : 0;
        j->least = SLOTS, j->seen = 0;
    }
    int got, i = j->next % SLOTS;
    if (j->slot[i].used) {
        const uint8_t *b = j->slot[i].b;
        int n = j->slot[i].n;
        got = opus_decode(j->dec, b, n, to, 5760, 0);
        j->slot[i].used = false;
        j->count--;
        j->next++;
        j->st.played++;
        j->quiet = n == 3 && b[0] == 0xF8 && b[1] == 0xFF && b[2] == 0xFE; /* sent before going quiet */
        if (got <= 0) return false;
        j->last = got;
        if (j->missed) j->missed = 0;
        if (j->surplus > 0 && !(j->rest = !j->rest)) {
            int cut = shorten(to, got);
            j->surplus -= cut;
            got -= cut;
            j->st.sped += cut > 0;
        }
    } else if (!j->count && (j->quiet || j->missed >= MADE_UP)) {
        j->playing = false;
        return false;
    } else {
        /* lost (there are later ones): the next packet may carry it in small;
         * or none is there yet: the voice is held, and the wait grows by that */
        int k = (uint16_t)(j->next + 1) % SLOTS, len = j->last > 5760 ? 5760 : j->last;
        bool lost = j->count > 0;
        if (lost && j->missed >= MADE_UP) { /* a long gap: on to what is there */
            while (!j->slot[j->next % SLOTS].used) j->next++;
            j->fade_in = true;
            j->missed = 0;
            return more(j, now);
        }
        if (lost && j->slot[k].used) got = opus_decode(j->dec, j->slot[k].b, j->slot[k].n, to, len, 1);
        else got = opus_decode(j->dec, NULL, 0, to, len, 0);
        if (lost) j->next++;
        if (got <= 0) return false;
        j->st.filled++;
        if (++j->missed == MADE_UP) {
            fade(to, got, false);
        }
    }
    if (j->fade_in) fade(to, got < FADE ? got : FADE, true), j->fade_in = false;
    j->n_pcm += got;
    return true;
}

bool jitter_get(Jitter *j, int16_t *pcm, double now) {
    while (j->n_pcm < JIT_FRAME && more(j, now)) {}
    int n = j->n_pcm < JIT_FRAME ? j->n_pcm : JIT_FRAME;
    if (n < JIT_FRAME && n) fade(j->pcm, n, false);
    memcpy(pcm, j->pcm, (size_t)n * JIT_CH * sizeof *pcm);
    memset(pcm + n * JIT_CH, 0, (size_t)(JIT_FRAME - n) * JIT_CH * sizeof *pcm);
    j->n_pcm -= n;
    memmove(j->pcm, j->pcm + n * JIT_CH, (size_t)j->n_pcm * JIT_CH * sizeof *pcm);
    return n > 0;
}
