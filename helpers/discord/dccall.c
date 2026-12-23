/* Discord calls in DMs and group DMs, for uc-discord.
 *
 * Ringing comes as CALL_CREATE / CALL_UPDATE / CALL_DELETE; joining is the
 * gateway's op 4 (voice state), answered with VOICE_STATE_UPDATE (our voice
 * session) and VOICE_SERVER_UPDATE (where to connect). Then uc-dcvoice, next
 * to this program, carries the sound. One call at a time.
 *
 * Event: {"ev":"call","call","chat","who","incoming","state","reason"?,
 * "code"?,"people":[{"id","name","avatar","me","mic_off","sound_off"}]}
 * with state ringing|calling|connecting|active|ended|failed; `call` is the
 * channel id. {"ev":"call_speaking","call","user","on"} as people talk.
 * {"ev":"voice_here","chat","call":bool,"people":[…]}: who is in a chat's
 * call or voice channel now (we needn't be), and whether a DM call is going
 * on there. */
#define _GNU_SOURCE
#include "dc.h"
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static char chan[24];          /* the call's channel ("" = none) */
static bool incoming, joined;  /* joined: we asked to be in it */
static char vsession[128], vtoken[256], vendpoint[256], vserver[24];
static char vguild[24];        /* a server's voice channel: its server ("" = DM call) */
static int others;             /* other people in the call's voice */
static char in_call[32][24];   /* …who they are */
static char ongoing[32][24];   /* DM channels with a call going on */
static int nongoing;

static bool is_ongoing(const char *ch) {
    for (int i = 0; i < nongoing; i++)
        if (!strcmp(ongoing[i], ch)) return true;
    return false;
}

static void set_ongoing(const char *ch, bool on) {
    for (int i = 0; i < nongoing; i++)
        if (!strcmp(ongoing[i], ch)) {
            if (!on) memcpy(ongoing[i], ongoing[--nongoing], sizeof ongoing[i]);
            return;
        }
    if (on && nongoing < 32) snprintf(ongoing[nongoing++], sizeof ongoing[0], "%s", ch);
}

/* the people in a channel's voice, as JSON */
static yyjson_mut_val *people_json(yyjson_mut_doc *d, const char *ch) {
    static dc_person ps[64];
    int np = dc_voice_people(ch, ps, 64);
    yyjson_mut_val *people = yyjson_mut_arr(d);
    for (int i = 0; i < np; i++) {
        yyjson_mut_val *p = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, p, "id", ps[i].id);
        yyjson_mut_obj_add_strcpy(d, p, "name", ps[i].name);
        yyjson_mut_obj_add_strcpy(d, p, "avatar", ps[i].avatar);
        yyjson_mut_obj_add_bool(d, p, "me", !strcmp(ps[i].id, dc_me()));
        yyjson_mut_obj_add_bool(d, p, "mic_off", ps[i].mic_off);
        yyjson_mut_obj_add_bool(d, p, "sound_off", ps[i].sound_off);
        yyjson_mut_obj_add_bool(d, p, "streaming", ps[i].streaming);
        yyjson_mut_obj_add_bool(d, p, "camera", ps[i].camera);
        yyjson_mut_arr_append(people, p);
    }
    return people;
}

/* who is in this chat's voice now */
static void emit_here(const char *ch) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "voice_here");
    yyjson_mut_obj_add_strcpy(d, o, "chat", ch);
    yyjson_mut_obj_add_bool(d, o, "call", is_ongoing(ch));
    yyjson_mut_obj_add_val(d, o, "people", people_json(d, ch));
    uc_emit_doc(d);
}
static char state[16], code[40];
static pid_t engine;
static FILE *engine_in;
static bool my_mute, my_deaf;               /* as Discord shows us to others */
static char my_video[16] = "off";           /* our camera: camera | test | off */
/* video in the call: whose, in which frame file (cameras and a watched screen) */
static struct { char user[24], path[600]; int screen; } vids[8];
static int nvids;
/* watching someone's screen: its stream key, server, and engine */
static char stream_key[120], stream_user[24], stream_server[24];
static pid_t stream_engine;
static FILE *stream_in;
static char in_dev[256], out_dev[256];      /* sound devices ("" = default) */
static char voice[16] = "noise", voice_sample[512]; /* cleaning our microphone, see common/voice.h */

static void emit(const char *st, const char *reason) {
    char who[200];
    dc_chat_title(chan, who, sizeof who);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "call");
    yyjson_mut_obj_add_strcpy(d, o, "call", chan);
    yyjson_mut_obj_add_strcpy(d, o, "chat", chan);
    yyjson_mut_obj_add_strcpy(d, o, "who", who);
    yyjson_mut_obj_add_bool(d, o, "incoming", incoming);
    yyjson_mut_obj_add_str(d, o, "state", st);
    if (reason) yyjson_mut_obj_add_strcpy(d, o, "reason", reason);
    if (*code) yyjson_mut_obj_add_strcpy(d, o, "code", code);
    yyjson_mut_obj_add_bool(d, o, "mic_off", my_mute);
    yyjson_mut_obj_add_bool(d, o, "sound_off", my_deaf);
    yyjson_mut_obj_add_val(d, o, "people", *chan ? people_json(d, chan) : yyjson_mut_arr(d));
    yyjson_mut_val *vs = yyjson_mut_arr(d);
    for (int i = 0; i < nvids; i++) {
        yyjson_mut_val *v = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, v, "user", vids[i].user);
        yyjson_mut_obj_add_strcpy(d, v, "path", vids[i].path);
        yyjson_mut_obj_add_bool(d, v, "screen", vids[i].screen);
        yyjson_mut_arr_append(vs, v);
    }
    yyjson_mut_obj_add_val(d, o, "videos", vs);
    yyjson_mut_obj_add_strcpy(d, o, "watching", stream_user);
    yyjson_mut_obj_add_strcpy(d, o, "my_video", my_video);
    uc_emit_doc(d);
    fprintf(stderr, "call: %s%s%s\n", st, reason ? " - " : "", reason ? reason : "");
    snprintf(state, sizeof state, "%s", st);
}

/* join (channel) or leave (NULL) the call's voice */
static void voice_state(const char *channel) {
    char j[300], g[40], c[40];
    snprintf(g, sizeof g, *vguild ? "\"%s\"" : "null", vguild);
    snprintf(c, sizeof c, channel ? "\"%s\"" : "null", channel ? channel : "");
    snprintf(j, sizeof j, "{\"op\":4,\"d\":{\"guild_id\":%s,\"channel_id\":%s,\"self_mute\":%s,\"self_deaf\":%s,\"self_video\":%s}}", g, c,
             channel && my_mute ? "true" : "false", channel && my_deaf ? "true" : "false", channel && strcmp(my_video, "off") ? "true" : "false");
    dc_gw_send(j);
    fprintf(stderr, "call: voice %s\n", channel ? (*vguild ? "join (server channel)" : "join (DM)") : "leave");
}

static void set_video(const char *user, const char *path, int screen) {
    for (int i = 0; i < nvids; i++)
        if (!strcmp(vids[i].user, user) && vids[i].screen == screen) {
            snprintf(vids[i].path, sizeof vids[i].path, "%s", path);
            return;
        }
    if (nvids < 8) {
        snprintf(vids[nvids].user, sizeof vids[nvids].user, "%s", user);
        snprintf(vids[nvids].path, sizeof vids[nvids].path, "%s", path);
        vids[nvids++].screen = screen;
    }
}

static void drop_video(const char *user, int screen) {
    for (int i = 0; i < nvids; i++)
        if ((!user || !strcmp(vids[i].user, user)) && vids[i].screen == screen) {
            vids[i] = vids[--nvids];
            i--;
        }
}

/* stop watching a screen (its engine goes) */
static void stop_watching(int tell) {
    FILE *in = stream_in;
    pid_t pid = stream_engine;
    stream_in = NULL;
    stream_engine = 0;
    if (tell && *stream_key) {
        char j[300];
        snprintf(j, sizeof j, "{\"op\":19,\"d\":{\"stream_key\":\"%s\"}}", stream_key);
        dc_gw_send(j);
    }
    stream_key[0] = stream_user[0] = stream_server[0] = 0;
    drop_video(NULL, 1);
    if (in) {
        fputs("{\"stop\":true}\n", in);
        fclose(in);
    }
    if (pid) {
        for (int i = 0; i < 20 && waitpid(pid, NULL, WNOHANG) == 0; i++) usleep(100000);
        if (waitpid(pid, NULL, WNOHANG) == 0) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
        }
    }
}

/* the call is over for us: stop the sound, forget it */
static void finish(const char *st, const char *reason) {
    stop_watching(1);
    nvids = 0;
    FILE *in = engine_in;
    pid_t pid = engine;
    engine_in = NULL;
    engine = 0;
    if (*chan) emit(st, reason);
    chan[0] = vsession[0] = vtoken[0] = vendpoint[0] = code[0] = state[0] = vguild[0] = 0;
    joined = incoming = false;
    my_mute = my_deaf = false;
    snprintf(my_video, sizeof my_video, "off");
    others = 0;
    pthread_mutex_unlock(&mu);
    if (in) {
        fputs("{\"stop\":true}\n", in);
        fclose(in);
    }
    if (pid) {
        for (int i = 0; i < 30 && waitpid(pid, NULL, WNOHANG) == 0; i++) usleep(100000);
        if (waitpid(pid, NULL, WNOHANG) == 0) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
        }
    }
    pthread_mutex_lock(&mu);
}

/* the engine's lines: connection state, the privacy code */
static void *engine_reader(void *arg) {
    FILE *out = arg;
    char *line = NULL;
    size_t cap = 0;
    while (getline(&line, &cap, out) > 0) {
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *m = yyjson_doc_get_root(d);
        const char *st = uc_str(m, "state"), *c = uc_str(m, "code"), *err = uc_str(m, "error"), *talk = uc_str(m, "speaking");
        pthread_mutex_lock(&mu);
        if (*chan && uc_str(m, "voice")) uc_emit("call_voice", "what", uc_str(m, "voice"), NULL);
        const char *vuser = uc_str(m, "video"), *voff = uc_str(m, "video_off"), *mv = uc_str(m, "my_video");
        if (*chan && mv) {
            /* our camera on / off: Discord shows it on us too */
            snprintf(my_video, sizeof my_video, "%s", mv);
            if (!strcmp(mv, "off")) drop_video(dc_me(), 0);
            if (joined) voice_state(chan);
            emit(state, NULL);
            pthread_mutex_unlock(&mu);
            yyjson_doc_free(d);
            continue;
        }
        if (*chan && vuser && uc_str(m, "path")) {
            set_video(vuser, uc_str(m, "path"), 0);
            emit(state, NULL);
        } else if (*chan && voff) {
            drop_video(voff, 0);
            emit(state, NULL);
        } else if (*chan && talk) {
            yyjson_mut_doc *e = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *o = yyjson_mut_obj(e);
            yyjson_mut_doc_set_root(e, o);
            yyjson_mut_obj_add_str(e, o, "ev", "call_speaking");
            yyjson_mut_obj_add_strcpy(e, o, "call", chan);
            yyjson_mut_obj_add_strcpy(e, o, "user", talk);
            yyjson_mut_obj_add_bool(e, o, "on", yyjson_get_bool(yyjson_obj_get(m, "on")));
            uc_emit_doc(e);
        } else if (*chan && c) {
            snprintf(code, sizeof code, "%s", c);
            emit(state, NULL);
        } else if (*chan && st && !strcmp(st, "connected")) {
            /* in a server channel we're in as soon as we're connected */
            emit(others || *vguild ? "active" : "calling", NULL);
        } else if (*chan && st && (!strcmp(st, "failed") || !strcmp(st, "ended")) && engine) {
            const char *why = uc_str(m, "reason");
            char reason[200];
            snprintf(reason, sizeof reason, "%s", why ? why : "");
            voice_state(NULL);
            finish(!strcmp(st, "failed") ? "failed" : "ended", *reason ? reason : NULL);
        } else if (err) {
            uc_error("call: %s", err);
        }
        pthread_mutex_unlock(&mu);
        yyjson_doc_free(d);
    }
    free(line);
    fclose(out);
    return NULL;
}

/* the watched screen's engine says: its video started / stopped, or it ended */
static void *stream_reader(void *arg) {
    FILE *out = arg;
    char *line = NULL;
    size_t cap = 0;
    while (getline(&line, &cap, out) > 0) {
        yyjson_doc *d = yyjson_read(line, strlen(line), 0);
        yyjson_val *m = yyjson_doc_get_root(d);
        pthread_mutex_lock(&mu);
        if (*chan && uc_str(m, "video") && uc_str(m, "path")) {
            set_video(*stream_user ? stream_user : uc_str(m, "video"), uc_str(m, "path"), 1);
            emit(state, NULL);
        } else if (*chan && uc_str(m, "video_off")) {
            drop_video(NULL, 1);
            emit(state, NULL);
        } else if (uc_str(m, "state") && (!strcmp(uc_str(m, "state"), "failed") || !strcmp(uc_str(m, "state"), "ended")) && stream_engine) {
            fprintf(stderr, "call: the screen stream %s\n", uc_str(m, "state"));
            drop_video(NULL, 1);
            if (*chan) emit(state, "the screen share ended");
        }
        pthread_mutex_unlock(&mu);
        yyjson_doc_free(d);
    }
    free(line);
    fclose(out);
    return NULL;
}

/* watch a screen: a listen-only engine on the stream's own voice server */
static void start_stream_engine(const char *endpoint, const char *token) {
    if (stream_engine || !*stream_server || !*vsession) return;
    char exe[4096], path[4200];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
    exe[n > 0 ? n : 0] = 0;
    char *slash = strrchr(exe, '/');
    if (slash) slash[1] = 0;
    snprintf(path, sizeof path, "%suc-dcvoice", exe);
    int in[2], out[2];
    if (pipe2(in, O_CLOEXEC) || pipe2(out, O_CLOEXEC)) return;
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        execl(path, "uc-dcvoice", (char *)NULL);
        _exit(127);
    }
    close(in[0]);
    close(out[1]);
    if (pid < 0) {
        close(in[1]);
        close(out[0]);
        return;
    }
    stream_engine = pid;
    stream_in = fdopen(in[1], "w");
    setvbuf(stream_in, NULL, _IOLBF, 0);
    /* the stream's encryption group: its server id less one */
    char group[32];
    snprintf(group, sizeof group, "%llu", strtoull(stream_server, NULL, 10) - 1);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "endpoint", endpoint);
    yyjson_mut_obj_add_strcpy(d, o, "token", token);
    yyjson_mut_obj_add_strcpy(d, o, "session", vsession);
    yyjson_mut_obj_add_strcpy(d, o, "server", stream_server);
    yyjson_mut_obj_add_strcpy(d, o, "user", dc_me());
    yyjson_mut_obj_add_strcpy(d, o, "channel", chan);
    yyjson_mut_obj_add_strcpy(d, o, "dave_group", group);
    yyjson_mut_obj_add_bool(d, o, "listen_only", true);
    yyjson_mut_obj_add_strcpy(d, o, "output", out_dev);
    const char *rt = getenv("XDG_RUNTIME_DIR");
    yyjson_mut_obj_add_strcpy(d, o, "video_dir", rt && *rt ? rt : "/tmp");
    char *cfg = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    fprintf(stream_in, "%s\n", cfg);
    free(cfg);
    pthread_t t;
    FILE *r = fdopen(out[0], "r");
    if (pthread_create(&t, NULL, stream_reader, r) == 0) pthread_detach(t);
    fprintf(stderr, "call: watching a screen\n");
}

/* both halves of the voice details are here: start the sound */
static void maybe_start(void) {
    if (engine || !*vsession || !*vtoken || !*vendpoint || !joined) return;
    char exe[4096], path[4200];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
    exe[n > 0 ? n : 0] = 0;
    char *slash = strrchr(exe, '/');
    if (slash) slash[1] = 0;
    snprintf(path, sizeof path, "%suc-dcvoice", exe);
    fprintf(stderr, "call: voice server known, starting the sound\n");
    int in[2], out[2];
    if (pipe2(in, O_CLOEXEC) || pipe2(out, O_CLOEXEC)) return;
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        execl(path, "uc-dcvoice", (char *)NULL);
        _exit(127);
    }
    close(in[0]);
    close(out[1]);
    if (pid < 0) {
        close(in[1]);
        close(out[0]);
        uc_error("call: could not start the sound engine");
        return;
    }
    engine = pid;
    engine_in = fdopen(in[1], "w");
    setvbuf(engine_in, NULL, _IOLBF, 0);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "endpoint", vendpoint);
    yyjson_mut_obj_add_strcpy(d, o, "token", vtoken);
    yyjson_mut_obj_add_strcpy(d, o, "session", vsession);
    yyjson_mut_obj_add_strcpy(d, o, "server", *vserver ? vserver : chan);
    yyjson_mut_obj_add_strcpy(d, o, "user", dc_me());
    yyjson_mut_obj_add_strcpy(d, o, "channel", chan);
    yyjson_mut_obj_add_strcpy(d, o, "input", in_dev);
    yyjson_mut_obj_add_strcpy(d, o, "voice", voice);
    yyjson_mut_obj_add_strcpy(d, o, "voice_sample", voice_sample);
    yyjson_mut_obj_add_strcpy(d, o, "output", out_dev);
    const char *rt = getenv("XDG_RUNTIME_DIR");
    yyjson_mut_obj_add_strcpy(d, o, "video_dir", rt && *rt ? rt : "/tmp");
    char *cfg = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    fprintf(engine_in, "%s\n", cfg);
    free(cfg);
    pthread_t t;
    FILE *r = fdopen(out[0], "r");
    if (pthread_create(&t, NULL, engine_reader, r) == 0) pthread_detach(t);
    emit("connecting", NULL);
}

/* uid is in the call's voice (or not) */
static void note_voice(const char *uid, bool in) {
    int at = -1;
    for (int i = 0; i < others; i++)
        if (!strcmp(in_call[i], uid)) at = i;
    if (in && at < 0 && others < 32) snprintf(in_call[others++], 24, "%s", uid);
    else if (!in && at >= 0) {
        if (at != others - 1) memcpy(in_call[at], in_call[others - 1], sizeof in_call[at]);
        others--;
    }
}

static bool rings_me(yyjson_val *d) {
    size_t i, n;
    yyjson_val *u;
    yyjson_arr_foreach(yyjson_obj_get(d, "ringing"), i, n, u) if (yyjson_get_str(u) && !strcmp(yyjson_get_str(u), dc_me())) return true;
    return false;
}

int dc_call_event(const char *t, yyjson_val *d) {
    const char *cid = uc_str(d, "channel_id");
    if (!strcmp(t, "CALL_CREATE") || !strcmp(t, "CALL_UPDATE")) {
        pthread_mutex_lock(&mu);
        if (cid) set_ongoing(cid, true);
        fprintf(stderr, "call: %s, rings me: %s\n", t, rings_me(d) ? "yes" : "no");
        if (cid && !*chan && rings_me(d)) {
            snprintf(chan, sizeof chan, "%s", cid);
            incoming = true;
            emit("ringing", NULL);
        }
        if (cid && !strcmp(chan, cid)) {
            /* who is already talking in it */
            size_t i, n;
            yyjson_val *v;
            yyjson_arr_foreach(yyjson_obj_get(d, "voice_states"), i, n, v) {
                const char *u = uc_str(v, "user_id");
                if (u && strcmp(u, dc_me())) note_voice(u, true);
            }
            if (incoming && !joined && !rings_me(d)) {
                /* stopped ringing here: they gave up, or another device answered */
                finish("ended", "missed");
            }
        }
        pthread_mutex_unlock(&mu);
        return 0; /* the chat list may want it too */
    }
    if (!strcmp(t, "CALL_DELETE")) {
        pthread_mutex_lock(&mu);
        if (cid) {
            set_ongoing(cid, false);
            emit_here(cid);
        }
        if (cid && !strcmp(chan, cid)) {
            if (joined) voice_state(NULL);
            finish("ended", NULL);
        }
        pthread_mutex_unlock(&mu);
        return 0;
    }
    if (!strcmp(t, "VOICE_STATE_UPDATE")) {
        const char *uid = uc_str(d, "user_id");
        if (!uid) return 0;
        pthread_mutex_lock(&mu);
        if (!strcmp(uid, dc_me())) {
            fprintf(stderr, "call: my voice state: %s\n", !cid ? "none" : !strcmp(cid, chan) ? "in the call" : "elsewhere");
            if (cid && !strcmp(cid, chan) && joined) {
                snprintf(vsession, sizeof vsession, "%s", uc_str(d, "session_id") ? uc_str(d, "session_id") : "");
                maybe_start();
            } else if (!cid && *chan && joined && engine) {
                /* we left (perhaps from another device) */
                finish("ended", NULL);
            }
        } else if (*chan) {
            /* someone else joining or leaving our call */
            note_voice(uid, cid && !strcmp(cid, chan));
            if (engine && others && strcmp(state, "active") && strcmp(state, "connecting")) emit("active", NULL);
        }
        pthread_mutex_unlock(&mu);
        return 0;
    }
    if (!strcmp(t, "STREAM_CREATE") || !strcmp(t, "STREAM_SERVER_UPDATE") || !strcmp(t, "STREAM_DELETE")) {
        const char *key = uc_str(d, "stream_key");
        pthread_mutex_lock(&mu);
        if (key && *stream_key && !strcmp(key, stream_key)) {
            if (!strcmp(t, "STREAM_CREATE")) {
                snprintf(stream_server, sizeof stream_server, "%s", uc_str(d, "rtc_server_id") ? uc_str(d, "rtc_server_id") : "");
            } else if (!strcmp(t, "STREAM_SERVER_UPDATE") && uc_str(d, "endpoint") && uc_str(d, "token")) {
                start_stream_engine(uc_str(d, "endpoint"), uc_str(d, "token"));
            } else if (!strcmp(t, "STREAM_DELETE")) {
                stop_watching(0);
                if (*chan) emit(state, "the screen share ended");
            }
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(t, "VOICE_SERVER_UPDATE")) {
        pthread_mutex_lock(&mu);
        fprintf(stderr, "call: voice server update%s\n", uc_str(d, "endpoint") ? "" : " without an endpoint (wait)");
        if (*chan && joined && (!cid || !strcmp(cid, chan))) {
            snprintf(vtoken, sizeof vtoken, "%s", uc_str(d, "token") ? uc_str(d, "token") : "");
            snprintf(vendpoint, sizeof vendpoint, "%s", uc_str(d, "endpoint") ? uc_str(d, "endpoint") : "");
            snprintf(vserver, sizeof vserver, "%s", uc_str(d, "guild_id") ? uc_str(d, "guild_id") : chan);
            maybe_start();
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    return 0;
}

/* ring the other side; slow (REST), so on its own thread */
static void *ring(void *arg) {
    char *path = arg;
    long st = dc_rest("POST", path, "{\"recipients\":null}");
    if (st >= 300 || st == 0) fprintf(stderr, "call: ring: HTTP %ld\n", st);
    free(path);
    return NULL;
}

static void *stop_ringing(void *arg) {
    char *path = arg, body[100];
    snprintf(body, sizeof body, "{\"recipients\":[\"%s\"]}", dc_me());
    dc_rest("POST", path, body);
    free(path);
    return NULL;
}

static void spawn(void *(*fn)(void *), const char *fmt, const char *id) {
    char *p = malloc(200);
    snprintf(p, 200, fmt, id);
    pthread_t t;
    if (pthread_create(&t, NULL, fn, p) == 0) pthread_detach(t);
    else free(p);
}

int dc_call_cmd(const char *cmd, yyjson_val *c) {
    if (!strcmp(cmd, "info") && uc_str(c, "chat")) {
        /* opening a chat: who is in its voice now (then the usual info) */
        pthread_mutex_lock(&mu);
        emit_here(uc_str(c, "chat"));
        pthread_mutex_unlock(&mu);
        return 0;
    }
    if (!strcmp(cmd, "call")) {
        const char *ch = uc_str(c, "chat");
        if (!ch) return 1;
        if (!*dc_me()) { uc_error("not connected to Discord yet"); return 1; }
        pthread_mutex_lock(&mu);
        if (*chan) {
            pthread_mutex_unlock(&mu);
            uc_error("already in a call");
            return 1;
        }
        snprintf(chan, sizeof chan, "%s", ch);
        dc_chat_guild(ch, vguild, sizeof vguild);
        bool going = is_ongoing(ch);
        incoming = false;
        joined = true;
        voice_state(chan);
        emit(*vguild || going ? "connecting" : "calling", NULL);
        pthread_mutex_unlock(&mu);
        /* a new DM call rings the others; a call going on or a server
           channel is just joined */
        if (!*vguild && !going) spawn(ring, "/channels/%s/call/ring", ch);
        return 1;
    }
    if (!strcmp(cmd, "answer")) {
        pthread_mutex_lock(&mu);
        if (*chan && incoming && !joined) {
            joined = true;
            voice_state(chan);
            emit("connecting", NULL);
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "hangup")) {
        pthread_mutex_lock(&mu);
        if (*chan) {
            if (joined) voice_state(NULL);
            else spawn(stop_ringing, "/channels/%s/call/stop-ringing", chan);
            finish("ended", joined ? NULL : "declined");
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "mute") || !strcmp(cmd, "deafen")) {
        bool on = yyjson_get_bool(yyjson_obj_get(c, "on"));
        pthread_mutex_lock(&mu);
        if (!strcmp(cmd, "mute")) {
            my_mute = on;
            if (engine_in) fprintf(engine_in, "{\"mute\":%s}\n", on ? "true" : "false");
        } else {
            my_deaf = on;
            if (engine_in) fprintf(engine_in, "{\"deaf\":%s}\n", on ? "true" : "false");
        }
        /* so the others see it */
        if (*chan && joined) voice_state(chan);
        if (*chan) emit(state, NULL);
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "watch") && uc_str(c, "user")) {
        /* watch someone's screen share in this call */
        pthread_mutex_lock(&mu);
        if (*chan && joined) {
            stop_watching(1);
            const char *u = uc_str(c, "user");
            if (*vguild) snprintf(stream_key, sizeof stream_key, "guild:%s:%s:%s", vguild, chan, u);
            else snprintf(stream_key, sizeof stream_key, "call:%s:%s", chan, u);
            snprintf(stream_user, sizeof stream_user, "%s", u);
            char j[300];
            snprintf(j, sizeof j, "{\"op\":20,\"d\":{\"stream_key\":\"%s\"}}", stream_key);
            dc_gw_send(j);
            fprintf(stderr, "call: asked to watch a screen\n");
            emit(state, NULL);
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "video")) {
        /* our camera: camera | test | off */
        const char *mode = uc_str(c, "mode") ? uc_str(c, "mode") : "off";
        pthread_mutex_lock(&mu);
        if (engine_in) {
            if (!strcmp(mode, "camera")) fputs("{\"camera\":true}\n", engine_in);
            else if (!strcmp(mode, "test")) fputs("{\"test_video\":true}\n", engine_in);
            else fputs("{\"camera\":false}\n", engine_in);
        } else {
            uc_error("video: join the call first");
        }
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "unwatch")) {
        pthread_mutex_lock(&mu);
        stop_watching(1);
        if (*chan) emit(state, NULL);
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "call_voice")) {
        pthread_mutex_lock(&mu);
        if (uc_str(c, "sample")) snprintf(voice_sample, sizeof voice_sample, "%s", uc_str(c, "sample"));
        const char *how = uc_str(c, "mode");
        if (how) snprintf(voice, sizeof voice, "%s", !strcmp(how, "off") || !strcmp(how, "mine") ? how : "noise");
        if (engine_in && how) fprintf(engine_in, "{\"voice\":\"%s\"}\n", voice);
        if (engine_in && yyjson_get_bool(yyjson_obj_get(c, "learn"))) fputs("{\"voice_learn\":true}\n", engine_in);
        pthread_mutex_unlock(&mu);
        return 1;
    }
    if (!strcmp(cmd, "call_devices")) {
        const char *i = uc_str(c, "input"), *o = uc_str(c, "output");
        pthread_mutex_lock(&mu);
        if (i) snprintf(in_dev, sizeof in_dev, "%s", i);
        if (o) snprintf(out_dev, sizeof out_dev, "%s", o);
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
        return 1;
    }
    return 0;
}

void dc_call_people_changed(const char *ch) {
    pthread_mutex_lock(&mu);
    emit_here(ch);
    if (*chan && !strcmp(ch, chan)) {
        static dc_person ps[64];
        int n = dc_voice_people(chan, ps, 64), other = 0;
        for (int i = 0; i < n; i++)
            if (strcmp(ps[i].id, dc_me())) other++;
        others = other;
        if (engine && others && !strcmp(state, "calling")) emit("active", NULL);
        else emit(state, NULL);
    }
    pthread_mutex_unlock(&mu);
}

void dc_call_quit(void) {
    pthread_mutex_lock(&mu);
    if (*chan) {
        if (joined) voice_state(NULL);
        finish("ended", NULL);
    }
    pthread_mutex_unlock(&mu);
}
