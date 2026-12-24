/* discord/jitter.c on made-up networks: a tone goes in, and what comes out is
 * measured. With a file of arrivals (ms, sequence, time stamp a line) and one
 * of sound (48 kHz mono s16), replays those and writes the sound to stdout. */
#include "../discord/jitter.h"
#include "../discord/rtp.h"
#include <math.h>
#include <opus/opus.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { N = 1500 }; /* 30 s */
typedef struct { double at; uint16_t seq; uint32_t ts; int k; } Pkt;
typedef struct { int n; uint8_t b[1276]; } Enc;

static int by_time(const void *a, const void *b) {
    double d = ((const Pkt *)a)->at - ((const Pkt *)b)->at;
    return d < 0 ? -1 : d > 0;
}

static unsigned rnd = 7;
static double roll(void) { return (rnd = rnd * 1103515245 + 12345, (rnd >> 16 & 32767) / 32768.0); }

static Enc *encode(const int16_t *mono, int frames) {
    int err;
    OpusEncoder *e = opus_encoder_create(JIT_RATE, JIT_CH, OPUS_APPLICATION_VOIP, &err);
    opus_encoder_ctl(e, OPUS_SET_BITRATE(64000));
    Enc *out = calloc((size_t)frames, sizeof *out);
    int16_t p[JIT_FRAME * JIT_CH];
    for (int f = 0; f < frames; f++) {
        for (int i = 0; i < JIT_FRAME; i++) p[2 * i] = p[2 * i + 1] = mono[f * JIT_FRAME + i];
        out[f].n = opus_encode(e, p, JIT_FRAME, out[f].b, sizeof out[f].b);
    }
    opus_encoder_destroy(e);
    return out;
}

typedef struct { int silent, jumps, blocks, wait; JitterStats st; } Result;

/* ppm: how much faster our sound card runs than theirs */
static Result play(Pkt *p, int n, const Enc *e, double ppm, FILE *to) {
    qsort(p, (size_t)n, sizeof *p, by_time);
    Jitter *j = jitter_new();
    Result r = {0};
    int16_t out[JIT_FRAME * JIT_CH], last = 0, before = 0;
    int i = 0, tail = 0;
    double end = p[n - 1].at;
    for (double t = 1000.3; t < end + 1000; t += 20 / (1 + ppm / 1e6)) {
        for (; i < n && p[i].at <= t; i++) jitter_put(j, p[i].seq, p[i].ts, e[p[i].k].b, (size_t)e[p[i].k].n, p[i].at);
        bool on = jitter_get(j, out, t);
        if (to) fwrite(out, sizeof out, 1, to);
        if (t > end) { tail += on; continue; }
        r.blocks++;
        if (t > 1500 && !on) r.silent++;
        for (int k = 0; k < JIT_FRAME; k++) { /* a 300 Hz tone of 8000 bends by at most 13 a sample */
            if (t > 1500 && abs(out[2 * k] - 2 * last + before) > 900) r.jumps++;
            before = last, last = out[2 * k];
        }
    }
    r.st = jitter_stats(j);
    jitter_free(j);
    if (!to && tail > 45) printf("FAIL: it does not end\n"), exit(1);
    return r;
}

static int bad;
static void expect(const char *what, Result r, int silent, int jumps, int filled, int wait_ms) {
    bool ok = r.silent <= silent && r.jumps <= jumps && r.st.filled <= filled && r.st.wait_ms <= wait_ms;
    printf("%-24s %s  silent %d, jumps %d, made up %ld, late %ld, shortened %ld, waits %d ms\n", what, ok ? "ok  " : "FAIL", r.silent, r.jumps, r.st.filled, r.st.late,
           r.st.sped, r.st.wait_ms);
    bad += !ok;
}

static Pkt net[2 * N];
static int build(double jitter, double loss, double swap, double ppm) {
    int n = 0;
    for (int k = 0; k < N; k++) {
        if (roll() < loss) continue;
        double at = 1000 + k * 20 * (1 + ppm / 1e6) + roll() * jitter;
        if (roll() < swap) at += 25;
        net[n++] = (Pkt){at, (uint16_t)(65000 + k), 4294900000u + (uint32_t)k * JIT_FRAME, k};
    }
    return n;
}

int main(int argc, char **argv) {
    if (argc == 3) {
        FILE *a = fopen(argv[1], "r"), *s = fopen(argv[2], "rb");
        static int16_t mono[JIT_FRAME * 6000];
        int have = (int)fread(mono, 2, JIT_FRAME * 6000, s) / JIT_FRAME, n = 0;
        static Pkt p[9000];
        double at;
        unsigned seq, ts, first = 0;
        while (n < 9000 && fscanf(a, "%lf %u %u", &at, &seq, &ts) == 3) {
            if (!n) first = seq;
            p[n] = (Pkt){1000 + at, (uint16_t)seq, ts, (int)((uint16_t)(seq - first + 50)) % have};
            n++;
        }
        Enc *e = encode(mono, have);
        Result r = play(p, n, e, 0, stdout);
        free(e);
        fprintf(stderr, "%d packets: silent %d of %d, made up %ld, late %ld, shortened %ld, waits %d ms\n", n, r.silent, r.blocks, r.st.filled, r.st.late, r.st.sped, r.st.wait_ms);
        return 0;
    }
    /* extension (2) + payload (3) + padding (4, itself counted) */
    const uint8_t with[] = {0xB0}, without[] = {0x90}, p[] = {9, 9, 1, 2, 3, 0, 0, 0, 4}, all[] = {0, 0, 3}, none[] = {1, 2, 0}, more[] = {1, 2, 200};
    bool fine = rtp_payload(with, p, 9, 2) == 3 && rtp_payload(without, p, 9, 2) == 7 && !rtp_payload(with, all, 3, 0) && !rtp_payload(with, none, 3, 0) &&
                !rtp_payload(with, more, 3, 0) && !rtp_payload(with, p, 2, 2) && !rtp_payload(without, p, 2, 8);
    printf("padding                  %s\n", fine ? "ok" : "FAIL");
    bad += !fine;
    int16_t *tone = malloc(N * JIT_FRAME * sizeof *tone);
    for (int i = 0; i < N * JIT_FRAME; i++) tone[i] = (int16_t)(8000 * sin(2 * M_PI * 300 * i / JIT_RATE));
    Enc *e = encode(tone, N);
    int n;
    n = build(0, 0, 0, 0);
    /* (the tone stops without a word: five pieces are made up behind it) */
    expect("even", play(net, n, e, 0, NULL), 0, 0, 5, 60);
    n = build(25, 0, 0, 0);
    expect("uneven, 25 ms", play(net, n, e, 0, NULL), 0, 0, 10, 80);
    n = build(80, 0, 0, 0);
    expect("uneven, 80 ms", play(net, n, e, 0, NULL), 0, 0, 40, 140);
    n = build(5, 0, 0.05, 0);
    expect("5 % swapped", play(net, n, e, 0, NULL), 0, 0, 15, 80);
    n = build(5, 0.05, 0, 0);
    expect("5 % lost", play(net, n, e, 0, NULL), 0, 20, 110, 60);
    n = build(5, 0, 0, 300);
    expect("their clock is slower", play(net, n, e, 0, NULL), 0, 0, 10, 80);
    n = build(5, 0, 0, -300);
    expect("their clock is faster", play(net, n, e, 0, NULL), 0, 0, 5, 80);
    n = build(5, 0, 0, 0);
    for (int i = 0; i < n; i++) /* nothing for 300 ms, then all at once, twice */
        for (int s = 0; s < 2; s++)
            if (net[i].at > 9000 + s * 9000 && net[i].at < 9300 + s * 9000) net[i].at = 9300 + s * 9000 + i * 0.01;
    Result r = play(net, n, e, 0, NULL);
    expect("300 ms of nothing", r, 24, 4, 20, 240);
    /* a bad connection: every 700 ms what was said in the last 300 comes at once, in any order */
    n = build(5, 0, 0, 0);
    for (int i = 0; i < n; i++) {
        double in = fmod(net[i].at, 700);
        if (in > 400) net[i].at += 700 - in + roll();
    }
    expect("in clumps of 300 ms", play(net, n, e, 0, NULL), 30, 4, 25, 400);
    n = build(5, 0, 0, 0);
    for (int i = 0; i < n; i++)
        if (net[i].k >= 700) net[i].at += 5000, net[i].ts += 240000; /* a pause, after the silent packets */
        else if (net[i].k >= 695) memcpy(e[net[i].k].b, "\xF8\xFF\xFE", 3), e[net[i].k].n = 3;
    expect("a pause of 5 s", play(net, n, e, 0, NULL), 260, 2, 5, 60);
    /* anything at all may come from outside */
    Jitter *j = jitter_new();
    int16_t out[JIT_FRAME * JIT_CH];
    for (int i = 0; i < 30000; i++) {
        uint8_t b[1400];
        size_t len = (size_t)(roll() * sizeof b);
        for (size_t k = 0; k < len; k++) b[k] = (uint8_t)(roll() * 256);
        jitter_put(j, (uint16_t)(roll() < 0.9 ? i : roll() * 65536), (uint32_t)(roll() * 4e9), b, len, i * 20 + roll() * 200);
        if (roll() < 0.95) jitter_get(j, out, i * 20);
    }
    jitter_free(j);
    printf("nonsense                 ok\n");
    free(e);
    free(tone);
    return bad != 0;
}
