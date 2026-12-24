/* uc-dcvoice: one Discord voice connection, for uc-discord.
 *
 * Voice gateway v8 + UDP (aead_aes256_gcm_rtpsize or
 * aead_xchacha20_poly1305_rtpsize) + DAVE end-to-end encryption (libdave) +
 * Opus; sound through PulseAudio / PipeWire.
 *
 * stdin, JSON lines: first {"endpoint","token","session","server","user",
 * "channel","input"?,"output"?,"voice"? (off, noise or mine),
 * "voice_sample"? (a file)}, then {"voice"}, {"voice_learn":true}, {"mute":bool}, {"deaf":bool} (hear
 * nothing, send nothing), {"input":dev,"output":dev} (PulseAudio device
 * names; "" = the default), {"stop":true}. Stops when stdin closes.
 * stdout: {"state":"connecting|connected|ended|failed","reason"?},
 * {"e2ee":bool}, {"code":"30 digits"} (the call's privacy code: the same on
 * every side means nobody is in between), {"speaking":user id,"on":bool},
 * {"error":text}. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <curl/curl.h>
#include <dave/dave.h>
#include "../common/voice.h"
#include "dcvideo.h"
#include "jitter.h"
#include "rtp.h"
#include <netdb.h>
#include <math.h>
#include <openssl/evp.h>
#include <opus/opus.h>
#include <poll.h>
#include <pthread.h>
#include <pulse/error.h>
#include <pulse/simple.h>
#include <sodium.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <signal.h>
#include <fcntl.h>
#include <time.h>
#include <unistd.h>
#include <yyjson.h>

#define RATE 48000
#define CH 2
#define FRAME 960 /* 20 ms */
#define MAXUSERS 32
_Static_assert(RATE == JIT_RATE && CH == JIT_CH && FRAME == JIT_FRAME, "one format");

static char endpoint[256], vtoken[256], vsession[128], server[32], me[32], channel[32];
/* watching someone's screen: no microphone, and the group is the stream's */
static bool listen_only;
static char dave_group[32];
static char video_dir[512];
/* every packet we send counts on: the nonce of the transport encryption */
static atomic_uint tx_ctr;
static atomic_bool quit, muted, deaf, media_on;
/* the sound devices ("" = default); a change bumps dev_gen and the sound
 * threads reopen their streams */
static pthread_mutex_t dev_mu = PTHREAD_MUTEX_INITIALIZER;
static char in_dev[256], out_dev[256];
static atomic_int dev_gen;
/* cleans our microphone */
static Voice *voice;
/* when we last heard ourselves (for "speaking") */
static atomic_long my_loud;
/* for the log: packets sent, received, decrypted end to end */
static atomic_long n_sent, n_recv, n_ok, n_nokey, n_vok, n_vbad, n_vsent;
static pthread_mutex_t out_mu = PTHREAD_MUTEX_INITIALIZER;

static void say(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    pthread_mutex_lock(&out_mu);
    vprintf(fmt, ap);
    putchar('\n');
    fflush(stdout);
    pthread_mutex_unlock(&out_mu);
    va_end(ap);
}

static void say_state(const char *state, const char *reason) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "state", state);
    if (reason) yyjson_mut_obj_add_str(d, o, "reason", reason);
    char *s = yyjson_mut_write(d, 0, NULL);
    say("%s", s);
    free(s);
    yyjson_mut_doc_free(d);
}

static void say_error(const char *what) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "error", what);
    char *s = yyjson_mut_write(d, 0, NULL);
    say("%s", s);
    free(s);
    yyjson_mut_doc_free(d);
}

/* what became of cleaning the microphone, see voice.h */
static void say_voice(const char *what) {
    say("{\"voice\":\"%s\"}", what);
}

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000L + t.tv_nsec / 1000000;
}

static double now_exact(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec * 1000 + (double)t.tv_nsec / 1e6;
}

static const char *str(yyjson_val *o, const char *k) { return yyjson_get_str(yyjson_obj_get(o, k)); }

/* ---- people in the call ---- */

typedef struct {
    char id[32];
    uint32_t ssrc;
    uint32_t vssrc[4]; /* their video streams (camera, screen) */
    DAVEDecryptorHandle dec;
    Jitter *sound; /* what came and is not played yet */
    long loud_at; /* last time they were audible */
    bool shown;   /* "speaking" as last reported */
} peer;

static peer peers[MAXUSERS];
static int npeers;
/* peers, the encryptor and the DAVE session: one lock */
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static DAVESessionHandle dave;
static DAVEEncryptorHandle enc;
static int dave_version;
static struct { int id, version, used; } pending[16];

static peer *peer_by_id(const char *id, bool make) {
    for (int i = 0; i < npeers; i++)
        if (!strcmp(peers[i].id, id)) return &peers[i];
    if (!make || npeers == MAXUSERS || !strcmp(id, me)) return NULL;
    peer *p = &peers[npeers++];
    memset(p, 0, sizeof *p);
    snprintf(p->id, sizeof p->id, "%s", id);
    p->dec = daveDecryptorCreate();
    if (dave_version == 0) daveDecryptorTransitionToPassthroughMode(p->dec, true);
    p->sound = jitter_new();
    if (dave) daveSessionAddRecognizedUser(dave, id);
    return p;
}

static peer *peer_by_ssrc(uint32_t ssrc) {
    for (int i = 0; i < npeers; i++)
        if (peers[i].ssrc == ssrc) return &peers[i];
    return NULL;
}

static peer *peer_by_video(uint32_t ssrc) {
    for (int i = 0; i < npeers; i++)
        for (int k = 0; k < 4; k++)
            if (ssrc && peers[i].vssrc[k] == ssrc) return &peers[i];
    return NULL;
}

/* the video codecs Discord may send, by RTP payload type */
static int video_codec_of(int pt) {
    switch (pt) {
    case 101: return VID_H264;
    case 103: return VID_H265;
    case 105: return VID_VP8;
    case 107: return VID_VP9;
    case 109: return VID_AV1;
    default: return 0;
    }
}

static void peer_drop(const char *id) {
    for (int i = 0; i < npeers; i++)
        if (!strcmp(peers[i].id, id)) {
            daveDecryptorDestroy(peers[i].dec);
            jitter_free(peers[i].sound);
            if (dave) daveSessionRemoveRecognizedUser(dave, id);
            peers[i] = peers[--npeers];
            return;
        }
}

/* ---- the voice websocket ---- */

static CURL *ws;
static pthread_mutex_t ws_mu = PTHREAD_MUTEX_INITIALIZER;
static long long seq_ack = -1;

static int ws_send(const void *p, size_t n, unsigned flags) {
    size_t sent, off = 0;
    pthread_mutex_lock(&ws_mu);
    if (!ws) {
        pthread_mutex_unlock(&ws_mu);
        return -1;
    }
    while (off < n) {
        CURLcode rc = curl_ws_send(ws, (const char *)p + off, n - off, &sent, 0, flags);
        if (rc == CURLE_AGAIN) { usleep(5000); continue; }
        if (rc != CURLE_OK) { pthread_mutex_unlock(&ws_mu); return -1; }
        off += sent;
    }
    pthread_mutex_unlock(&ws_mu);
    return 0;
}

static void ws_json(const char *fmt, ...) {
    char s[2048];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(s, sizeof s, fmt, ap);
    va_end(ap);
    ws_send(s, strlen(s), CURLWS_TEXT);
}

static void ws_bin(uint8_t op, const uint8_t *p, size_t n) {
    uint8_t *b = malloc(n + 1);
    b[0] = op;
    memcpy(b + 1, p, n);
    ws_send(b, n + 1, CURLWS_BINARY);
    free(b);
}

/* ---- DAVE ---- */

static void on_mls_failure(const char *source, const char *reason, void *u) {
    (void)u;
    fprintf(stderr, "dave: %s: %s\n", source, reason);
}

static void dave_log(DAVELoggingSeverity sev, const char *file, int line, const char *msg) {
    if (sev >= DAVE_LOGGING_SEVERITY_WARNING) fprintf(stderr, "dave %s:%d: %s\n", file, line, msg);
}

/* a (new) group for this protocol version; hand Discord our key package */
static void dave_init(int version) {
    dave_version = version;
    if (version == 0) return;
    daveSessionInit(dave, (uint16_t)version, strtoull(*dave_group ? dave_group : channel, NULL, 10), me);
    for (int i = 0; i < npeers; i++) daveSessionAddRecognizedUser(dave, peers[i].id);
    uint8_t *kp = NULL;
    size_t n = 0;
    daveSessionGetMarshalledKeyPackage(dave, &kp, &n);
    if (kp) {
        ws_bin(26, kp, n);
        daveFree(kp);
    }
}

/* Every side shows these 30 digits; the same digits mean the same keys. */
static void say_code(void) {
    uint8_t *a = NULL;
    size_t n = 0;
    daveSessionGetLastEpochAuthenticator(dave, &a, &n);
    if (!a) return;
    if (n >= 30) {
        char code[40] = "";
        for (int i = 0; i < 30; i += 5) {
            uint64_t v = 0;
            for (int j = 0; j < 5; j++) v = v << 8 | a[i + j];
            snprintf(code + strlen(code), sizeof code - strlen(code), "%05llu", (unsigned long long)(v % 100000));
        }
        say("{\"code\":\"%s\"}", code);
    }
    daveFree(a);
}

/* the new keys: everyone else's at once (decryptors keep the old ones for a
 * moment), ours when the change is carried out */
static void use_peer_keys(void) {
    for (int i = 0; i < npeers; i++) {
        DAVEKeyRatchetHandle r = daveSessionGetKeyRatchet(dave, peers[i].id);
        if (r) {
            daveDecryptorTransitionToKeyRatchet(peers[i].dec, r);
            daveKeyRatchetDestroy(r);
        }
    }
}

static void use_my_key(void) {
    DAVEKeyRatchetHandle r = daveSessionGetKeyRatchet(dave, me);
    if (r) {
        daveEncryptorSetKeyRatchet(enc, r);
        daveKeyRatchetDestroy(r);
    }
    daveEncryptorSetPassthroughMode(enc, false);
}

static void execute(int version) {
    fprintf(stderr, "voice: dave now version %d\n", version);
    if (version == 0) {
        daveEncryptorSetPassthroughMode(enc, true);
        for (int i = 0; i < npeers; i++) daveDecryptorTransitionToPassthroughMode(peers[i].dec, true);
        dave_version = 0;
        say("{\"e2ee\":false}");
    } else {
        use_my_key();
        /* from here on what is not encrypted is not played (what is on its way
         * still is, for 10 s) */
        for (int i = 0; i < npeers; i++) daveDecryptorTransitionToPassthroughMode(peers[i].dec, false);
        say("{\"e2ee\":true}");
        say_code();
    }
}

static void remember(int id, int version) {
    for (int i = 0; i < 16; i++)
        if (!pending[i].used || pending[i].id == id) {
            pending[i].id = id;
            pending[i].version = version;
            pending[i].used = 1;
            return;
        }
}

static int recall(int id) {
    for (int i = 0; i < 16; i++)
        if (pending[i].used && pending[i].id == id) {
            pending[i].used = 0;
            return pending[i].version;
        }
    return dave_version;
}

/* a commit or welcome taken in (or not) */
static void group_changed(bool ok, int tid) {
    fprintf(stderr, "voice: dave group %s (transition %d)\n", ok ? "joined/changed" : "REJECTED", tid);
    if (!ok) {
        ws_json("{\"op\":31,\"d\":{\"transition_id\":%d}}", tid);
        dave_init(dave_version);
        return;
    }
    use_peer_keys();
    if (tid == 0) {
        execute(dave_version);
    } else {
        remember(tid, dave_version);
        ws_json("{\"op\":23,\"d\":{\"transition_id\":%d}}", tid);
    }
}

static void on_binary(const uint8_t *b, size_t n) {
    if (n < 3) return;
    seq_ack = b[0] << 8 | b[1];
    uint8_t op = b[2];
    fprintf(stderr, "voice: dave op %d (%zu bytes)\n", op, n - 3);
    const uint8_t *p = b + 3;
    size_t len = n - 3;
    pthread_mutex_lock(&mu);
    if (op == 25) {
        daveSessionSetExternalSender(dave, p, len);
    } else if (op == 27) {
        uint8_t *cw = NULL;
        size_t cwn = 0;
        daveSessionProcessProposals(dave, p, len, &cw, &cwn);
        if (cw) {
            ws_bin(28, cw, cwn);
            daveFree(cw);
        }
    } else if (op == 29 && len >= 2) {
        int tid = p[0] << 8 | p[1];
        DAVECommitResultHandle r = daveSessionProcessCommit(dave, p + 2, len - 2);
        if (r && !daveCommitResultIsIgnored(r)) group_changed(!daveCommitResultIsFailed(r), tid);
        if (r) daveCommitResultDestroy(r);
    } else if (op == 30 && len >= 2) {
        int tid = p[0] << 8 | p[1];
        DAVEWelcomeResultHandle r = daveSessionProcessWelcome(dave, p + 2, len - 2);
        group_changed(r != NULL, tid);
        if (r) daveWelcomeResultDestroy(r);
    }
    pthread_mutex_unlock(&mu);
}

/* ---- UDP ---- */

static int udp = -1;
static struct sockaddr_storage peer_addr;
static socklen_t peer_len;
static uint32_t my_ssrc;
/* our video: the stream id Discord gave, the camera (or test picture) on */
static uint32_t my_vssrc, my_rtx;
static atomic_bool video_on;
static pthread_t t_video;
static bool video_thread_up;
static char video_source[16], camera_dev[256] = "/dev/video0";
static pid_t video_ffmpeg;
static uint8_t key[32];
static bool aes;
static pthread_t t_send, t_recv, t_play;

static int udp_open(const char *ip, int port) {
    char ps[16];
    snprintf(ps, sizeof ps, "%d", port);
    struct addrinfo hints = {.ai_socktype = SOCK_DGRAM}, *ai;
    if (getaddrinfo(ip, ps, &hints, &ai)) return -1;
    udp = socket(ai->ai_family, SOCK_DGRAM, 0);
    memcpy(&peer_addr, ai->ai_addr, ai->ai_addrlen);
    peer_len = ai->ai_addrlen;
    freeaddrinfo(ai);
    return udp < 0 ? -1 : 0;
}

/* our address as Discord sees it */
static int discover(char *ip, size_t cap, int *port) {
    uint8_t q[74] = {0, 1, 0, 70}, r[74];
    q[4] = my_ssrc >> 24, q[5] = my_ssrc >> 16, q[6] = my_ssrc >> 8, q[7] = my_ssrc;
    for (int tries = 0; tries < 5; tries++) {
        sendto(udp, q, sizeof q, 0, (struct sockaddr *)&peer_addr, peer_len);
        struct pollfd pf = {.fd = udp, .events = POLLIN};
        if (poll(&pf, 1, 1000) <= 0) continue;
        ssize_t n = recv(udp, r, sizeof r, 0);
        if (n < 74 || r[1] != 2) continue;
        r[71] = 0;
        snprintf(ip, cap, "%s", (char *)r + 8);
        *port = r[72] << 8 | r[73];
        return 0;
    }
    return -1;
}

/* AES-256-GCM through OpenSSL (libsodium's needs to be built with it);
 * out = ciphertext + 16-byte tag */
static bool gcm(bool enc_, uint8_t *out, size_t *outn, const uint8_t *hdr, size_t hn, const uint8_t *in, size_t n, const uint8_t *nonce) {
    EVP_CIPHER_CTX *x = EVP_CIPHER_CTX_new();
    int l = 0, l2 = 0;
    bool ok = x && EVP_CipherInit_ex(x, EVP_aes_256_gcm(), NULL, NULL, NULL, enc_) && EVP_CIPHER_CTX_ctrl(x, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) &&
              EVP_CipherInit_ex(x, NULL, NULL, key, nonce, enc_) && EVP_CipherUpdate(x, NULL, &l, hdr, (int)hn);
    if (ok && enc_) {
        ok = EVP_CipherUpdate(x, out, &l, in, (int)n) && EVP_CipherFinal_ex(x, out + l, &l2) &&
             EVP_CIPHER_CTX_ctrl(x, EVP_CTRL_GCM_GET_TAG, 16, out + l + l2);
        *outn = (size_t)(l + l2) + 16;
    } else if (ok) {
        ok = n >= 16 && EVP_CipherUpdate(x, out, &l, in, (int)(n - 16)) &&
             EVP_CIPHER_CTX_ctrl(x, EVP_CTRL_GCM_SET_TAG, 16, (void *)(in + n - 16)) && EVP_CipherFinal_ex(x, out + l, &l2) > 0;
        *outn = (size_t)(l + l2);
    }
    EVP_CIPHER_CTX_free(x);
    return ok;
}

static bool seal(uint8_t *out, size_t *outn, const uint8_t *hdr, size_t hn, const uint8_t *m, size_t mn, uint32_t ctr) {
    uint8_t nonce[24] = {ctr >> 24, ctr >> 16, ctr >> 8, ctr};
    if (aes) return gcm(true, out, outn, hdr, hn, m, mn, nonce);
    unsigned long long cl;
    int rc = crypto_aead_xchacha20poly1305_ietf_encrypt(out, &cl, m, mn, hdr, hn, NULL, nonce, key);
    *outn = cl;
    return rc == 0;
}

static bool unseal(uint8_t *out, size_t *outn, const uint8_t *hdr, size_t hn, const uint8_t *c, size_t cn, const uint8_t *ctr4) {
    uint8_t nonce[24] = {ctr4[0], ctr4[1], ctr4[2], ctr4[3]};
    if (aes) return gcm(false, out, outn, hdr, hn, c, cn, nonce);
    unsigned long long ml;
    int rc = crypto_aead_xchacha20poly1305_ietf_decrypt(out, &ml, NULL, c, cn, hdr, hn, nonce, key);
    *outn = ml;
    return rc == 0;
}

/* loud enough to count as talking (mean absolute sample) */
static bool loud(const int16_t *p, int n) {
    long sum = 0;
    for (int i = 0; i < n; i++) sum += p[i] < 0 ? -p[i] : p[i];
    return sum / (n ? n : 1) > 600;
}

/* RTCP PLI: "send me a whole picture" for video stream `ssrc` (at most
 * once a second each); RTCP's first 8 bytes stay clear, the rest is sealed */
static void ask_keyframe(uint32_t ssrc) {
    static uint32_t last_ssrc[8];
    static long last_at[8];
    long now = now_ms();
    int slot = (int)(ssrc % 8);
    if (last_ssrc[slot] == ssrc && now - last_at[slot] < 1000) return;
    last_ssrc[slot] = ssrc;
    last_at[slot] = now;
    uint8_t pkt[12] = {0x81, 206, 0, 2, my_ssrc >> 24, my_ssrc >> 16, my_ssrc >> 8, my_ssrc, ssrc >> 24, ssrc >> 16, ssrc >> 8, ssrc};
    uint8_t out[64];
    size_t cn;
    uint32_t ctr = atomic_fetch_add(&tx_ctr, 1);
    memcpy(out, pkt, 8);
    if (!seal(out + 8, &cn, pkt, 8, pkt + 8, 4, ctr)) return;
    uint8_t *c4 = out + 8 + cn;
    c4[0] = ctr >> 24, c4[1] = ctr >> 16, c4[2] = ctr >> 8, c4[3] = ctr;
    sendto(udp, out, 8 + cn + 4, 0, (struct sockaddr *)&peer_addr, peer_len);
}

static pa_simple *pulse(pa_stream_direction_t dir) {
    pa_sample_spec spec = {PA_SAMPLE_S16LE, RATE, CH};
    pa_buffer_attr a = {(uint32_t)-1, RATE * CH * 2 * 60 / 1000, (uint32_t)-1, (uint32_t)-1, RATE * CH * 2 * 20 / 1000};
    int err;
    char dev[256];
    pthread_mutex_lock(&dev_mu);
    snprintf(dev, sizeof dev, "%s", dir == PA_STREAM_PLAYBACK ? out_dev : in_dev);
    pthread_mutex_unlock(&dev_mu);
    pa_simple *s = pa_simple_new(NULL, "chat", dir, *dev ? dev : NULL, dir == PA_STREAM_PLAYBACK ? "call" : "call microphone", &spec, NULL, &a, &err);
    if (!s) {
        char m[200];
        snprintf(m, sizeof m, "sound: %s", pa_strerror(err));
        say_error(m);
    }
    return s;
}

/* microphone → voice.h → Opus → DAVE → RTP → Discord */
static void *sender(void *arg) {
    (void)arg;
    /* tests: a 440 Hz tone instead of the microphone */
    bool tone = getenv("UC_DCVOICE_TONE") != NULL;
    pa_simple *mic = tone ? NULL : pulse(PA_STREAM_RECORD);
    int gen = atomic_load(&dev_gen);
    double phase = 0;
    int err;
    OpusEncoder *oe = opus_encoder_create(RATE, CH, OPUS_APPLICATION_VOIP, &err);
    opus_encoder_ctl(oe, OPUS_SET_BITRATE(64000));
    opus_encoder_ctl(oe, OPUS_SET_INBAND_FEC(1));
    static int16_t pcm[FRAME * CH];
    uint8_t opus[1500], frame[2000], pkt[2100];
    uint16_t seqn = (uint16_t)randombytes_uniform(65536);
    uint32_t ts = randombytes_random(), ctr;
    int silence = 5;
    while (!atomic_load(&quit)) {
        if (!tone && gen != atomic_load(&dev_gen)) {
            gen = atomic_load(&dev_gen);
            if (mic) pa_simple_free(mic);
            mic = pulse(PA_STREAM_RECORD);
        }
        if (tone) {
            usleep(20000);
            for (int k = 0; k < FRAME; k++, phase += 2 * M_PI * 440 / RATE) pcm[2 * k] = pcm[2 * k + 1] = (int16_t)(8000 * sin(phase));
        } else if (!mic || pa_simple_read(mic, pcm, sizeof pcm, NULL) < 0) {
            usleep(20000);
            memset(pcm, 0, sizeof pcm);
        }
        ts += FRAME;
        int on = !atomic_load(&muted) && !atomic_load(&deaf) && (mic || tone);
        if (on && !tone) {
            int16_t mono[VOICE_BLOCK];
            _Static_assert(VOICE_BLOCK == FRAME, "20 ms");
            for (int k = 0; k < FRAME; k++) mono[k] = (int16_t)((pcm[2 * k] + pcm[2 * k + 1]) / 2);
            voice_clean(voice, mono);
            for (int k = 0; k < FRAME; k++) pcm[2 * k] = pcm[2 * k + 1] = mono[k];
        }
        if (on && loud(pcm, FRAME * CH)) atomic_store(&my_loud, now_ms());
        int n;
        if (on) {
            n = opus_encode(oe, pcm, FRAME, opus, sizeof opus);
            silence = 0;
        } else if (silence < 5) {
            /* five silent frames before going quiet, as Discord asks */
            opus[0] = 0xF8, opus[1] = 0xFF, opus[2] = 0xFE;
            n = 3;
            silence++;
        } else {
            continue;
        }
        if (n <= 0 || !atomic_load(&media_on)) continue;
        size_t fn = 0;
        pthread_mutex_lock(&mu);
        DAVEEncryptorResultCode rc = daveEncryptorEncrypt(enc, DAVE_MEDIA_TYPE_AUDIO, my_ssrc, opus, (size_t)n, frame, sizeof frame, &fn);
        pthread_mutex_unlock(&mu);
        if (rc != DAVE_ENCRYPTOR_RESULT_CODE_SUCCESS) {
            atomic_fetch_add(&n_nokey, 1);
            continue; /* no keys yet */
        }
        uint8_t *h = pkt;
        h[0] = 0x80, h[1] = 0x78;
        h[2] = seqn >> 8, h[3] = seqn;
        h[4] = ts >> 24, h[5] = ts >> 16, h[6] = ts >> 8, h[7] = ts;
        h[8] = my_ssrc >> 24, h[9] = my_ssrc >> 16, h[10] = my_ssrc >> 8, h[11] = my_ssrc;
        size_t cn;
        ctr = atomic_fetch_add(&tx_ctr, 1);
        if (!seal(pkt + 12, &cn, h, 12, frame, fn, ctr)) continue;
        uint8_t *c4 = pkt + 12 + cn;
        c4[0] = ctr >> 24, c4[1] = ctr >> 16, c4[2] = ctr >> 8, c4[3] = ctr;
        sendto(udp, pkt, 12 + cn + 4, 0, (struct sockaddr *)&peer_addr, peer_len);
        atomic_fetch_add(&n_sent, 1);
        seqn++;
    }
    if (mic) pa_simple_free(mic);
    opus_encoder_destroy(oe);
    return NULL;
}

/* Discord → RTP → DAVE → a speaker's jitter.h */
static void *receiver(void *arg) {
    (void)arg;
    static uint8_t b[4000], plain[4000], frame[4000];
    while (!atomic_load(&quit)) {
        struct pollfd pf = {.fd = udp, .events = POLLIN};
        if (poll(&pf, 1, 200) <= 0) continue;
        ssize_t n = recv(udp, b, sizeof b, 0);
        if (n < 16 || (b[0] >> 6) != 2) continue;
        if (b[1] >= 200 && b[1] <= 204) continue; /* RTCP */
        int pt = b[1] & 0x7f, vcodec = video_codec_of(pt);
        if (pt != 0x78 && !vcodec) continue; /* retransmissions and the like */
        atomic_fetch_add(&n_recv, 1);
        size_t hn = 12 + 4 * (b[0] & 0x0f);
        bool ext = b[0] & 0x10;
        if (ext) hn += 4;
        if ((size_t)n < hn + 16 + 4) continue;
        size_t pn;
        if (!unseal(plain, &pn, b, hn, b + hn, n - hn - 4, b + n - 4)) continue;
        size_t skip = ext ? (size_t)(b[hn - 2] << 8 | b[hn - 1]) * 4 : 0;
        size_t len = rtp_payload(b, plain, pn, skip);
        if (!len) continue;
        uint32_t ssrc = (uint32_t)b[8] << 24 | b[9] << 16 | b[10] << 8 | b[11];
        if (vcodec) {
            /* video: a frame once its last packet is in, decrypted, decoded */
            uint16_t seq = (uint16_t)(b[2] << 8 | b[3]);
            uint32_t ts = (uint32_t)b[4] << 24 | b[5] << 16 | b[6] << 8 | b[7];
            size_t flen = 0;
            int ask = 0;
            uint8_t *vf = vid_rtp(ssrc, vcodec, seq, ts, b[1] & 0x80, plain + skip, len, &flen, &ask);
            if (ask) ask_keyframe(ssrc);
            if (vf) {
                pthread_mutex_lock(&mu);
                peer *vp = peer_by_video(ssrc);
                char who[32] = "";
                size_t cap = vp ? daveDecryptorGetMaxPlaintextByteSize(vp->dec, DAVE_MEDIA_TYPE_VIDEO, flen) : 0;
                uint8_t *clear = cap ? malloc(cap) : NULL;
                size_t cn = 0;
                int ok = clear && daveDecryptorDecrypt(vp->dec, DAVE_MEDIA_TYPE_VIDEO, vf, flen, clear, cap, &cn) == DAVE_DECRYPTOR_RESULT_CODE_SUCCESS;
                if (vp) snprintf(who, sizeof who, "%s", vp->id);
                pthread_mutex_unlock(&mu);
                if (ok && vid_decode(ssrc, who, clear, cn) < 0) ask_keyframe(ssrc);
                atomic_fetch_add(ok ? &n_vok : &n_vbad, 1);
                free(clear);
                free(vf);
            }
            continue;
        }
        pthread_mutex_lock(&mu);
        peer *p = peer_by_ssrc(ssrc);
        size_t fn = 0;
        if (p && daveDecryptorDecrypt(p->dec, DAVE_MEDIA_TYPE_AUDIO, plain + skip, len, frame, sizeof frame, &fn) == DAVE_DECRYPTOR_RESULT_CODE_SUCCESS) {
            atomic_fetch_add(&n_ok, 1);
            if (p->sound) jitter_put(p->sound, (uint16_t)(b[2] << 8 | b[3]), (uint32_t)b[4] << 24 | b[5] << 16 | b[6] << 8 | b[7], frame, fn, now_exact());
        }
        pthread_mutex_unlock(&mu);
    }
    return NULL;
}

/* ---- our video: ffmpeg grabs and encodes (VP8), we encrypt and send ---- */

#define VW 640
#define VH 480
#define VFPS 15

static void announce_video(bool on) {
    if (on)
        ws_json("{\"op\":12,\"d\":{\"audio_ssrc\":%u,\"video_ssrc\":%u,\"rtx_ssrc\":%u,\"streams\":[{\"type\":\"video\",\"rid\":\"100\",\"ssrc\":%u,"
                "\"active\":true,\"quality\":100,\"rtx_ssrc\":%u,\"max_bitrate\":1500000,\"max_framerate\":%d,\"max_resolution\":{\"type\":\"fixed\",\"width\":%d,\"height\":%d}}]}}",
                my_ssrc, my_vssrc, my_rtx, my_vssrc, my_rtx, VFPS, VW, VH);
    else
        ws_json("{\"op\":12,\"d\":{\"audio_ssrc\":%u,\"video_ssrc\":0,\"rtx_ssrc\":0,\"streams\":[]}}", my_ssrc);
}

static bool read_full(int fd, void *buf, size_t n) {
    size_t got = 0;
    while (got < n) {
        ssize_t r = read(fd, (uint8_t *)buf + got, n - got);
        if (r <= 0) return false;
        got += (size_t)r;
    }
    return true;
}

/* the preview: small raw frames from ffmpeg's second output into our frame file */
static void *preview_reader(void *arg) {
    int fd = (int)(intptr_t)arg;
    size_t n = (size_t)(VW / 2) * (VH / 2) * 3 / 2;
    uint8_t *buf = malloc(n);
    while (buf && read_full(fd, buf, n)) vid_put_i420(0xFFFFFFF0u, me, buf, VW / 2, VH / 2);
    free(buf);
    close(fd);
    return NULL;
}

static void *video_sender(void *arg) {
    (void)arg;
    int out[2], prev[2];
    if (pipe(out) || pipe(prev)) return NULL;
    pid_t pid = fork();
    if (pid == 0) {
        dup2(out[1], 1);
        dup2(prev[1], 3);
        int null = open("/dev/null", O_RDWR);
        dup2(null, 0);
        dup2(null, 2);
        char size[32], rate[8], scale[64];
        snprintf(size, sizeof size, "%dx%d", VW, VH);
        snprintf(rate, sizeof rate, "%d", VFPS);
        snprintf(scale, sizeof scale, "scale=%d:%d", VW / 2, VH / 2);
        char src[128];
        snprintf(src, sizeof src, "testsrc2=size=%s:rate=%s", size, rate);
        if (!strcmp(video_source, "test"))
            execlp("ffmpeg", "ffmpeg", "-v", "error", "-nostdin", "-re", "-f", "lavfi", "-i", src,
                   "-map", "0:v", "-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-b:v", "800k", "-g", "30", "-auto-alt-ref", "0", "-f", "ivf", "pipe:1",
                   "-map", "0:v", "-vf", scale, "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:3", (char *)NULL);
        else
            execlp("ffmpeg", "ffmpeg", "-v", "error", "-nostdin", "-f", "v4l2", "-framerate", rate, "-video_size", size, "-i", camera_dev,
                   "-map", "0:v", "-vf", "scale=" "640:480", "-r", rate, "-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-b:v", "800k", "-g", "30", "-auto-alt-ref", "0",
                   "-f", "ivf", "pipe:1",
                   "-map", "0:v", "-vf", scale, "-r", rate, "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:3", (char *)NULL);
        _exit(127);
    }
    close(out[1]);
    close(prev[1]);
    if (pid < 0) {
        close(out[0]);
        close(prev[0]);
        return NULL;
    }
    video_ffmpeg = pid;
    pthread_t pt;
    if (pthread_create(&pt, NULL, preview_reader, (void *)(intptr_t)prev[0]) == 0) pthread_detach(pt);
    else close(prev[0]);
    pthread_mutex_lock(&mu);
    daveEncryptorAssignSsrcToCodec(enc, my_vssrc, DAVE_CODEC_VP8);
    pthread_mutex_unlock(&mu);
    uint8_t hdr32[32], fh[12];
    uint16_t seq = (uint16_t)randombytes_uniform(65536), pic = (uint16_t)randombytes_uniform(32768);
    uint32_t ts = randombytes_random();
    if (read_full(out[0], hdr32, 32) && !memcmp(hdr32, "DKIF", 4)) {
        while (atomic_load(&video_on) && !atomic_load(&quit) && read_full(out[0], fh, 12)) {
            uint32_t len = (uint32_t)fh[0] | fh[1] << 8 | fh[2] << 16 | (uint32_t)fh[3] << 24;
            if (len == 0 || len > (8u << 20)) break;
            uint8_t *frame = malloc(len);
            if (!frame || !read_full(out[0], frame, len)) {
                free(frame);
                break;
            }
            ts += 90000 / VFPS;
            /* end-to-end encryption of the whole frame (VP8: its header stays clear) */
            pthread_mutex_lock(&mu);
            size_t cap = daveEncryptorGetMaxCiphertextByteSize(enc, DAVE_MEDIA_TYPE_VIDEO, len) + 64;
            uint8_t *sealed = malloc(cap);
            size_t sn = 0;
            DAVEEncryptorResultCode rc = sealed ? daveEncryptorEncrypt(enc, DAVE_MEDIA_TYPE_VIDEO, my_vssrc, frame, len, sealed, cap, &sn) : DAVE_ENCRYPTOR_RESULT_CODE_ENCRYPTION_FAILURE;
            pthread_mutex_unlock(&mu);
            free(frame);
            if (rc != DAVE_ENCRYPTOR_RESULT_CODE_SUCCESS || !atomic_load(&media_on)) {
                free(sealed);
                continue; /* no keys yet */
            }
            /* RTP: VP8 descriptor (with a picture id), at most ~1100 bytes each */
            for (size_t off = 0; off < sn;) {
                size_t chunk = sn - off > 1100 ? 1100 : sn - off;
                uint8_t pkt[1300], body[1200], *h = pkt;
                body[0] = (uint8_t)(off == 0 ? 0x90 : 0x80);
                body[1] = 0x80;
                body[2] = (uint8_t)(0x80 | (pic >> 8 & 0x7f));
                body[3] = (uint8_t)(pic & 0xff);
                memcpy(body + 4, sealed + off, chunk);
                bool last = off + chunk >= sn;
                h[0] = 0x80, h[1] = (uint8_t)((last ? 0x80 : 0) | 105);
                h[2] = seq >> 8, h[3] = seq;
                h[4] = ts >> 24, h[5] = ts >> 16, h[6] = ts >> 8, h[7] = ts;
                h[8] = my_vssrc >> 24, h[9] = my_vssrc >> 16, h[10] = my_vssrc >> 8, h[11] = my_vssrc;
                size_t cn;
                uint32_t ctr = atomic_fetch_add(&tx_ctr, 1);
                if (seal(pkt + 12, &cn, h, 12, body, chunk + 4, ctr)) {
                    uint8_t *c4 = pkt + 12 + cn;
                    c4[0] = ctr >> 24, c4[1] = ctr >> 16, c4[2] = ctr >> 8, c4[3] = ctr;
                    sendto(udp, pkt, 12 + cn + 4, 0, (struct sockaddr *)&peer_addr, peer_len);
                    atomic_fetch_add(&n_vsent, 1);
                }
                seq++;
                off += chunk;
            }
            pic = (uint16_t)((pic + 1) & 0x7fff);
            free(sealed);
        }
    }
    close(out[0]);
    kill(pid, SIGTERM);
    waitpid(pid, NULL, 0);
    video_ffmpeg = 0;
    vid_forget(0xFFFFFFF0u);
    return NULL;
}

/* our camera (or the test picture) on or off */
static void set_video(const char *source) {
    bool on = source && *source;
    if (on && !my_vssrc) {
        say_error("video: Discord gave no video stream for this call");
        return;
    }
    if (video_thread_up) {
        atomic_store(&video_on, false);
        if (video_ffmpeg) kill(video_ffmpeg, SIGTERM);
        pthread_join(t_video, NULL);
        video_thread_up = false;
    }
    if (on) {
        snprintf(video_source, sizeof video_source, "%s", source);
        atomic_store(&video_on, true);
        video_thread_up = pthread_create(&t_video, NULL, video_sender, NULL) == 0;
    }
    announce_video(on && video_thread_up);
    say("{\"my_video\":\"%s\"}", on && video_thread_up ? source : "off");
}

/* the mix as it is, or turned down as a whole while it is too loud: cutting
 * the tops off would crackle. gain: what the last piece ended with */
static void soften(const int32_t *in, int16_t *out, float *gain) {
    int32_t top = 1;
    for (int k = 0; k < FRAME * CH; k++) top = in[k] > top ? in[k] : -in[k] > top ? -in[k] : top;
    float to = *gain + 0.02f, most = 32000.0f / (float)top; /* back up within a second */
    to = to > 1 ? 1 : to;
    to = to > most ? most : to;
    for (int k = 0; k < FRAME; k++) {
        float g = k < 240 ? *gain + (to - *gain) * (float)k / 240 : to;
        for (int c = 0; c < CH; c++) {
            float y = (float)in[k * CH + c] * g;
            out[k * CH + c] = (int16_t)(y > 32767 ? 32767 : y < -32768 ? -32768 : y);
        }
    }
    *gain = to;
}

/* everyone's next 20 ms, mixed, to the speakers (the sound card sets the pace) */
static void *player(void *arg) {
    (void)arg;
    pa_simple *out = pulse(PA_STREAM_PLAYBACK);
    int gen = atomic_load(&dev_gen);
    static int16_t mix[FRAME * CH];
    static int32_t acc[FRAME * CH];
    static int16_t one[FRAME * CH];
    float gain = 1;
    while (!atomic_load(&quit)) {
        memset(acc, 0, sizeof acc);
        pthread_mutex_lock(&mu);
        for (int i = 0; i < npeers; i++) {
            peer *p = &peers[i];
            if (!p->sound || !jitter_get(p->sound, one, now_exact())) continue;
            if (loud(one, FRAME * CH)) p->loud_at = now_ms();
            for (int k = 0; k < FRAME * CH; k++) acc[k] += one[k];
        }
        pthread_mutex_unlock(&mu);
        soften(acc, mix, &gain);
        if (atomic_load(&deaf)) memset(mix, 0, sizeof mix);
        if (gen != atomic_load(&dev_gen)) {
            gen = atomic_load(&dev_gen);
            if (out) pa_simple_free(out);
            out = pulse(PA_STREAM_PLAYBACK);
        }
        if (!out || pa_simple_write(out, mix, sizeof mix, NULL) < 0) usleep(20000);
    }
    if (out) pa_simple_free(out);
    return NULL;
}

/* ---- the websocket loop ---- */

static bool started;

static void on_ready(yyjson_val *d) {
    my_ssrc = (uint32_t)yyjson_get_uint(yyjson_obj_get(d, "ssrc"));
    /* the video stream we asked for at identify: ours to send on */
    yyjson_val *st0 = yyjson_arr_get(yyjson_obj_get(d, "streams"), 0);
    my_vssrc = (uint32_t)yyjson_get_uint(yyjson_obj_get(st0, "ssrc"));
    my_rtx = (uint32_t)yyjson_get_uint(yyjson_obj_get(st0, "rtx_ssrc"));
    const char *ip = str(d, "ip");
    int port = (int)yyjson_get_int(yyjson_obj_get(d, "port"));
    aes = false;
    size_t i, n;
    yyjson_val *m;
    yyjson_arr_foreach(yyjson_obj_get(d, "modes"), i, n, m) if (yyjson_equals_str(m, "aead_aes256_gcm_rtpsize")) aes = true;
    char myip[80];
    int myport;
    fprintf(stderr, "voice: ready, %s\n", aes ? "aes-gcm" : "xchacha");
    if (!ip || udp_open(ip, port) || discover(myip, sizeof myip, &myport)) {
        say_state("failed", "could not reach Discord's voice server");
        atomic_store(&quit, true);
        return;
    }
    /* the codecs we take: Opus, and video we can decode (we send none) */
    ws_json("{\"op\":1,\"d\":{\"protocol\":\"udp\",\"data\":{\"address\":\"%s\",\"port\":%d,\"mode\":\"%s\"},\"codecs\":["
            "{\"name\":\"opus\",\"type\":\"audio\",\"priority\":1000,\"payload_type\":120},"
            "{\"name\":\"VP8\",\"type\":\"video\",\"priority\":1000,\"payload_type\":105,\"rtx_payload_type\":106,\"encode\":true,\"decode\":true},"
            "{\"name\":\"H264\",\"type\":\"video\",\"priority\":2000,\"payload_type\":101,\"rtx_payload_type\":102,\"encode\":false,\"decode\":true},"
            "{\"name\":\"VP9\",\"type\":\"video\",\"priority\":3000,\"payload_type\":107,\"rtx_payload_type\":108,\"encode\":false,\"decode\":true},"
            "{\"name\":\"AV1\",\"type\":\"video\",\"priority\":4000,\"payload_type\":109,\"rtx_payload_type\":110,\"encode\":false,\"decode\":true}]}}",
            myip, myport, aes ? "aead_aes256_gcm_rtpsize" : "aead_xchacha20_poly1305_rtpsize");
}

static void on_session(yyjson_val *d) {
    yyjson_val *k = yyjson_obj_get(d, "secret_key");
    for (size_t i = 0; i < 32; i++) key[i] = (uint8_t)yyjson_get_uint(yyjson_arr_get(k, i));
    const char *mode = str(d, "mode");
    aes = mode && !strcmp(mode, "aead_aes256_gcm_rtpsize");
    int v = (int)yyjson_get_int(yyjson_obj_get(d, "dave_protocol_version"));
    fprintf(stderr, "voice: session, dave version %d\n", v);
    pthread_mutex_lock(&mu);
    daveEncryptorAssignSsrcToCodec(enc, my_ssrc, DAVE_CODEC_OPUS);
    if (v == 0) execute(0);
    else dave_init(v);
    pthread_mutex_unlock(&mu);
    if (!listen_only) ws_json("{\"op\":5,\"d\":{\"speaking\":1,\"delay\":0,\"ssrc\":%u}}", my_ssrc);
    /* everyone's video, at full quality, and that we send none ourselves */
    ws_json("{\"op\":15,\"d\":{\"any\":100}}");
    ws_json("{\"op\":12,\"d\":{\"audio_ssrc\":%u,\"video_ssrc\":0,\"rtx_ssrc\":0,\"streams\":[]}}", my_ssrc);
    atomic_store(&media_on, true);
    if (!started) {
        started = true;
        pthread_create(&t_recv, NULL, receiver, NULL);
        pthread_create(&t_play, NULL, player, NULL);
        if (!listen_only) pthread_create(&t_send, NULL, sender, NULL);
    }
    say_state("connected", NULL);
}

static void on_json(yyjson_val *v) {
    int op = (int)yyjson_get_int(yyjson_obj_get(v, "op"));
    yyjson_val *d = yyjson_obj_get(v, "d"), *s = yyjson_obj_get(v, "seq");
    if (s && yyjson_is_int(s)) seq_ack = yyjson_get_sint(s);
    if (op == 2) {
        on_ready(d);
    } else if (op == 4) {
        on_session(d);
    } else if (op == 5) {
        const char *uid = str(d, "user_id");
        if (uid) {
            pthread_mutex_lock(&mu);
            peer *p = peer_by_id(uid, true);
            if (p) p->ssrc = (uint32_t)yyjson_get_uint(yyjson_obj_get(d, "ssrc"));
            pthread_mutex_unlock(&mu);
        }
    } else if (op == 12) {
        /* someone's video streams: which stream ids are theirs */
        const char *uid = str(d, "user_id");
        if (uid) {
            pthread_mutex_lock(&mu);
            peer *p = peer_by_id(uid, true);
            if (p) {
                memset(p->vssrc, 0, sizeof p->vssrc);
                int k = 0;
                uint32_t v = (uint32_t)yyjson_get_uint(yyjson_obj_get(d, "video_ssrc"));
                if (v) p->vssrc[k++] = v;
                size_t i, n;
                yyjson_val *st;
                yyjson_arr_foreach(yyjson_obj_get(d, "streams"), i, n, st) {
                    uint32_t ss = (uint32_t)yyjson_get_uint(yyjson_obj_get(st, "ssrc"));
                    if (ss && k < 4 && ss != v && yyjson_get_bool(yyjson_obj_get(st, "active"))) p->vssrc[k++] = ss;
                }
                fprintf(stderr, "voice: op 12, %d video streams for a peer\n", k);
            }
            pthread_mutex_unlock(&mu);
        }
    } else if (op == 11 || op == 13 || op >= 21) {
        fprintf(stderr, "voice: op %d\n", op);
    }
    if (op == 11) {
        size_t i, n;
        yyjson_val *u;
        pthread_mutex_lock(&mu);
        yyjson_arr_foreach(yyjson_obj_get(d, "user_ids"), i, n, u) if (yyjson_get_str(u)) peer_by_id(yyjson_get_str(u), true);
        pthread_mutex_unlock(&mu);
    } else if (op == 13) {
        pthread_mutex_lock(&mu);
        if (str(d, "user_id")) peer_drop(str(d, "user_id"));
        pthread_mutex_unlock(&mu);
    } else if (op == 21) {
        int tid = (int)yyjson_get_int(yyjson_obj_get(d, "transition_id"));
        int pv = (int)yyjson_get_int(yyjson_obj_get(d, "protocol_version"));
        pthread_mutex_lock(&mu);
        if (tid == 0) execute(pv);
        else {
            remember(tid, pv);
            ws_json("{\"op\":23,\"d\":{\"transition_id\":%d}}", tid);
        }
        pthread_mutex_unlock(&mu);
    } else if (op == 22) {
        int tid = (int)yyjson_get_int(yyjson_obj_get(d, "transition_id"));
        pthread_mutex_lock(&mu);
        execute(recall(tid));
        pthread_mutex_unlock(&mu);
    } else if (op == 24) {
        int pv = (int)yyjson_get_int(yyjson_obj_get(d, "protocol_version"));
        int epoch = (int)yyjson_get_int(yyjson_obj_get(d, "epoch"));
        pthread_mutex_lock(&mu);
        if (epoch == 1) dave_init(pv);
        pthread_mutex_unlock(&mu);
    }
}

enum { WS_AGAIN, WS_END };

static int ws_session(bool resume) {
    char url[400];
    snprintf(url, sizeof url, "wss://%s/?v=8", endpoint);
    ws = curl_easy_init();
    curl_easy_setopt(ws, CURLOPT_URL, url);
    curl_easy_setopt(ws, CURLOPT_CONNECT_ONLY, 2L);
    curl_easy_setopt(ws, CURLOPT_CONNECTTIMEOUT, 15L);
    /* tests: a stand-in voice server with its own certificate */
    if (getenv("UC_DCVOICE_CA")) curl_easy_setopt(ws, CURLOPT_CAINFO, getenv("UC_DCVOICE_CA"));
    if (curl_easy_perform(ws) != CURLE_OK) {
        curl_easy_cleanup(ws);
        ws = NULL;
        return WS_AGAIN;
    }
    curl_socket_t sock;
    curl_easy_getinfo(ws, CURLINFO_ACTIVESOCKET, &sock);
    long interval = 0, next_hb = 0;
    int result = WS_AGAIN;
    uint8_t *msg = NULL;
    size_t mn = 0;
    static uint8_t tmp[65536];
    while (!atomic_load(&quit)) {
        size_t got;
        const struct curl_ws_frame *f;
        CURLcode rc;
        bool closed = false;
        while ((rc = curl_ws_recv(ws, tmp, sizeof tmp, &got, &f)) == CURLE_OK) {
            if (f->flags & CURLWS_CLOSE) {
                int code = got >= 2 ? (tmp[0] << 8 | tmp[1]) : 0;
                fprintf(stderr, "voice closed: %d\n", code);
                if (code == 4014 || code == 4022) {
                    say_state("ended", NULL);
                    result = WS_END;
                } else if (code == 4017) {
                    say_state("failed", "Discord wants end-to-end encryption this program doesn't have");
                    result = WS_END;
                } else if (code == 4004 || code == 4006 || code == 4009 || code == 4011 || code == 4021) {
                    say_state("failed", "Discord closed the call");
                    result = WS_END;
                }
                closed = true;
                break;
            }
            uint8_t *p = realloc(msg, mn + got + 1);
            if (!p) break;
            msg = p;
            memcpy(msg + mn, tmp, got);
            mn += got;
            if (f->bytesleft) continue;
            if (f->flags & CURLWS_BINARY) {
                on_binary(msg, mn);
            } else {
                msg[mn] = 0;
                yyjson_doc *doc = yyjson_read((char *)msg, mn, 0);
                yyjson_val *v = yyjson_doc_get_root(doc);
                int op = (int)yyjson_get_int(yyjson_obj_get(v, "op"));
                if (op == 8) {
                    interval = (long)yyjson_get_num(yyjson_obj_get(yyjson_obj_get(v, "d"), "heartbeat_interval"));
                    if (interval < 1000) interval = 13750;
                    next_hb = now_ms() + interval;
                    if (resume)
                        ws_json("{\"op\":7,\"d\":{\"server_id\":\"%s\",\"session_id\":\"%s\",\"token\":\"%s\",\"seq_ack\":%lld}}", server, vsession, vtoken, seq_ack);
                    else
                        ws_json("{\"op\":0,\"d\":{\"server_id\":\"%s\",\"user_id\":\"%s\",\"session_id\":\"%s\",\"token\":\"%s\",\"max_dave_protocol_version\":%d,"
                                "\"video\":true,\"streams\":[{\"type\":\"%s\",\"rid\":\"100\",\"quality\":100}]}}",
                                server, me, vsession, vtoken, daveMaxSupportedProtocolVersion(), listen_only ? "screen" : "video");
                } else if (op != 6 && op != 9) {
                    on_json(v);
                }
                yyjson_doc_free(doc);
            }
            mn = 0;
        }
        if (closed || (rc != CURLE_OK && rc != CURLE_AGAIN)) break;
        long now = now_ms();
        static long next_talk;
        static bool me_shown;
        if (started && now >= next_talk) {
            /* who is talking: heard within the last 400 ms */
            bool me_now = now - atomic_load(&my_loud) < 400;
            if (me_now != me_shown) {
                me_shown = me_now;
                say("{\"speaking\":\"%s\",\"on\":%s}", me, me_now ? "true" : "false");
            }
            pthread_mutex_lock(&mu);
            for (int i = 0; i < npeers; i++) {
                bool on = now - peers[i].loud_at < 400;
                if (on != peers[i].shown) {
                    peers[i].shown = on;
                    say("{\"speaking\":\"%s\",\"on\":%s}", peers[i].id, on ? "true" : "false");
                }
            }
            pthread_mutex_unlock(&mu);
            next_talk = now + 150;
        }
        static long next_stats;
        if (started && now >= next_stats) {
            if (next_stats)
                fprintf(stderr, "voice: sent %ld, received %ld, decrypted %ld, waiting for keys %ld, video frames %ld ok / %ld not, video packets sent %ld\n",
                        atomic_load(&n_sent), atomic_load(&n_recv), atomic_load(&n_ok), atomic_load(&n_nokey), atomic_load(&n_vok), atomic_load(&n_vbad),
                        atomic_load(&n_vsent));
            pthread_mutex_lock(&mu);
            for (int i = 0; next_stats && i < npeers; i++) {
                JitterStats q = peers[i].sound ? jitter_stats(peers[i].sound) : (JitterStats){0};
                if (q.played) fprintf(stderr, "voice: speaker %d: played %ld, made up %ld, too late %ld, shortened %ld, waits %d ms\n", i, q.played, q.filled, q.late, q.sped, q.wait_ms);
            }
            pthread_mutex_unlock(&mu);
            vid_tick();
            next_stats = now + 10000;
        }
        if (interval && now >= next_hb) {
            ws_json("{\"op\":3,\"d\":{\"t\":%ld,\"seq_ack\":%lld}}", now, seq_ack);
            next_hb = now + interval;
        }
        struct pollfd pf = {.fd = sock, .events = POLLIN};
        poll(&pf, 1, 100);
    }
    free(msg);
    pthread_mutex_lock(&ws_mu);
    curl_easy_cleanup(ws);
    ws = NULL;
    pthread_mutex_unlock(&ws_mu);
    return atomic_load(&quit) ? WS_END : result;
}

static void *ws_thread(void *arg) {
    (void)arg;
    bool resume = false;
    for (int tries = 0; !atomic_load(&quit); tries++) {
        long start = now_ms();
        if (ws_session(resume) == WS_END) break;
        if (now_ms() - start > 30000) tries = 0;
        if (tries >= 4) {
            say_state("failed", "lost the connection to the call");
            break;
        }
        /* resume only once the voice session was set up */
        resume = started;
        sleep(1);
    }
    atomic_store(&quit, true);
    return NULL;
}

int main(void) {
    if (sodium_init() < 0) return 1;
    curl_global_init(CURL_GLOBAL_DEFAULT);
    char *line = NULL;
    size_t cap = 0;
    setvbuf(stdin, NULL, _IONBF, 0); /* poll() below must see every line: none may wait in a buffer */
    if (getline(&line, &cap, stdin) <= 0) return 1;
    yyjson_doc *cfg = yyjson_read(line, strlen(line), 0);
    yyjson_val *c = yyjson_doc_get_root(cfg);
#define TAKE(dst, k) snprintf(dst, sizeof dst, "%s", str(c, k) ? str(c, k) : "")
    TAKE(endpoint, "endpoint");
    TAKE(vtoken, "token");
    TAKE(vsession, "session");
    TAKE(server, "server");
    TAKE(me, "user");
    TAKE(channel, "channel");
    TAKE(in_dev, "input");
    TAKE(out_dev, "output");
    TAKE(dave_group, "dave_group");
    TAKE(video_dir, "video_dir");
    listen_only = yyjson_get_bool(yyjson_obj_get(c, "listen_only"));
    voice = voice_new(str(c, "voice_sample") ? str(c, "voice_sample") : "", say_voice);
    if (!listen_only) voice_mode(voice, voice_mode_named(str(c, "voice")));
    yyjson_doc_free(cfg);
    if (!*endpoint || !*vtoken || !*vsession || !*me) {
        say_state("failed", "missing call details");
        return 1;
    }
    daveSetLogSinkCallback(dave_log);
    vid_init(*video_dir ? video_dir : "/tmp", say);
    dave = daveSessionCreate(NULL, NULL, on_mls_failure, NULL);
    enc = daveEncryptorCreate();
    say_state("connecting", NULL);
    pthread_t t;
    pthread_create(&t, NULL, ws_thread, NULL);

    /* commands; the call ends when told to, when stdin closes, or when the
     * connection ends on its own */
    struct pollfd pf = {.fd = 0, .events = POLLIN};
    while (!atomic_load(&quit)) {
        if (poll(&pf, 1, 200) <= 0) continue;
        if (getline(&line, &cap, stdin) <= 0) break;
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *v = yyjson_doc_get_root(d);
        yyjson_val *m = yyjson_obj_get(v, "mute");
        if (yyjson_is_bool(m)) atomic_store(&muted, yyjson_get_bool(m));
        yyjson_val *cam = yyjson_obj_get(v, "camera"), *tv = yyjson_obj_get(v, "test_video");
        if (yyjson_is_str(yyjson_obj_get(v, "camera_device"))) snprintf(camera_dev, sizeof camera_dev, "%s", yyjson_get_str(yyjson_obj_get(v, "camera_device")));
        if (yyjson_is_bool(cam)) set_video(yyjson_get_bool(cam) ? "camera" : NULL);
        if (yyjson_is_bool(tv)) set_video(yyjson_get_bool(tv) ? "test" : NULL);
        yyjson_val *df = yyjson_obj_get(v, "deaf");
        if (yyjson_is_bool(df)) atomic_store(&deaf, yyjson_get_bool(df));
        if (str(v, "voice")) voice_mode(voice, voice_mode_named(str(v, "voice")));
        if (yyjson_get_bool(yyjson_obj_get(v, "voice_learn"))) voice_learn(voice);
        yyjson_val *di = yyjson_obj_get(v, "input"), *dout = yyjson_obj_get(v, "output");
        if (yyjson_is_str(di) || yyjson_is_str(dout)) {
            pthread_mutex_lock(&dev_mu);
            if (yyjson_is_str(di)) snprintf(in_dev, sizeof in_dev, "%s", yyjson_get_str(di));
            if (yyjson_is_str(dout)) snprintf(out_dev, sizeof out_dev, "%s", yyjson_get_str(dout));
            pthread_mutex_unlock(&dev_mu);
            atomic_fetch_add(&dev_gen, 1);
        }
        if (yyjson_get_bool(yyjson_obj_get(v, "stop"))) atomic_store(&quit, true);
        yyjson_doc_free(d);
    }
    atomic_store(&quit, true);
    if (video_thread_up) {
        atomic_store(&video_on, false);
        if (video_ffmpeg) kill(video_ffmpeg, SIGTERM);
        pthread_join(t_video, NULL);
    }
    pthread_join(t, NULL);
    if (started) {
        if (!listen_only) pthread_join(t_send, NULL);
        pthread_join(t_recv, NULL);
        pthread_join(t_play, NULL);
    }
    vid_close();
    say_state("ended", NULL);
    _exit(0);
}
