/* Voice calls for uc-telegram: TDLib does the call setup (createCall,
 * acceptCall, updateCall, signalling); the sound runs in uc-tgcall, a
 * separate program next to this one (Telegram's tgcalls engine). One call at
 * a time. Events: {"ev":"call","call","chat","who","incoming","state",
 * "reason"?,"emojis"?} with state ringing|calling|connecting|active|ending|
 * ended|failed, "people":[{"id","name","me","mic_off","sound_off"}] (id "me"
 * for us), "mic_off","sound_off" (ours). {"ev":"call_speaking","call",
 * "user","on"} as either side talks. */
#define _GNU_SOURCE
#include "tgcall.h"
#include "tgchats.h"
#include "../common/uc.h"
#include <inttypes.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <td/telegram/td_json_client.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static int64_t call_id;          /* the call going on (0 = none) */
static int64_t call_user;
static bool call_incoming;
static pid_t engine;             /* uc-tgcall, once the call is ready */
static FILE *engine_in;
static time_t connected_at;
static bool my_mute, my_deaf, their_mic_off;
static char last_state[16];
static char in_dev[256], out_dev[256];
static char voice[16] = "noise", voice_sample[512]; /* cleaning our microphone, see common/voice.h */
static bool call_video;                 /* a video call (or asked for one) */
static char video_them[600], video_me[600], my_video[16] = "off", their_video[16] = "inactive";
static char versions[512] = "[\"9.0.0\",\"8.0.0\",\"7.0.0\",\"5.0.0\",\"2.7.7\"]";
static int max_layer = 92;

static void engine_path(char *out, size_t cap) {
    char exe[4096];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
    exe[n > 0 ? n : 0] = 0;
    char *slash = strrchr(exe, '/');
    if (slash) slash[1] = 0;
    snprintf(out, cap, "%suc-tgcall", exe);
}

/* The versions uc-tgcall speaks, newest first (as telegram-desktop sends). */
void tg_call_init(void) {
    char path[4200], cmd[4300];
    engine_path(path, sizeof path);
    snprintf(cmd, sizeof cmd, "'%s' --versions 2>/dev/null", path);
    FILE *p = popen(cmd, "r");
    if (!p) return;
    char line[1024];
    if (fgets(line, sizeof line, p)) {
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *v = yyjson_obj_get(yyjson_doc_get_root(d), "versions");
        size_t i, n = yyjson_arr_size(v);
        if (n) {
            char out[512] = "[";
            for (i = n; i-- > 0;) {
                const char *s = yyjson_get_str(yyjson_arr_get(v, i));
                snprintf(out + strlen(out), sizeof out - strlen(out), "%s\"%s\"", strlen(out) > 1 ? "," : "", s ? s : "");
            }
            strncat(out, "]", sizeof out - strlen(out) - 1);
            snprintf(versions, sizeof versions, "%s", out);
        }
        int ml = (int)yyjson_get_int(yyjson_obj_get(yyjson_doc_get_root(d), "max_layer"));
        if (ml > 0) max_layer = ml;
        yyjson_doc_free(d);
    }
    pclose(p);
}

static void protocol(char *out, size_t cap) {
    snprintf(out, cap,
             "{\"@type\":\"callProtocol\",\"udp_p2p\":true,\"udp_reflector\":true,\"min_layer\":65,\"max_layer\":%d,"
             "\"library_versions\":%s}",
             max_layer, versions);
}

static void emit_call(int64_t id, int64_t user, bool incoming, const char *state, const char *reason, yyjson_val *emojis) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    char cid[32], chat[32];
    snprintf(cid, sizeof cid, "%" PRId64, id);
    snprintf(chat, sizeof chat, "%" PRId64, user); /* a private chat's id is the user's */
    yyjson_mut_obj_add_str(d, o, "ev", "call");
    yyjson_mut_obj_add_strcpy(d, o, "call", cid);
    yyjson_mut_obj_add_strcpy(d, o, "chat", chat);
    tg_lock();
    yyjson_mut_obj_add_strcpy(d, o, "who", tg_user_name(user));
    tg_unlock();
    yyjson_mut_obj_add_bool(d, o, "incoming", incoming);
    yyjson_mut_obj_add_str(d, o, "state", state);
    if (reason) yyjson_mut_obj_add_str(d, o, "reason", reason);
    if (emojis && yyjson_arr_size(emojis)) yyjson_mut_obj_add_val(d, o, "emojis", yyjson_val_mut_copy(d, emojis));
    yyjson_mut_obj_add_bool(d, o, "mic_off", my_mute);
    yyjson_mut_obj_add_bool(d, o, "sound_off", my_deaf);
    yyjson_mut_val *people = yyjson_mut_arr(d);
    yyjson_mut_val *me = yyjson_mut_obj(d), *them = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, me, "id", "me");
    yyjson_mut_obj_add_bool(d, me, "me", true);
    yyjson_mut_obj_add_bool(d, me, "mic_off", my_mute);
    yyjson_mut_obj_add_bool(d, me, "sound_off", my_deaf);
    yyjson_mut_obj_add_strcpy(d, them, "id", chat);
    tg_lock();
    yyjson_mut_obj_add_strcpy(d, them, "name", tg_user_name(user));
    tg_unlock();
    yyjson_mut_obj_add_bool(d, them, "me", false);
    yyjson_mut_obj_add_bool(d, them, "mic_off", their_mic_off);
    yyjson_mut_arr_append(people, me);
    yyjson_mut_arr_append(people, them);
    yyjson_mut_obj_add_val(d, o, "people", people);
    /* video: the frame files the window reads, and who is sending */
    if (*video_them) yyjson_mut_obj_add_strcpy(d, o, "video_them", video_them);
    if (*video_me) yyjson_mut_obj_add_strcpy(d, o, "video_me", video_me);
    yyjson_mut_obj_add_strcpy(d, o, "my_video", my_video);
    yyjson_mut_obj_add_strcpy(d, o, "their_video", their_video);
    uc_emit_doc(d);
    snprintf(last_state, sizeof last_state, "%s", state);
}

static void discard(int64_t id, bool disconnected) {
    char req[300];
    int duration = connected_at ? (int)(time(NULL) - connected_at) : 0;
    snprintf(req, sizeof req,
             "{\"@type\":\"discardCall\",\"call_id\":%" PRId64 ",\"is_disconnected\":%s,\"invite_link\":\"\",\"duration\":%d,"
             "\"is_video\":false,\"connection_id\":0,\"@extra\":\"call\"}",
             id, disconnected ? "true" : "false", duration);
    td_send(tg_client, req);
}

/* uc-tgcall's messages: signalling to pass on, its connection state */
static void *engine_reader(void *arg) {
    FILE *out = arg;
    char *line = NULL;
    size_t cap = 0;
    while (getline(&line, &cap, out) > 0) {
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *m = yyjson_doc_get_root(d);
        pthread_mutex_lock(&mu);
        int64_t id = call_id, user = call_user;
        bool inc = call_incoming;
        pthread_mutex_unlock(&mu);
        const char *sig = uc_str(m, "signal"), *st = uc_str(m, "state"), *err = uc_str(m, "error"), *talk = uc_str(m, "speaking");
        yyjson_val *tm = yyjson_obj_get(m, "their_mic_off");
        if (id && uc_str(m, "voice")) uc_emit("call_voice", "what", uc_str(m, "voice"), NULL);
        if (talk && id) {
            yyjson_mut_doc *e = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *eo = yyjson_mut_obj(e);
            yyjson_mut_doc_set_root(e, eo);
            char cid[32], who[32];
            snprintf(cid, sizeof cid, "%" PRId64, id);
            snprintf(who, sizeof who, "%" PRId64, user);
            yyjson_mut_obj_add_str(e, eo, "ev", "call_speaking");
            yyjson_mut_obj_add_strcpy(e, eo, "call", cid);
            yyjson_mut_obj_add_strcpy(e, eo, "user", !strcmp(talk, "me") ? "me" : who);
            yyjson_mut_obj_add_bool(e, eo, "on", yyjson_get_bool(yyjson_obj_get(m, "on")));
            uc_emit_doc(e);
        } else if ((yyjson_is_bool(tm) || uc_str(m, "video_them") || uc_str(m, "my_video") || uc_str(m, "their_video")) && id) {
            if (yyjson_is_bool(tm)) their_mic_off = yyjson_get_bool(tm);
            if (uc_str(m, "video_them")) snprintf(video_them, sizeof video_them, "%s", uc_str(m, "video_them"));
            if (uc_str(m, "video_me")) snprintf(video_me, sizeof video_me, "%s", uc_str(m, "video_me"));
            if (uc_str(m, "my_video")) snprintf(my_video, sizeof my_video, "%s", uc_str(m, "my_video"));
            if (uc_str(m, "their_video")) snprintf(their_video, sizeof their_video, "%s", uc_str(m, "their_video"));
            emit_call(id, user, inc, last_state, NULL, NULL);
        }
        if (sig && id) {
            size_t n = strlen(sig) + 200;
            char *req = malloc(n);
            snprintf(req, n, "{\"@type\":\"sendCallSignalingData\",\"call_id\":%" PRId64 ",\"data\":\"%s\",\"@extra\":\"quiet\"}", id, sig);
            td_send(tg_client, req);
            free(req);
        } else if (st && id) {
            if (!strcmp(st, "connected")) {
                pthread_mutex_lock(&mu);
                if (!connected_at) connected_at = time(NULL);
                pthread_mutex_unlock(&mu);
                emit_call(id, user, inc, "active", NULL, NULL);
            } else if (!strcmp(st, "reconnecting")) {
                if (connected_at) emit_call(id, user, inc, "connecting", NULL, NULL);
            } else if (!strcmp(st, "failed")) {
                discard(id, true);
            }
        } else if (err) {
            uc_error("call: %s", err);
        }
        yyjson_doc_free(d);
    }
    free(line);
    fclose(out);
    return NULL;
}

static void engine_stop(void) {
    pthread_mutex_lock(&mu);
    FILE *in = engine_in;
    pid_t pid = engine;
    engine_in = NULL;
    engine = 0;
    pthread_mutex_unlock(&mu);
    if (in) {
        fputs("{\"stop\":true}\n", in);
        fclose(in);
    }
    if (pid) {
        /* it ends on its own within a few seconds; don't leave it behind */
        for (int i = 0; i < 50 && waitpid(pid, NULL, WNOHANG) == 0; i++) usleep(100000);
        if (waitpid(pid, NULL, WNOHANG) == 0) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
        }
    }
}

/* callStateReady: start uc-tgcall with what TDLib worked out */
static void engine_start(yyjson_val *ready, bool outgoing) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_val *proto = yyjson_obj_get(ready, "protocol");
    yyjson_val *vers = yyjson_obj_get(proto, "library_versions");
    const char *v = yyjson_get_str(yyjson_arr_get(vers, 0));
    yyjson_mut_obj_add_strcpy(d, o, "version", v ? v : "2.7.7");
    yyjson_mut_obj_add_bool(d, o, "outgoing", outgoing);
    yyjson_mut_obj_add_strcpy(d, o, "key", uc_str(ready, "encryption_key") ? uc_str(ready, "encryption_key") : "");
    yyjson_mut_obj_add_bool(d, o, "p2p", yyjson_get_bool(yyjson_obj_get(ready, "allow_p2p")));
    yyjson_mut_obj_add_int(d, o, "max_layer", yyjson_get_int(yyjson_obj_get(proto, "max_layer")));
    yyjson_mut_obj_add_strcpy(d, o, "custom", uc_str(ready, "custom_parameters") ? uc_str(ready, "custom_parameters") : "");
    yyjson_mut_obj_add_strcpy(d, o, "input", in_dev);
    yyjson_mut_obj_add_strcpy(d, o, "voice", voice);
    yyjson_mut_obj_add_strcpy(d, o, "voice_sample", voice_sample);
    yyjson_mut_obj_add_strcpy(d, o, "output", out_dev);
    /* video: a camera from the start for video calls; frame files kept in
       the user's runtime folder (memory, not disk) */
    yyjson_mut_obj_add_bool(d, o, "video", call_video);
    const char *rt = getenv("XDG_RUNTIME_DIR");
    yyjson_mut_obj_add_strcpy(d, o, "video_dir", rt && *rt ? rt : "/tmp");
    yyjson_mut_val *servers = yyjson_mut_arr(d);
    size_t i, n;
    yyjson_val *s;
    yyjson_arr_foreach(yyjson_obj_get(ready, "servers"), i, n, s) {
        yyjson_mut_val *x = yyjson_mut_obj(d);
        yyjson_val *t = yyjson_obj_get(s, "type");
        const char *tt = uc_str(t, "@type");
        char id[32];
        snprintf(id, sizeof id, "%" PRId64, (int64_t)(yyjson_is_str(yyjson_obj_get(s, "id")) ? strtoll(uc_str(s, "id"), NULL, 10) : yyjson_get_sint(yyjson_obj_get(s, "id"))));
        yyjson_mut_obj_add_strcpy(d, x, "id", id);
        yyjson_mut_obj_add_strcpy(d, x, "ip", uc_str(s, "ip_address") ? uc_str(s, "ip_address") : "");
        yyjson_mut_obj_add_strcpy(d, x, "ipv6", uc_str(s, "ipv6_address") ? uc_str(s, "ipv6_address") : "");
        yyjson_mut_obj_add_int(d, x, "port", yyjson_get_int(yyjson_obj_get(s, "port")));
        if (tt && !strcmp(tt, "callServerTypeTelegramReflector")) {
            yyjson_mut_obj_add_str(d, x, "type", "reflector");
            yyjson_mut_obj_add_strcpy(d, x, "peer_tag", uc_str(t, "peer_tag") ? uc_str(t, "peer_tag") : "");
            yyjson_mut_obj_add_bool(d, x, "tcp", yyjson_get_bool(yyjson_obj_get(t, "is_tcp")));
        } else {
            yyjson_mut_obj_add_str(d, x, "type", "webrtc");
            yyjson_mut_obj_add_strcpy(d, x, "username", uc_str(t, "username") ? uc_str(t, "username") : "");
            yyjson_mut_obj_add_strcpy(d, x, "password", uc_str(t, "password") ? uc_str(t, "password") : "");
            yyjson_mut_obj_add_bool(d, x, "turn", yyjson_get_bool(yyjson_obj_get(t, "supports_turn")));
            yyjson_mut_obj_add_bool(d, x, "stun", yyjson_get_bool(yyjson_obj_get(t, "supports_stun")));
        }
        yyjson_mut_arr_append(servers, x);
    }
    yyjson_mut_obj_add_val(d, o, "servers", servers);
    char *cfg = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);

    int in[2], out[2];
    if (pipe2(in, O_CLOEXEC) || pipe2(out, O_CLOEXEC)) {
        free(cfg);
        uc_error("call: could not start the sound engine");
        return;
    }
    char path[4200];
    engine_path(path, sizeof path);
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        execl(path, "uc-tgcall", (char *)NULL);
        _exit(127);
    }
    close(in[0]);
    close(out[1]);
    if (pid < 0) {
        close(in[1]);
        close(out[0]);
        free(cfg);
        uc_error("call: could not start the sound engine");
        return;
    }
    FILE *w = fdopen(in[1], "w"), *r = fdopen(out[0], "r");
    setvbuf(w, NULL, _IOLBF, 0);
    fprintf(w, "%s\n", cfg);
    free(cfg);
    pthread_mutex_lock(&mu);
    engine = pid;
    engine_in = w;
    pthread_mutex_unlock(&mu);
    pthread_t t;
    if (pthread_create(&t, NULL, engine_reader, r) == 0) pthread_detach(t);
}

static const char *discard_reason(yyjson_val *r) {
    const char *t = uc_str(r, "@type");
    if (!t) return "";
    if (!strcmp(t, "callDiscardReasonMissed")) return "missed";
    if (!strcmp(t, "callDiscardReasonDeclined")) return "declined";
    if (!strcmp(t, "callDiscardReasonDisconnected")) return "disconnected";
    if (!strcmp(t, "callDiscardReasonHungUp")) return "hung up";
    return "";
}

bool tg_call_update(const char *t, yyjson_val *o) {
    if (!strcmp(t, "updateCall")) {
        yyjson_val *c = yyjson_obj_get(o, "call"), *st = yyjson_obj_get(c, "state");
        const char *s = uc_str(st, "@type");
        int64_t id = (int64_t)yyjson_get_sint(yyjson_obj_get(c, "id"));
        int64_t user = (int64_t)yyjson_get_sint(yyjson_obj_get(c, "user_id"));
        bool outgoing = yyjson_get_bool(yyjson_obj_get(c, "is_outgoing"));
        if (!outgoing && yyjson_get_bool(yyjson_obj_get(c, "is_video"))) call_video = true;
        if (!s) return true;
        pthread_mutex_lock(&mu);
        bool busy = call_id && call_id != id;
        if (!busy) {
            call_id = id;
            call_user = user;
            call_incoming = !outgoing;
        }
        pthread_mutex_unlock(&mu);
        if (busy) {
            /* already talking: a second incoming call is turned down */
            if (!outgoing && !strcmp(s, "callStatePending")) discard(id, false);
            return true;
        }
        if (!strcmp(s, "callStatePending")) {
            emit_call(id, user, !outgoing, outgoing ? "calling" : "ringing", NULL, NULL);
        } else if (!strcmp(s, "callStateExchangingKeys")) {
            emit_call(id, user, !outgoing, "connecting", NULL, NULL);
        } else if (!strcmp(s, "callStateReady")) {
            emit_call(id, user, !outgoing, "connecting", NULL, yyjson_obj_get(st, "emojis"));
            pthread_mutex_lock(&mu);
            bool running = engine != 0;
            pthread_mutex_unlock(&mu);
            if (!running) engine_start(st, outgoing);
        } else if (!strcmp(s, "callStateHangingUp")) {
            emit_call(id, user, !outgoing, "ending", NULL, NULL);
        } else if (!strcmp(s, "callStateDiscarded") || !strcmp(s, "callStateError")) {
            engine_stop();
            const char *why = !strcmp(s, "callStateError") ? uc_str(yyjson_obj_get(st, "error"), "message") : discard_reason(yyjson_obj_get(st, "reason"));
            emit_call(id, user, !outgoing, !strcmp(s, "callStateError") ? "failed" : "ended", why, NULL);
            pthread_mutex_lock(&mu);
            call_id = 0;
            connected_at = 0;
            my_mute = my_deaf = their_mic_off = false;
            call_video = false;
            video_them[0] = video_me[0] = 0;
            snprintf(my_video, sizeof my_video, "off");
            snprintf(their_video, sizeof their_video, "inactive");
            pthread_mutex_unlock(&mu);
        }
        return true;
    }
    if (!strcmp(t, "updateNewCallSignalingData")) {
        int64_t id = (int64_t)yyjson_get_sint(yyjson_obj_get(o, "call_id"));
        const char *data = uc_str(o, "data");
        pthread_mutex_lock(&mu);
        if (id == call_id && engine_in && data) fprintf(engine_in, "{\"signal\":\"%s\"}\n", data);
        pthread_mutex_unlock(&mu);
        return true;
    }
    return false;
}

void tg_cmd_call(int64_t user, bool video) {
    call_video = video;
    pthread_mutex_lock(&mu);
    bool busy = call_id != 0;
    pthread_mutex_unlock(&mu);
    if (busy) {
        uc_error("already in a call");
        return;
    }
    char p[700], req[900];
    protocol(p, sizeof p);
    snprintf(req, sizeof req, "{\"@type\":\"createCall\",\"user_id\":%" PRId64 ",\"protocol\":%s,\"is_video\":%s,\"@extra\":\"call\"}", user, p, video ? "true" : "false");
    td_send(tg_client, req);
}

void tg_cmd_answer(int64_t id) {
    char p[700], req[900];
    protocol(p, sizeof p);
    snprintf(req, sizeof req, "{\"@type\":\"acceptCall\",\"call_id\":%" PRId64 ",\"protocol\":%s,\"@extra\":\"call\"}", id, p);
    td_send(tg_client, req);
}

void tg_cmd_hangup(int64_t id) {
    discard(id, false);
}

void tg_cmd_mute(bool on) {
    pthread_mutex_lock(&mu);
    my_mute = on;
    if (engine_in) fprintf(engine_in, "{\"mute\":%s}\n", on ? "true" : "false");
    int64_t id = call_id, user = call_user;
    bool inc = call_incoming;
    pthread_mutex_unlock(&mu);
    if (id) emit_call(id, user, inc, last_state, NULL, NULL);
}

void tg_cmd_deafen(bool on) {
    pthread_mutex_lock(&mu);
    my_deaf = on;
    if (engine_in) fprintf(engine_in, "{\"deaf\":%s}\n", on ? "true" : "false");
    int64_t id = call_id, user = call_user;
    bool inc = call_incoming;
    pthread_mutex_unlock(&mu);
    if (id) emit_call(id, user, inc, last_state, NULL, NULL);
}

/* our picture in the call: camera | screen | test | off */
void tg_cmd_video(const char *mode) {
    pthread_mutex_lock(&mu);
    if (engine_in && mode) {
        if (!strcmp(mode, "camera")) fputs("{\"camera\":true}\n", engine_in);
        else if (!strcmp(mode, "screen")) fputs("{\"screen\":true}\n", engine_in);
        else if (!strcmp(mode, "test")) fputs("{\"test_video\":true}\n", engine_in);
        else fputs("{\"camera\":false}\n", engine_in);
    }
    pthread_mutex_unlock(&mu);
}

void tg_cmd_voice(yyjson_val *c) {
    pthread_mutex_lock(&mu);
    if (uc_str(c, "sample")) snprintf(voice_sample, sizeof voice_sample, "%s", uc_str(c, "sample"));
    const char *how = uc_str(c, "mode");
    if (how) snprintf(voice, sizeof voice, "%s", !strcmp(how, "off") || !strcmp(how, "mine") ? how : "noise");
    if (engine_in && how) fprintf(engine_in, "{\"voice\":\"%s\"}\n", voice);
    if (engine_in && yyjson_get_bool(yyjson_obj_get(c, "learn"))) fputs("{\"voice_learn\":true}\n", engine_in);
    pthread_mutex_unlock(&mu);
}

void tg_cmd_devices(const char *input, const char *output) {
    pthread_mutex_lock(&mu);
    if (input) snprintf(in_dev, sizeof in_dev, "%s", input);
    if (output) snprintf(out_dev, sizeof out_dev, "%s", output);
    if (engine_in) {
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *x = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, x);
        yyjson_mut_obj_add_strcpy(d, x, "input", in_dev);
        yyjson_mut_obj_add_strcpy(d, x, "output", out_dev);
        char *j = yyjson_mut_write(d, 0, NULL);
        fprintf(engine_in, "%s\n", j);
        free(j);
        yyjson_mut_doc_free(d);
    }
    pthread_mutex_unlock(&mu);
}

void tg_call_quit(void) {
    pthread_mutex_lock(&mu);
    int64_t id = call_id;
    pthread_mutex_unlock(&mu);
    if (id) discard(id, false);
    engine_stop();
}
