/* uc-wavoice: microphone and speakers of a WhatsApp call, for uc-whatsapp
 * (the call itself is done there; Go can't talk to PulseAudio without C).
 *
 * fd 3: the other side's sound in, fd 4: our microphone out; both 16-bit mono
 * at 16 kHz, as WhatsApp's codec takes it.
 * stdin, JSON lines, all optional and at any time: {"input":dev,"output":dev}
 * (PulseAudio device names; "" = the default), {"voice":"off|noise|mine"},
 * {"voice_sample":file}  (first line only), {"voice_learn":true},
 * {"mute":bool}, {"deaf":bool}, {"stop":true}. The first line starts it.
 * Stops when stdin closes.
 * stdout: {"speaking":"me|them","on":bool}, {"voice":what} (see
 * ../../common/voice.h), {"error":text}. */
#define _GNU_SOURCE
#include "../../common/voice.h"
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <pulse/error.h>
#include <pulse/simple.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <yyjson.h>

enum {
    RATE = 16000,      /* WhatsApp's */
    PART = 320,        /* 20 ms of it */
    MIC_RATE = 48000,  /* what voice_clean() takes */
    TAPS = 47,
    /* the other side's sound waiting to be played: what we start with (their
     * packets hold 60 ms and come in clumps), and where it is cut down when
     * their clock runs faster than our sound card's */
    START = RATE * 12 / 100,
    TOO_MUCH = RATE * 40 / 100,
};

static atomic_bool quit, muted, deaf;
static atomic_int dev_gen;
static pthread_mutex_t dev_mu = PTHREAD_MUTEX_INITIALIZER, out_mu = PTHREAD_MUTEX_INITIALIZER;
static char in_dev[256], out_dev[256];
static Voice *voice;

static pthread_mutex_t ring_mu = PTHREAD_MUTEX_INITIALIZER;
static int16_t ring[RATE]; /* a second */
static size_t ring_at, ring_n;

static void say(const char *key, const char *what, int on) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, key, what);
    if (on >= 0) yyjson_mut_obj_add_bool(d, o, "on", on);
    char *s = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    if (!s) return;
    pthread_mutex_lock(&out_mu);
    puts(s);
    fflush(stdout);
    pthread_mutex_unlock(&out_mu);
    free(s);
}

static void say_voice(const char *what) { say("voice", what, -1); }

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000L + t.tv_nsec / 1000000;
}

/* Who talks: loud enough now, and until 400 ms after. */
typedef struct { const char *who; long loud_at; bool on; } Talk;

static void talk(Talk *t, const int16_t *pcm, size_t n) {
    double sum = 0;
    for (size_t i = 0; i < n; i++) sum += (double)pcm[i] * pcm[i];
    long now = now_ms();
    if (sum / (double)n > 300.0 * 300.0) t->loud_at = now;
    bool on = t->loud_at && now - t->loud_at < 400;
    if (on != t->on) say("speaking", t->who, t->on = on);
}

static pa_simple *pulse(pa_stream_direction_t dir) {
    bool out = dir == PA_STREAM_PLAYBACK;
    uint32_t rate = out ? RATE : MIC_RATE, ms = rate * 2 / 1000;
    pa_sample_spec spec = {PA_SAMPLE_S16LE, rate, 1};
    pa_buffer_attr a = {(uint32_t)-1, ms * 60, (uint32_t)-1, (uint32_t)-1, ms * 20};
    char dev[256];
    pthread_mutex_lock(&dev_mu);
    snprintf(dev, sizeof dev, "%s", out ? out_dev : in_dev);
    pthread_mutex_unlock(&dev_mu);
    int err = 0;
    pa_simple *s = pa_simple_new(NULL, "chat", dir, *dev ? dev : NULL, out ? "call" : "call microphone", &spec, NULL, &a, &err);
    if (!s) {
        char m[200];
        snprintf(m, sizeof m, "%s: %s", out ? "sound" : "microphone", pa_strerror(err));
        say("error", m, -1);
    }
    return s;
}

/* 48 kHz to 16 kHz: everything above 7.4 kHz out, then every third sample. */
static float taps[TAPS];

static void taps_make(void) {
    double sum = 0, cut = 7400.0 / MIC_RATE;
    for (int i = 0; i < TAPS; i++) {
        double x = i - (TAPS - 1) / 2.0, w = 0.54 - 0.46 * cos(2 * M_PI * i / (TAPS - 1));
        double v = (x == 0 ? 2 * cut : sin(2 * M_PI * cut * x) / (M_PI * x)) * w;
        taps[i] = (float)v;
        sum += v;
    }
    for (int i = 0; i < TAPS; i++) taps[i] /= (float)sum;
}

static void down3(const int16_t in[VOICE_BLOCK], int16_t out[PART]) {
    static float past[TAPS - 1 + VOICE_BLOCK];
    for (int i = 0; i < VOICE_BLOCK; i++) past[TAPS - 1 + i] = in[i];
    for (int i = 0; i < PART; i++) {
        float v = 0;
        for (int k = 0; k < TAPS; k++) v += past[3 * i + k] * taps[k];
        out[i] = (int16_t)(v > 32767 ? 32767 : v < -32768 ? -32768 : lrintf(v));
    }
    memmove(past, past + VOICE_BLOCK, (TAPS - 1) * sizeof *past);
}

/* microphone → voice.h → 16 kHz → fd 4 */
static void *mic_thread(void *arg) {
    (void)arg;
    _Static_assert(VOICE_BLOCK == 3 * PART, "20 ms both");
    int gen = atomic_load(&dev_gen);
    pa_simple *mic = pulse(PA_STREAM_RECORD);
    int16_t pcm[VOICE_BLOCK], out[PART];
    Talk me = {.who = "me"};
    while (!atomic_load(&quit)) {
        if (gen != atomic_load(&dev_gen)) {
            gen = atomic_load(&dev_gen);
            if (mic) pa_simple_free(mic);
            mic = pulse(PA_STREAM_RECORD);
        }
        if (!mic || pa_simple_read(mic, pcm, sizeof pcm, NULL) < 0) {
            usleep(20000);
            memset(pcm, 0, sizeof pcm);
        }
        if (atomic_load(&muted) || atomic_load(&deaf)) memset(pcm, 0, sizeof pcm);
        else voice_clean(voice, pcm);
        down3(pcm, out);
        talk(&me, out, PART);
        /* the pipe takes whole 20 ms parts or, when nobody reads, nothing */
        ssize_t w = write(4, out, sizeof out);
        if (w < 0 && errno != EAGAIN && errno != EINTR) break;
    }
    if (mic) pa_simple_free(mic);
    return NULL;
}

/* fd 3 → the ring */
static void *in_thread(void *arg) {
    (void)arg;
    int16_t pcm[PART];
    size_t have = 0;
    for (;;) {
        ssize_t n = read(3, (char *)pcm + have, sizeof pcm - have);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        have += (size_t)n;
        size_t k = have / 2;
        pthread_mutex_lock(&ring_mu);
        for (size_t i = 0; i < k; i++) ring[(ring_at + ring_n + i) % RATE] = pcm[i];
        ring_n += k;
        if (ring_n > TOO_MUCH) { /* late for good: on with the newest */
            ring_at = (ring_at + ring_n - START) % RATE;
            ring_n = START;
        }
        pthread_mutex_unlock(&ring_mu);
        if (have & 1) ((char *)pcm)[0] = ((char *)pcm)[have - 1];
        have &= 1;
    }
    return NULL;
}

/* the ring → the speakers (the sound card sets the pace) */
static void *out_thread(void *arg) {
    (void)arg;
    int gen = atomic_load(&dev_gen);
    pa_simple *out = pulse(PA_STREAM_PLAYBACK);
    int16_t pcm[PART];
    bool going = false;
    Talk them = {.who = "them"};
    while (!atomic_load(&quit)) {
        memset(pcm, 0, sizeof pcm);
        pthread_mutex_lock(&ring_mu);
        if (!going && ring_n >= START) going = true;
        if (going && ring_n < PART) going = false; /* ran dry: gather again */
        if (going) {
            for (int i = 0; i < PART; i++) pcm[i] = ring[(ring_at + (size_t)i) % RATE];
            ring_at = (ring_at + PART) % RATE;
            ring_n -= PART;
        }
        pthread_mutex_unlock(&ring_mu);
        talk(&them, pcm, PART);
        if (atomic_load(&deaf)) memset(pcm, 0, sizeof pcm);
        if (gen != atomic_load(&dev_gen)) {
            gen = atomic_load(&dev_gen);
            if (out) pa_simple_free(out);
            out = pulse(PA_STREAM_PLAYBACK);
        }
        if (!out || pa_simple_write(out, pcm, sizeof pcm, NULL) < 0) usleep(20000);
    }
    if (out) pa_simple_free(out);
    return NULL;
}

static void command(yyjson_val *v) {
    yyjson_val *m = yyjson_obj_get(v, "mute"), *df = yyjson_obj_get(v, "deaf");
    if (yyjson_is_bool(m)) atomic_store(&muted, yyjson_get_bool(m));
    if (yyjson_is_bool(df)) atomic_store(&deaf, yyjson_get_bool(df));
    const char *how = yyjson_get_str(yyjson_obj_get(v, "voice"));
    if (how) voice_mode(voice, voice_mode_named(how));
    if (yyjson_get_bool(yyjson_obj_get(v, "voice_learn"))) voice_learn(voice);
    const char *in = yyjson_get_str(yyjson_obj_get(v, "input")), *out = yyjson_get_str(yyjson_obj_get(v, "output"));
    pthread_mutex_lock(&dev_mu);
    bool changed = (in && strcmp(in, in_dev)) || (out && strcmp(out, out_dev));
    if (in) snprintf(in_dev, sizeof in_dev, "%s", in);
    if (out) snprintf(out_dev, sizeof out_dev, "%s", out);
    pthread_mutex_unlock(&dev_mu);
    if (changed) atomic_fetch_add(&dev_gen, 1);
    if (yyjson_get_bool(yyjson_obj_get(v, "stop"))) atomic_store(&quit, true);
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    fcntl(4, F_SETFL, fcntl(4, F_GETFL) | O_NONBLOCK);
    taps_make();
    char *line = NULL;
    size_t cap = 0;
    bool started = false;
    pthread_t t_mic, t_in, t_out;
    while (!atomic_load(&quit) && getline(&line, &cap, stdin) > 0) {
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *v = yyjson_doc_get_root(d);
        if (!started) {
            const char *sample = yyjson_get_str(yyjson_obj_get(v, "voice_sample"));
            voice = voice_new(sample ? sample : "", say_voice);
        }
        command(v);
        yyjson_doc_free(d);
        if (started || atomic_load(&quit)) continue;
        started = true;
        if (pthread_create(&t_mic, NULL, mic_thread, NULL) || pthread_create(&t_in, NULL, in_thread, NULL) ||
            pthread_create(&t_out, NULL, out_thread, NULL)) {
            say("error", "could not start the sound", -1);
            return 1;
        }
    }
    /* no waiting for a sound server that hangs: the call is over */
    atomic_store(&quit, true);
    fflush(stdout);
    _exit(0);
}
