/* See voice.h. The model works at 16 kHz; what is above it comes from RNNoise
 * and is let through as much as the model lets the rest through, so the voice
 * keeps its full sound. */
#define _GNU_SOURCE
#include "voice.h"
#include <dlfcn.h>
#include <math.h>
#include <onnxruntime_c_api.h>
#include <pthread.h>
#include <rnnoise.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum {
    RN = 480,              /* RNNoise's 10 ms */
    LOW = VOICE_BLOCK / 3, /* a block at 16 kHz */
    NFFT = 512, HOP = 128, /* the model's frames */
    SAMPLE = 48000,        /* 3 s at 16 kHz */
    TAPS = 96,             /* the 48 <-> 16 kHz filter: 95 used, 47 samples late */
    STATE = 6 * 32 * 256,
    /* the model's way is behind the microphone by both filters (94), the
     * frames (384) and what a block lacks of whole frames (128), at 48 kHz: */
    MODEL_LATE = (TAPS - 2) + 3 * (NFFT - HOP) + 3 * HOP,
    RN_LATE = 2 * RN,
};

typedef struct {
    OrtSession *chunk;
    OrtMemoryInfo *mem;
    OrtValue *voice[3]; /* what the model made of the sample */
    float h[STATE], c[STATE];
    float in[NFFT + LOW + HOP]; /* not yet in a frame */
    int n_in;
    float ola[NFFT + LOW + HOP];
    float out[LOW + 2 * HOP];
    int n_out;
} Model;

struct Voice {
    char sample[512];
    void (*told)(const char *);
    atomic_int mode;
    atomic_bool learn, loading, again, quit;
    _Atomic(Model *) ready; /* made by the loader, taken by voice_clean */
    pthread_t loader;
    bool loader_up;
    pthread_mutex_t mu; /* the loader's start and end */
    /* voice_clean's own */
    DenoiseState *rn;
    Model *m;
    float down[TAPS], low_down[TAPS], up[TAPS / 3 + LOW], low_up[TAPS / 3 + LOW];
    float high[MODEL_LATE + VOICE_BLOCK];  /* the part above the model, waiting for it */
    float high_low[MODEL_LATE + VOICE_BLOCK];
    float ref[MODEL_LATE / 3 + LOW + 1];   /* RNNoise's lower part, for how much is let through */
    float gain;
    float *learnt;
    int n_learnt;
    double load;  /* how much of the time there is the model takes */
    double rest;  /* too slow: noise removal alone until then */
    bool slow;    /* and that was told */
};

static const OrtApi *ort;
static OrtEnv *env;
static pthread_mutex_t ort_mu = PTHREAD_MUTEX_INITIALIZER;
static float fir[TAPS];

static void beside(char *out, size_t n, const char *file) {
    char exe[400];
    ssize_t k = readlink("/proc/self/exe", exe, sizeof exe - 1);
    exe[k > 0 ? k : 0] = 0;
    char *s = strrchr(exe, '/');
    if (s) *s = 0;
    const char *dir = getenv("UC_VOXLOCK");
    if (dir) snprintf(out, n, "%s/%s", dir, file);
    else snprintf(out, n, "%s/voxlock/%s", exe, file);
}

static bool fine(OrtStatus *s) {
    if (!s) return true;
    fprintf(stderr, "voice: %s\n", ort->GetErrorMessage(s));
    ort->ReleaseStatus(s);
    return false;
}

static bool runtime(void) {
    pthread_mutex_lock(&ort_mu);
    if (!ort) {
        char p[600];
        beside(p, sizeof p, "libonnxruntime.so");
        void *lib = dlopen(p, RTLD_NOW | RTLD_LOCAL);
        const OrtApiBase *(*base)(void) = NULL;
        if (lib) *(void **)&base = dlsym(lib, "OrtGetApiBase");
        else fprintf(stderr, "voice: %s\n", dlerror());
        /* (every function used here is there since long before 16, and a
         * distribution's runtime may be older than the headers) */
        const OrtApi *a = base ? base()->GetApi(16) : NULL;
        if (a) {
            ort = a;
            if (!fine(ort->CreateEnv(ORT_LOGGING_LEVEL_ERROR, "chat", &env))) ort = NULL;
        }
    }
    bool ok = ort != NULL;
    pthread_mutex_unlock(&ort_mu);
    return ok;
}

static OrtSession *session(const char *file, int threads) {
    char p[600];
    beside(p, sizeof p, file);
    OrtSessionOptions *o = NULL;
    OrtSession *s = NULL;
    if (!fine(ort->CreateSessionOptions(&o))) return NULL;
    bool ok = fine(ort->SetIntraOpNumThreads(o, threads)) && fine(ort->DisableCpuMemArena(o)) && fine(ort->CreateSession(env, p, o, &s));
    ort->ReleaseSessionOptions(o);
    return ok ? s : NULL;
}

static OrtValue *tensor(OrtMemoryInfo *mem, float *p, size_t n, const int64_t *shape, size_t dims) {
    OrtValue *v = NULL;
    return fine(ort->CreateTensorWithDataAsOrtValue(mem, p, n * sizeof *p, shape, dims, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &v)) ? v : NULL;
}

static void model_free(Model *m) {
    if (!m) return;
    for (int i = 0; i < 3; i++)
        if (m->voice[i]) ort->ReleaseValue(m->voice[i]);
    if (m->chunk) ort->ReleaseSession(m->chunk);
    if (m->mem) ort->ReleaseMemoryInfo(m->mem);
    free(m);
}

/* k new samples at 16 kHz in (<= LOW); whole frames go through the model and
 * what is done is added to m->out */
static bool model_run(Model *m, const float *x, int k) {
    memcpy(m->in + m->n_in, x, (size_t)k * sizeof *x);
    m->n_in += k;
    if (m->n_in < NFFT) return true;
    int f = 1 + (m->n_in - NFFT) / HOP, used = (f - 1) * HOP + NFFT;
    static const char *const in[] = {"wav", "enroll_n", "k", "v", "h", "c"}, *const out[] = {"frames", "h_out", "c_out"};
    OrtValue *iv[6] = {tensor(m->mem, m->in, (size_t)used, (int64_t[]){1, used}, 2), m->voice[0], m->voice[1], m->voice[2],
                       tensor(m->mem, m->h, STATE, (int64_t[]){6, 32, 256}, 3), tensor(m->mem, m->c, STATE, (int64_t[]){6, 32, 256}, 3)};
    OrtValue *ov[3] = {NULL, NULL, NULL};
    float *fr = NULL, *h = NULL, *c = NULL;
    bool ok = iv[0] && iv[4] && iv[5] && fine(ort->Run(m->chunk, NULL, in, (const OrtValue *const *)iv, 6, out, 3, ov)) &&
              fine(ort->GetTensorMutableData(ov[0], (void **)&fr)) && fine(ort->GetTensorMutableData(ov[1], (void **)&h)) &&
              fine(ort->GetTensorMutableData(ov[2], (void **)&c));
    if (ok) {
        memcpy(m->h, h, sizeof m->h);
        memcpy(m->c, c, sizeof m->c);
        for (int j = 0; j < f; j++)
            for (int i = 0; i < NFFT; i++) m->ola[j * HOP + i] += fr[j * NFFT + i];
        int done = f * HOP;
        /* the windows add up to 1.5; the model answers at -2 times the level */
        if (m->n_out + done > (int)(sizeof m->out / sizeof *m->out)) m->n_out = 0;
        for (int i = 0; i < done; i++) m->out[m->n_out++] = m->ola[i] * (-0.5f / 1.5f);
        memmove(m->ola, m->ola + done, sizeof m->ola - (size_t)done * sizeof(float));
        memset(m->ola + sizeof m->ola / sizeof(float) - done, 0, (size_t)done * sizeof(float));
        memmove(m->in, m->in + done, (size_t)(m->n_in - done) * sizeof(float));
        m->n_in -= done;
    }
    for (int i = 0; i < 6; i++)
        if (iv[i] && (i == 0 || i > 3)) ort->ReleaseValue(iv[i]);
    for (int i = 0; i < 3; i++)
        if (ov[i]) ort->ReleaseValue(ov[i]);
    return ok;
}

static void model_start(Model *m) {
    memset(m->in, 0, sizeof m->in);
    memset(m->ola, 0, sizeof m->ola);
    memset(m->out, 0, sizeof m->out);
    m->n_in = NFFT - HOP;
    m->n_out = HOP; /* so that every block has enough to give */
}

static Model *model_new(float *sample) {
    Model *m = calloc(1, sizeof *m);
    OrtSession *en = NULL;
    OrtValue *s = NULL;
    static const char *const in[] = {"enroll"}, *const out[] = {"enroll_n", "k", "v"};
    bool ok = fine(ort->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &m->mem)) && (m->chunk = session("chunk_int8.onnx", 1)) &&
              (en = session("enroll.onnx", 1)) && (s = tensor(m->mem, sample, SAMPLE, (int64_t[]){1, SAMPLE}, 2)) &&
              fine(ort->Run(en, NULL, in, (const OrtValue *const *)&s, 1, out, 3, m->voice));
    if (s) ort->ReleaseValue(s);
    if (en) ort->ReleaseSession(en);
    /* the sample first: begun in the middle of speech, the model may take us
     * for the background and keep us silent */
    model_start(m);
    for (int at = 0; ok && at + LOW <= SAMPLE; at += LOW) ok = model_run(m, sample + at, LOW), m->n_out = 0;
    if (ok) {
        model_start(m);
        return m;
    }
    model_free(m);
    return NULL;
}

static void load_once(Voice *v) {
    float *x = malloc(SAMPLE * sizeof *x);
    FILE *f = fopen(v->sample, "rb");
    bool have = f && fread(x, sizeof *x, SAMPLE, f) == SAMPLE;
    if (f) fclose(f);
    if (!have) {
        v->told("no sample");
    } else {
        v->told("loading");
        Model *m = runtime() ? model_new(x) : NULL;
        if (m) model_free(atomic_exchange(&v->ready, m));
        else v->told("the voice filter is not installed");
    }
    free(x);
}

static void *load(void *arg) {
    Voice *v = arg;
    for (;;) {
        load_once(v);
        pthread_mutex_lock(&v->mu);
        bool more = atomic_exchange(&v->again, false) && !atomic_load(&v->quit);
        if (!more) atomic_store(&v->loading, false);
        pthread_mutex_unlock(&v->mu);
        if (!more) return NULL;
    }
}

static void start_loading(Voice *v) {
    pthread_mutex_lock(&v->mu);
    if (atomic_load(&v->loading)) {
        atomic_store(&v->again, true); /* a new sample came meanwhile */
    } else if (!atomic_load(&v->quit)) {
        if (v->loader_up) pthread_join(v->loader, NULL);
        atomic_store(&v->loading, true);
        v->loader_up = !pthread_create(&v->loader, NULL, load, v);
        if (!v->loader_up) atomic_store(&v->loading, false);
    }
    pthread_mutex_unlock(&v->mu);
}

Voice *voice_new(const char *sample, void (*told)(const char *)) {
    Voice *v = calloc(1, sizeof *v);
    snprintf(v->sample, sizeof v->sample, "%s", sample);
    v->told = told;
    pthread_mutex_init(&v->mu, NULL);
    v->rn = rnnoise_create(NULL);
    atomic_store(&v->mode, VOICE_NOISE);
    double sum = 0;
    for (int i = 0; i < TAPS - 1; i++) { /* 95 taps, 7.2 kHz, Blackman */
        double t = i - (TAPS - 2) / 2.0, w = 0.42 - 0.5 * cos(2 * M_PI * i / (TAPS - 2)) + 0.08 * cos(4 * M_PI * i / (TAPS - 2));
        fir[i] = (float)(w * (t == 0 ? 0.3 : sin(M_PI * 0.3 * t) / (M_PI * t)));
        sum += fir[i];
    }
    for (int i = 0; i < TAPS; i++) fir[i] /= (float)sum;
    return v;
}

void voice_free(Voice *v) {
    if (!v) return;
    pthread_mutex_lock(&v->mu);
    atomic_store(&v->quit, true);
    pthread_mutex_unlock(&v->mu);
    if (v->loader_up) pthread_join(v->loader, NULL);
    model_free(v->m);
    model_free(atomic_load(&v->ready));
    if (v->rn) rnnoise_destroy(v->rn);
    free(v->learnt);
    free(v);
}

void voice_mode(Voice *v, int mode) {
    int was = atomic_exchange(&v->mode, mode);
    if (mode == VOICE_MINE && was != VOICE_MINE) start_loading(v);
}

int voice_mode_named(const char *name) { return !name ? VOICE_NOISE : !strcmp(name, "off") ? VOICE_OFF : !strcmp(name, "mine") ? VOICE_MINE : VOICE_NOISE; }

void voice_learn(Voice *v) {
    atomic_store(&v->learn, true);
    v->told("learning");
}

/* 48 -> 16 kHz; past: the last TAPS samples */
static void go_down(float *past, const float *x, float *y) {
    float b[TAPS + VOICE_BLOCK];
    memcpy(b, past, TAPS * sizeof *b);
    memcpy(b + TAPS, x, VOICE_BLOCK * sizeof *b);
    for (int i = 0; i < LOW; i++) {
        const float *e = b + TAPS + 3 * i;
        float s = 0;
        for (int k = 0; k < TAPS - 1; k++) s += fir[k] * e[-k];
        y[i] = s;
    }
    memcpy(past, b + VOICE_BLOCK, TAPS * sizeof *b);
}

/* 16 -> 48 kHz; past: room for a block behind the last TAPS / 3 samples */
static void go_up(float *past, const float *x, float *y) {
    memcpy(past + TAPS / 3, x, LOW * sizeof *x);
    for (int i = 0; i < VOICE_BLOCK; i++) {
        const float *e = past + TAPS / 3 + i / 3;
        float s = 0;
        for (int k = i % 3, j = 0; k < TAPS - 1; k += 3, j++) s += fir[k] * e[-j];
        y[i] = 3 * s;
    }
    memmove(past, past + LOW, TAPS / 3 * sizeof *x);
}

static float power(const float *x, int n) {
    float s = 1e-9f;
    for (int i = 0; i < n; i++) s += x[i] * x[i];
    return s;
}

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + (double)t.tv_nsec / 1e9;
}

/* keeps speech for a new sample; heard: how sure RNNoise is that it is speech */
static void learn(Voice *v, const float *low, float heard) {
    if (!v->learnt) v->learnt = malloc(SAMPLE * sizeof *v->learnt), v->n_learnt = 0;
    if (heard < 0.7f || !v->learnt) return;
    memcpy(v->learnt + v->n_learnt, low, LOW * sizeof *low);
    v->n_learnt += LOW;
    if (v->n_learnt + LOW <= SAMPLE) return;
    memset(v->learnt + v->n_learnt, 0, (size_t)(SAMPLE - v->n_learnt) * sizeof(float));
    char tmp[600];
    snprintf(tmp, sizeof tmp, "%s.new", v->sample);
    mode_t was = umask(0077);
    FILE *f = fopen(tmp, "wb");
    umask(was);
    bool ok = f && fwrite(v->learnt, sizeof(float), SAMPLE, f) == SAMPLE;
    if (f) ok = !fclose(f) && ok;
    ok = ok && !rename(tmp, v->sample);
    free(v->learnt);
    v->learnt = NULL;
    atomic_store(&v->learn, false);
    v->told(ok ? "learned" : "could not save the voice sample");
    if (ok && atomic_load(&v->mode) == VOICE_MINE) start_loading(v);
}

void voice_clean(Voice *v, int16_t *pcm) {
    int mode = atomic_load(&v->mode);
    bool learning = atomic_load(&v->learn);
    Model *fresh = atomic_exchange(&v->ready, NULL);
    if (fresh) {
        model_free(v->m);
        v->m = fresh;
        v->load = v->rest = 0;
        v->slow = false;
        v->gain = 1;
        if (mode == VOICE_MINE) v->told("on");
    }
    if (mode != VOICE_MINE && v->m) { /* its memory is only held while in use */
        model_free(v->m);
        v->m = NULL;
    }
    if ((mode == VOICE_OFF && !learning) || !v->rn) return;

    float x[VOICE_BLOCK], r[VOICE_BLOCK], low[LOW];
    for (int i = 0; i < VOICE_BLOCK; i++) x[i] = pcm[i];
    float a = rnnoise_process_frame(v->rn, r, x), b = rnnoise_process_frame(v->rn, r + RN, x + RN);
    for (int i = 0; i < VOICE_BLOCK; i++) x[i] /= 32768;
    go_down(v->down, x, low);
    if (learning) learn(v, low, a < b ? a : b);
    if (mode == VOICE_OFF) return;

    double t = now();
    if (mode == VOICE_MINE && v->m && t >= v->rest) {
        Model *m = v->m;
        bool ok = model_run(m, low, LOW);
        v->load += ((now() - t) / 0.020 - v->load) / 100; /* over 2 s */
        if (!ok) {
            atomic_store(&v->mode, VOICE_NOISE);
            v->told("the voice filter failed");
        } else if (v->load > 1) { /* we would fall behind: again in 5 s */
            v->load = 0;
            v->rest = t + 5;
            model_start(m);
            if (!v->slow) v->told("slow");
            v->slow = true;
            for (int i = 0; i < VOICE_BLOCK; i++) pcm[i] = (int16_t)(r[i] > 32767 ? 32767 : r[i] < -32768 ? -32768 : r[i]);
            return;
        } else if (v->slow && t > v->rest + 5) {
            v->slow = false;
            v->told("on");
        }
        float mine[LOW], rlow[LOW], rup[VOICE_BLOCK], up[VOICE_BLOCK];
        memcpy(mine, m->out, sizeof mine);
        m->n_out -= LOW;
        memmove(m->out, m->out + LOW, (size_t)(m->n_out > 0 ? m->n_out : 0) * sizeof(float));
        if (m->n_out < 0) m->n_out = 0;
        go_up(v->up, mine, up);
        /* above the model: RNNoise's sound less its own lower part */
        for (int i = 0; i < VOICE_BLOCK; i++) r[i] /= 32768;
        go_down(v->low_down, r, rlow);
        go_up(v->low_up, rlow, rup);
        /* rup is TAPS - 2 behind r, the model MODEL_LATE behind the microphone,
         * r RN_LATE: both parts wait in the line until the model is there */
        enum { LINE = MODEL_LATE - RN_LATE - (TAPS - 2), KEEP = LINE + TAPS - 2 };
        memmove(v->high, v->high + VOICE_BLOCK, KEEP * sizeof(float));
        memcpy(v->high + KEEP, r, sizeof r);
        memmove(v->high_low, v->high_low + VOICE_BLOCK, LINE * sizeof(float));
        memcpy(v->high_low + LINE, rup, sizeof rup);
        enum { WAIT = (MODEL_LATE - (TAPS - 2) - RN_LATE) / 3 };
        memmove(v->ref, v->ref + LOW, WAIT * sizeof(float));
        memcpy(v->ref + WAIT, rlow, sizeof rlow);
        for (int q = 0; q < 4; q++) { /* 5 ms at a time */
            int n = LOW / 4, w = VOICE_BLOCK / 4;
            float g = sqrtf(power(mine + q * n, n) / power(v->ref + q * n, n));
            g = g > 1 ? 1 : g < 0.05f ? 0 : g;
            float from = v->gain;
            for (int i = 0; i < w; i++) {
                int j = q * w + i;
                float y = (up[j] + (v->high[j] - v->high_low[j]) * (from + (g - from) * (float)i / (float)w)) * 32768;
                pcm[j] = (int16_t)(y > 32767 ? 32767 : y < -32768 ? -32768 : y);
            }
            v->gain = g;
        }
        return;
    }
    for (int i = 0; i < VOICE_BLOCK; i++) pcm[i] = (int16_t)(r[i] > 32767 ? 32767 : r[i] < -32768 ? -32768 : r[i]);
}
