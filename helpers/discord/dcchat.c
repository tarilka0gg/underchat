/* Discord chats for uc-discord: the gateway (live events), REST (history,
 * sending, reading), files from Discord's CDN. Protocol: docs/PROTOCOL.md.
 *
 * Chats are channels: private ones (DMs, group DMs) and the text channels of
 * servers the account can see (permissions worked out from the roles). Chat
 * and file ids:
 *   chat     channel id
 *   u:<url>  an attachment / embed / sticker picture, as Discord gives it
 *   a:<user>/<hash>, g:<guild>/<hash>, c:<channel>/<hash>, e:<emoji id>
 *            avatars, server icons, group icons, custom emoji (CDN)
 */
#define _GNU_SOURCE
#include "dc.h"
#include <curl/curl.h>
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

/* ---- a small string map ---- */

typedef struct ent { char *key; void *val; struct ent *next; } ent;
typedef struct { ent **b; size_t nb, n; } map;

static unsigned long hs(const char *s) {
    unsigned long h = 1469598103934665603UL;
    while (*s) { h ^= (unsigned char)*s++; h *= 1099511628211UL; }
    return h;
}

static void *mget(map *m, const char *k) {
    if (!k || !m->nb) return NULL;
    for (ent *e = m->b[hs(k) % m->nb]; e; e = e->next)
        if (!strcmp(e->key, k)) return e->val;
    return NULL;
}

static void mput(map *m, const char *k, void *v) {
    if (m->n * 2 >= m->nb) {
        size_t nb = m->nb ? m->nb * 2 : 256;
        ent **b = calloc(nb, sizeof *b);
        for (size_t i = 0; i < m->nb; i++)
            for (ent *e = m->b[i], *nx; e; e = nx) {
                nx = e->next;
                size_t h = hs(e->key) % nb;
                e->next = b[h];
                b[h] = e;
            }
        free(m->b);
        m->b = b;
        m->nb = nb;
    }
    size_t h = hs(k) % m->nb;
    for (ent *e = m->b[h]; e; e = e->next)
        if (!strcmp(e->key, k)) { e->val = v; return; }
    ent *e = malloc(sizeof *e);
    e->key = strdup(k);
    e->val = v;
    e->next = m->b[h];
    m->b[h] = e;
    m->n++;
}

/* ---- state ---- */

/* tag: the @username; friend: on the friends list */
typedef struct { char id[24]; char *name, *avatar, *tag; int friend, bot, blocked; } user;
typedef struct {
    char id[24], owner[24];
    char *name, *icon, *description;
    map roles;      /* role id → uint64_t* permissions */
    map role_names; /* role id → name */
    char **my;      /* my roles here */
    int nmy, my_known;
    int level; /* what its owner set: 0 all messages, 1 mentions */
} guild;
typedef struct {
    char id[24], recipient[24], parent[24], cat[24];
    int type, visible, mentions, watched, pos;
    int in_voice; /* voice channels: people in it now */
    char members[400]; /* group DMs: the others' ids, comma-separated */
    int previewed;     /* its last message was fetched for the list */
    char *title, *topic, *photo;
    guild *g;
    uint64_t last, read;
} chan;
typedef struct { uint64_t read; int mentions; } readst;
/* the user's notification settings of a server ("" = DMs) or a channel.
 * level: 0 all, 1 mentions, 2 nothing, 3 as the one above it. */
typedef struct { int muted, level, no_everyone, no_roles; long long until; unsigned gen; } nset;

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static map users, guilds, chans, reads, by_recipient, emoji_names, fetching;
/* server categories: id → position (int*) */
static map catpos;
static map gsets, csets; /* nset by server and by channel or category */
static int dnd;          /* do not disturb is on */
/* "guild/user" ("/user" in DMs) → where they are in voice and how */
typedef struct { char chan[24], user[24]; int mic_off, sound_off, streaming, camera; } vstate;
static map voice_of;
/* the servers' own emoji, for the picker: id, name, moving or not */
typedef struct { char id[24], name[64]; int animated; } gemoji;
static gemoji *gemojis;
static size_t ngemojis;
static chan **chan_list;
static size_t nchan;
static char me[24], token[512], dir[4096];
static atomic_int gw_gen;

static char *sdup(const char *s) { return s ? strdup(s) : NULL; }
static void sset(char **dst, const char *s) {
    free(*dst);
    *dst = sdup(s);
}
static uint64_t u64(const char *s) { return s ? strtoull(s, NULL, 10) : 0; }
static yyjson_val *get(yyjson_val *o, const char *k) { return yyjson_obj_get(o, k); }

/* a snowflake's time, unix seconds */
static long long snow_time(uint64_t id) { return id ? (long long)((id >> 22) / 1000 + 1420070400ULL) : 0; }

static user *note_user(yyjson_val *u) {
    const char *id = uc_str(u, "id");
    if (!id) return NULL;
    user *x = mget(&users, id);
    if (!x) {
        x = calloc(1, sizeof *x);
        snprintf(x->id, sizeof x->id, "%s", id);
        mput(&users, id, x);
    }
    const char *g = uc_str(u, "global_name"), *n = uc_str(u, "username");
    if ((g && *g) || n) sset(&x->name, (g && *g) ? g : n);
    if (n) sset(&x->tag, n);
    if (yyjson_get_bool(get(u, "bot"))) x->bot = 1;
    if (get(u, "avatar")) sset(&x->avatar, uc_str(u, "avatar"));
    return x;
}

static const char *user_name(const char *id) {
    user *u = mget(&users, id);
    return u && u->name ? u->name : "someone";
}

/* ---- permissions: can this account see a server channel? ---- */

#define P_ADMIN (1ULL << 3)
#define P_VIEW (1ULL << 10)

static int can_see(guild *g, yyjson_val *overwrites) {
    if (!g->my_known || !strcmp(g->owner, me)) return 1;
    uint64_t *every = mget(&g->roles, g->id), p = every ? *every : 0;
    for (int i = 0; i < g->nmy; i++) {
        uint64_t *r = mget(&g->roles, g->my[i]);
        if (r) p |= *r;
    }
    if (p & P_ADMIN) return 1;
    uint64_t allow = 0, deny = 0;
    size_t i, n;
    yyjson_val *o;
    yyjson_arr_foreach(overwrites, i, n, o) {
        const char *id = uc_str(o, "id");
        if (id && !strcmp(id, g->id)) {
            p &= ~u64(uc_str(o, "deny"));
            p |= u64(uc_str(o, "allow"));
        }
    }
    yyjson_arr_foreach(overwrites, i, n, o) {
        const char *id = uc_str(o, "id");
        if (!id || !strcmp(id, g->id)) continue;
        for (int r = 0; r < g->nmy; r++)
            if (!strcmp(id, g->my[r])) {
                deny |= u64(uc_str(o, "deny"));
                allow |= u64(uc_str(o, "allow"));
            }
    }
    p = (p & ~deny) | allow;
    yyjson_arr_foreach(overwrites, i, n, o) {
        const char *id = uc_str(o, "id");
        if (id && !strcmp(id, me)) {
            p &= ~u64(uc_str(o, "deny"));
            p |= u64(uc_str(o, "allow"));
        }
    }
    return (p & P_VIEW) != 0;
}

/* ---- chats ---- */

static chan *note_chan(yyjson_val *c, guild *g) {
    const char *id = uc_str(c, "id");
    yyjson_val *t = get(c, "type");
    if (!id || !t) return NULL;
    int type = (int)yyjson_get_int(t);
    /* text, announcements, DMs, group DMs; threads (10-12) under their
       channel; forums (15, media 16) made of threads */
    int thread = type == 10 || type == 11 || type == 12, forum = type == 15 || type == 16;
    if (type == 4) {
        /* a category: only its place, for ordering its channels */
        int *p = mget(&catpos, id);
        if (!p) { p = malloc(sizeof *p); mput(&catpos, id, p); }
        *p = (int)yyjson_get_int(get(c, "position"));
        return NULL;
    }
    /* voice channels (2) too: they can be joined, and have a text chat */
    if (type != 0 && type != 5 && type != 1 && type != 3 && type != 2 && !thread && !forum) return NULL;
    chan *x = mget(&chans, id);
    if (!x) {
        x = calloc(1, sizeof *x);
        snprintf(x->id, sizeof x->id, "%s", id);
        mput(&chans, id, x);
        chan_list = realloc(chan_list, (nchan + 1) * sizeof *chan_list);
        chan_list[nchan++] = x;
        readst *r = mget(&reads, id);
        if (r) { x->read = r->read; x->mentions = r->mentions; }
    }
    x->type = type;
    x->g = g;
    if (uc_str(c, "last_message_id")) x->last = u64(uc_str(c, "last_message_id"));
    if (get(c, "topic")) sset(&x->topic, uc_str(c, "topic"));
    char title[512];
    if (thread) {
        /* seen when its channel is */
        const char *pid = uc_str(c, "parent_id");
        snprintf(x->parent, sizeof x->parent, "%s", pid ? pid : "");
        chan *pc = mget(&chans, x->parent);
        x->visible = pc ? pc->visible : 1;
        if (uc_str(c, "name")) sset(&x->title, uc_str(c, "name"));
        if (!x->title) sset(&x->title, "thread");
        if (g && g->icon) {
            snprintf(title, sizeof title, "g:%s/%s", g->id, g->icon);
            sset(&x->photo, title);
        }
    } else if (g) {
        x->visible = can_see(g, get(c, "permission_overwrites"));
        /* under its server, in the server's own order */
        snprintf(title, sizeof title, "%s%s", type == 2 ? "🔊 " : "#", uc_str(c, "name") ? uc_str(c, "name") : "?");
        sset(&x->title, title);
        x->pos = (int)yyjson_get_int(get(c, "position"));
        const char *cat = uc_str(c, "parent_id");
        snprintf(x->cat, sizeof x->cat, "%s", cat ? cat : "");
        if (g->icon) {
            snprintf(title, sizeof title, "g:%s/%s", g->id, g->icon);
            sset(&x->photo, title);
        }
    } else {
        x->visible = 1;
        /* recipients come as users or (deduplicated) as ids */
        yyjson_val *rs = get(c, "recipients"), *ids = get(c, "recipient_ids"), *r;
        size_t i, n;
        char names[400] = "";
        const char *first = NULL;
        yyjson_arr_foreach(rs, i, n, r) {
            note_user(r);
            if (!first) first = uc_str(r, "id");
        }
        yyjson_arr_foreach(ids, i, n, r) if (!first) first = yyjson_get_str(r);
        if (rs) yyjson_arr_foreach(rs, i, n, r) {
            const char *uid = uc_str(r, "id");
            if (uid) snprintf(names + strlen(names), sizeof names - strlen(names), "%s%s", *names ? ", " : "", user_name(uid));
        }
        if (ids) yyjson_arr_foreach(ids, i, n, r) {
            const char *uid = yyjson_get_str(r);
            if (uid) snprintf(names + strlen(names), sizeof names - strlen(names), "%s%s", *names ? ", " : "", user_name(uid));
        }
        const char *name = uc_str(c, "name");
        sset(&x->title, (name && *name) ? name : *names ? names : "?");
        /* who is in it, for @ */
        x->members[0] = 0;
        if (rs) yyjson_arr_foreach(rs, i, n, r) {
            const char *uid = uc_str(r, "id");
            if (uid) snprintf(x->members + strlen(x->members), sizeof x->members - strlen(x->members), "%s%s", *x->members ? "," : "", uid);
        }
        if (ids) yyjson_arr_foreach(ids, i, n, r) {
            const char *uid = yyjson_get_str(r);
            if (uid) snprintf(x->members + strlen(x->members), sizeof x->members - strlen(x->members), "%s%s", *x->members ? "," : "", uid);
        }
        if (type == 1 && first) {
            snprintf(x->recipient, sizeof x->recipient, "%s", first);
            mput(&by_recipient, first, x);
            user *u = mget(&users, first);
            if (u && u->avatar) {
                snprintf(title, sizeof title, "a:%s/%s", first, u->avatar);
                sset(&x->photo, title);
            }
        } else if (uc_str(c, "icon")) {
            snprintf(title, sizeof title, "c:%s/%s", id, uc_str(c, "icon"));
            sset(&x->photo, title);
        }
    }
    return x;
}

static int unread_of(chan *c) {
    if (c->mentions) return c->mentions;
    return c->last > c->read ? 1 : 0;
}

/* A server as one row ("g<id>"): its channels sit under it. Newest message
 * of any channel sorts it; unread = channels with something new. */
static void emit_guild(guild *g) {
    if (!g) return;
    uint64_t last = 0;
    int unread = 0, any = 0;
    for (size_t k = 0; k < nchan; k++) {
        chan *c = chan_list[k];
        if (c->g != g || *c->parent || !c->visible) continue;
        any = 1;
        if (c->last > last) last = c->last;
        unread += unread_of(c);
    }
    if (!any) return;
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    char id[32], photo[128];
    snprintf(id, sizeof id, "g%s", g->id);
    yyjson_mut_obj_add_str(d, o, "ev", "chat");
    yyjson_mut_obj_add_strcpy(d, o, "id", id);
    yyjson_mut_obj_add_strcpy(d, o, "title", g->name ? g->name : "server");
    yyjson_mut_obj_add_int(d, o, "order", last ? snow_time(last) : 1);
    yyjson_mut_obj_add_int(d, o, "unread", unread);
    yyjson_mut_obj_add_bool(d, o, "forum", true);
    /* servers go in the list's channels section */
    yyjson_mut_obj_add_bool(d, o, "channel", true);
    if (g->icon) {
        snprintf(photo, sizeof photo, "g:%s/%s", g->id, g->icon);
        yyjson_mut_obj_add_strcpy(d, o, "photo", photo);
    }
    uc_emit_doc(d);
}

/* a chat event; `last` (a message event) is the newest message when known */
static void emit_chat(chan *c, yyjson_mut_doc *last) {
    if (!c->visible) return;
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "chat");
    yyjson_mut_obj_add_strcpy(d, o, "id", c->id);
    if (c->type == 2 && c->in_voice > 0) {
        char t[600];
        snprintf(t, sizeof t, "%s · %d in voice", c->title ? c->title : "?", c->in_voice);
        yyjson_mut_obj_add_strcpy(d, o, "title", t);
    } else {
        yyjson_mut_obj_add_strcpy(d, o, "title", c->title ? c->title : "?");
    }
    if (c->type == 2) yyjson_mut_obj_add_bool(d, o, "voice", true);
    long long order = c->last ? snow_time(c->last) : 1;
    char gp[32];
    if (c->g && !*c->parent) {
        /* a server channel: under the server, uncategorised first, then
           by category and place */
        int *cp = *c->cat ? mget(&catpos, c->cat) : NULL;
        /* voice channels after the text ones of their category, as Discord shows them */
        order = 2000000000LL - ((long long)(cp ? *cp + 1 : 0) * 100000 + c->pos + (c->type == 2 ? 50000 : 0));
        snprintf(gp, sizeof gp, "g%s", c->g->id);
        yyjson_mut_obj_add_strcpy(d, o, "parent", gp);
        if (c->type == 0 || c->type == 5) yyjson_mut_obj_add_bool(d, o, "threads", true);
    }
    yyjson_mut_obj_add_int(d, o, "order", order);
    yyjson_mut_obj_add_int(d, o, "unread", unread_of(c));
    if (c->photo) yyjson_mut_obj_add_strcpy(d, o, "photo", c->photo);
    if (*c->parent) yyjson_mut_obj_add_strcpy(d, o, "parent", c->parent);
    if (c->type == 15 || c->type == 16) yyjson_mut_obj_add_bool(d, o, "forum", true);
    yyjson_mut_val *l = NULL;
    if (last) {
        l = yyjson_mut_val_mut_copy(d, yyjson_mut_doc_get_root(last));
        yyjson_mut_obj_remove_key(l, "ev");
        yyjson_mut_obj_remove_key(l, "chat");
    } else if (c->last) {
        l = yyjson_mut_obj(d);
        char id[24];
        snprintf(id, sizeof id, "%" PRIu64, c->last);
        yyjson_mut_obj_add_strcpy(d, l, "id", id);
        yyjson_mut_obj_add_int(d, l, "time", snow_time(c->last));
        yyjson_mut_obj_add_str(d, l, "text", "");
    }
    if (l) yyjson_mut_obj_add_val(d, o, "last", l);
    uc_emit_doc(d);
}

/* ---- messages ---- */

static void add(char **s, size_t *n, size_t *cap, const char *t, size_t tn) {
    if (*n + tn + 1 > *cap) {
        *cap = (*n + tn + 1) * 2;
        *s = realloc(*s, *cap);
    }
    memcpy(*s + *n, t, tn);
    *n += tn;
    (*s)[*n] = 0;
}

/* <@id> → @name, <#id> → #channel, <:name:id> → :name:, <@&id> → @role */
static char *clean(const char *in, guild *g) {
    size_t n = 0, cap = strlen(in) + 16;
    char *s = malloc(cap);
    *s = 0;
    for (const char *p = in; *p;) {
        if (*p == '<') {
            const char *e = strchr(p, '>');
            if (e && e - p < 80) {
                char tag[96];
                snprintf(tag, sizeof tag, "%.*s", (int)(e - p - 1), p + 1);
                char out[300] = "";
                if (tag[0] == '@' && tag[1] == '&') {
                    const char *rn = g ? mget(&g->role_names, tag + 2) : NULL;
                    snprintf(out, sizeof out, "@%s", rn ? rn : "role");
                } else if (tag[0] == '@') {
                    snprintf(out, sizeof out, "@%s", user_name(tag + 1 + (tag[1] == '!')));
                } else if (tag[0] == '#') {
                    chan *c = mget(&chans, tag + 1);
                    const char *t = c && c->title ? c->title : "#channel";
                    snprintf(out, sizeof out, "%.*s", (int)(strstr(t, " · ") ? strstr(t, " · ") - t : (long)strlen(t)), t);
                } else if (tag[0] == ':' || (tag[0] == 'a' && tag[1] == ':')) {
                    const char *nm = tag + (tag[0] == 'a' ? 2 : 1), *c2 = strchr(nm, ':');
                    if (c2) snprintf(out, sizeof out, ":%.*s:", (int)(c2 - nm), nm);
                }
                if (*out) {
                    add(&s, &n, &cap, out, strlen(out));
                    p = e + 1;
                    continue;
                }
            }
        }
        add(&s, &n, &cap, p, 1);
        p++;
    }
    return s;
}

static const char *system_text(int type) {
    switch (type) {
    case 1: return "added someone to the group";
    case 2: return "left the group";
    case 3: return "[call]";
    case 4: return "changed the group name";
    case 5: return "changed the group picture";
    case 6: return "pinned a message";
    case 7: return "joined the server";
    case 8: case 9: case 10: case 11: return "boosted the server";
    case 18: return "started a thread";
    default: return "";
    }
}

/* Discord's ISO time ("2026-12-21T13:04:05.123+00:00") as Unix seconds */
static long long iso_time(const char *s) {
    struct tm t = {0};
    if (!s || sscanf(s, "%d-%d-%dT%d:%d:%d", &t.tm_year, &t.tm_mon, &t.tm_mday, &t.tm_hour, &t.tm_min, &t.tm_sec) != 6) return 0;
    t.tm_year -= 1900;
    t.tm_mon -= 1;
    return (long long)timegm(&t);
}

/* A call message in words: going on, missed, unanswered, or how long. */
static void call_text(yyjson_val *m, const char *author, char *out, size_t cap, int *going) {
    yyjson_val *call = get(m, "call"), *ended = get(call, "ended_timestamp"), *x;
    size_t i, n, people = 0;
    int me_in = 0;
    yyjson_arr_foreach(get(call, "participants"), i, n, x) {
        people++;
        if (yyjson_get_str(x) && !strcmp(yyjson_get_str(x), me)) me_in = 1;
    }
    *going = !ended || yyjson_is_null(ended);
    if (*going) {
        snprintf(out, cap, "📞 call going on — c joins");
        return;
    }
    long long secs = iso_time(yyjson_get_str(ended)) - snow_time(u64(uc_str(m, "id")));
    int mine = author && !strcmp(author, me);
    if (people <= 1 && mine) snprintf(out, cap, "📞 call · no answer");
    else if (!me_in) snprintf(out, cap, "📞 missed call");
    else if (secs < 60) snprintf(out, cap, "📞 call · %lld s", secs < 0 ? 0 : secs);
    else if (secs < 3600) snprintf(out, cap, "📞 call · %lld min", secs / 60);
    else snprintf(out, cap, "📞 call · %lld h %lld min", secs / 3600, secs / 60 % 60);
}

/* where a file id is fetched from and kept; 0 when it is none of ours */
static int file_place(const char *file, char *url, size_t ucap, char *path, size_t pcap) {
    char ext[8] = ".png";
    if (!strncmp(file, "u:", 2)) {
        snprintf(url, ucap, "%s", file + 2);
        /* the extension from the path */
        const char *q = strchr(url, '?'), *end = q ? q : url + strlen(url), *dot = end;
        while (dot > url && *dot != '.' && *dot != '/') dot--;
        if (*dot == '.' && end - dot <= 5) snprintf(ext, sizeof ext, "%.*s", (int)(end - dot), dot);
        else snprintf(ext, sizeof ext, ".bin");
        if (strstr(url, "format=jpeg")) snprintf(ext, sizeof ext, ".jpg");
    } else if (!strncmp(file, "a:", 2)) {
        snprintf(url, ucap, "https://cdn.discordapp.com/avatars/%s.png?size=256", file + 2);
    } else if (!strncmp(file, "g:", 2)) {
        snprintf(url, ucap, "https://cdn.discordapp.com/icons/%s.png?size=256", file + 2);
    } else if (!strncmp(file, "c:", 2)) {
        snprintf(url, ucap, "https://cdn.discordapp.com/channel-icons/%s.png?size=256", file + 2);
    } else if (!strncmp(file, "e:", 2)) {
        snprintf(url, ucap, "https://cdn.discordapp.com/emojis/%s.png?size=96", file + 2);
    } else {
        return 0;
    }
    snprintf(path, pcap, "%s/files/%016lx%s", dir, hs(file), ext);
    return 1;
}

/* "path" on m when the file is on disk */
static void add_path(yyjson_mut_doc *d, yyjson_mut_val *m, const char *file) {
    char url[2200], path[4400];
    struct stat sb;
    if (file_place(file, url, sizeof url, path, sizeof path) && stat(path, &sb) == 0 && sb.st_size > 0) yyjson_mut_obj_add_strcpy(d, m, "path", path);
}

static void put_media(yyjson_mut_doc *d, yyjson_mut_val *o, const char *kind, const char *file, long w, long h) {
    yyjson_mut_val *m = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, m, "kind", kind);
    yyjson_mut_obj_add_strcpy(d, m, "file", file);
    yyjson_mut_obj_add_int(d, m, "w", w > 0 ? w : 320);
    yyjson_mut_obj_add_int(d, m, "h", h > 0 ? h : 240);
    add_path(d, m, file);
    yyjson_mut_obj_add_val(d, o, "media", m);
}

static yyjson_mut_doc *msg_doc(yyjson_val *m, const char *chat_id, int context);

/* A message as a `message` event (and the one it answers, aside). Call
 * with mu held. */
static yyjson_mut_doc *msg_doc(yyjson_val *m, const char *chat_id, int context) {
    const char *id = uc_str(m, "id");
    const char *chat = uc_str(m, "channel_id") ? uc_str(m, "channel_id") : chat_id;
    if (!id || !chat) return NULL;
    chan *c = mget(&chans, chat);
    guild *g = c ? c->g : NULL;
    yyjson_val *author = get(m, "author");
    user *u = note_user(author);
    const char *uid = uc_str(author, "id");
    yyjson_val *mentions = get(m, "mentions"), *x;
    size_t i, n;
    yyjson_arr_foreach(mentions, i, n, x) note_user(x);

    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "message");
    yyjson_mut_obj_add_strcpy(d, o, "chat", chat);
    yyjson_mut_obj_add_strcpy(d, o, "id", id);
    const char *nick = uc_str(get(m, "member"), "nick");
    yyjson_mut_obj_add_strcpy(d, o, "from", nick ? nick : u && u->name ? u->name : "someone");
    if (uid) yyjson_mut_obj_add_strcpy(d, o, "sender", uid);
    /* no delivery marks: Discord never says whether a message was read */
    yyjson_mut_obj_add_bool(d, o, "mine", uid && !strcmp(uid, me));
    yyjson_mut_obj_add_int(d, o, "time", snow_time(u64(id)));
    if (context) yyjson_mut_obj_add_bool(d, o, "context", true);
    if (u && u->avatar && uid) {
        char a[128];
        snprintf(a, sizeof a, "a:%s/%s", uid, u->avatar);
        yyjson_mut_obj_add_strcpy(d, o, "avatar", a);
    }
    yyjson_val *ed = get(m, "edited_timestamp");
    if (ed && !yyjson_is_null(ed)) yyjson_mut_obj_add_bool(d, o, "edited", true);

    /* the text, then what it carries */
    /* a forward: its words and pictures are in the snapshot of the
       original; where it came from, the channel it names when we know it */
    yyjson_val *src = m;
    yyjson_val *snap = get(yyjson_arr_get(get(m, "message_snapshots"), 0), "message");
    if (snap && (int)yyjson_get_int(get(get(m, "message_reference"), "type")) == 1) {
        src = snap;
        char from[300] = "";
        const char *fch = uc_str(get(m, "message_reference"), "channel_id");
        chan *fc = fch ? mget(&chans, fch) : NULL;
        if (fc && fc->title) snprintf(from, sizeof from, "%s%s%s", fc->title, fc->g && fc->g->name ? " · " : "", fc->g && fc->g->name ? fc->g->name : "");
        yyjson_mut_obj_add_strcpy(d, o, "forwarded", from);
        if (fc && fc->photo) yyjson_mut_obj_add_strcpy(d, o, "forwarded_avatar", fc->photo);
    }
    char *text = clean(uc_str(src, "content") ? uc_str(src, "content") : "", g);
    size_t tn = strlen(text), cap = tn + 1;
    int type = (int)yyjson_get_int(get(m, "type"));
    if (type == 3) {
        char ct[120];
        int going = 0;
        call_text(m, uid, ct, sizeof ct, &going);
        add(&text, &tn, &cap, ct, strlen(ct));
        if (going) yyjson_mut_obj_add_bool(d, o, "in_call", true);
    } else if (!*text && type != 0 && type != 19) {
        const char *st = system_text(type);
        add(&text, &tn, &cap, st, strlen(st));
    }
    /* a poll: question, answers with their counts */
    yyjson_val *poll = get(m, "poll");
    if (poll) {
        yyjson_mut_val *x = yyjson_mut_obj(d), *opts = yyjson_mut_arr(d);
        yyjson_mut_obj_add_strcpy(d, x, "question", uc_str(get(poll, "question"), "text") ? uc_str(get(poll, "question"), "text") : "");
        yyjson_val *res = get(poll, "results"), *a, *cnt;
        long total = 0;
        size_t i2, n2, i3, n3;
        yyjson_arr_foreach(get(res, "answer_counts"), i3, n3, cnt) total += (long)yyjson_get_int(get(cnt, "count"));
        yyjson_arr_foreach(get(poll, "answers"), i2, n2, a) {
            char aid[24];
            snprintf(aid, sizeof aid, "%lld", (long long)yyjson_get_int(get(a, "answer_id")));
            long votes = 0;
            int mine = 0;
            yyjson_arr_foreach(get(res, "answer_counts"), i3, n3, cnt) if (yyjson_get_int(get(cnt, "id")) == yyjson_get_int(get(a, "answer_id"))) {
                votes = (long)yyjson_get_int(get(cnt, "count"));
                mine = yyjson_get_bool(get(cnt, "me_voted"));
            }
            yyjson_val *pm = get(a, "poll_media");
            char text[600];
            const char *em = uc_str(get(pm, "emoji"), "name");
            snprintf(text, sizeof text, "%s%s%s", em ? em : "", em ? " " : "", uc_str(pm, "text") ? uc_str(pm, "text") : "");
            yyjson_mut_val *y = yyjson_mut_obj(d);
            yyjson_mut_obj_add_strcpy(d, y, "id", aid);
            yyjson_mut_obj_add_strcpy(d, y, "text", text);
            yyjson_mut_obj_add_int(d, y, "votes", votes);
            yyjson_mut_obj_add_int(d, y, "percent", total ? votes * 100 / total : 0);
            yyjson_mut_obj_add_bool(d, y, "mine", mine);
            yyjson_mut_arr_append(opts, y);
        }
        yyjson_mut_obj_add_val(d, x, "options", opts);
        yyjson_mut_obj_add_int(d, x, "total", total);
        yyjson_mut_obj_add_bool(d, x, "multiple", yyjson_get_bool(get(poll, "allow_multiselect")));
        yyjson_mut_obj_add_bool(d, x, "closed", yyjson_get_bool(get(res, "is_finalized")));
        yyjson_mut_obj_add_val(d, o, "poll", x);
    }
    /* a bot's buttons: rows of {text, kind (callback | url | other), data, app} */
    yyjson_val *comps = get(m, "components");
    if (yyjson_arr_size(comps)) {
        yyjson_mut_val *rows = yyjson_mut_arr(d);
        const char *app = uc_str(m, "application_id") ? uc_str(m, "application_id") : uid;
        size_t ri, rn, bi, bn;
        yyjson_val *row, *b;
        yyjson_arr_foreach(comps, ri, rn, row) {
            if (yyjson_get_int(get(row, "type")) != 1) continue;
            yyjson_mut_val *r = yyjson_mut_arr(d);
            yyjson_arr_foreach(get(row, "components"), bi, bn, b) {
                int bt = (int)yyjson_get_int(get(b, "type")), style = (int)yyjson_get_int(get(b, "style"));
                const char *label = uc_str(b, "label"), *em = uc_str(get(b, "emoji"), "name");
                char text[300];
                snprintf(text, sizeof text, "%s%s%s", em ? em : "", em && label ? " " : "", label ? label : (bt == 3 ? (uc_str(b, "placeholder") ? uc_str(b, "placeholder") : "choose…") : ""));
                yyjson_mut_val *x = yyjson_mut_obj(d);
                yyjson_mut_obj_add_strcpy(d, x, "text", text);
                if (bt == 2 && style == 5) {
                    yyjson_mut_obj_add_str(d, x, "kind", "url");
                    yyjson_mut_obj_add_strcpy(d, x, "data", uc_str(b, "url") ? uc_str(b, "url") : "");
                } else if (bt == 2 && uc_str(b, "custom_id") && !yyjson_get_bool(get(b, "disabled"))) {
                    yyjson_mut_obj_add_str(d, x, "kind", "callback");
                    yyjson_mut_obj_add_strcpy(d, x, "data", uc_str(b, "custom_id"));
                    if (app) yyjson_mut_obj_add_strcpy(d, x, "app", app);
                } else {
                    yyjson_mut_obj_add_str(d, x, "kind", "other");
                    yyjson_mut_obj_add_str(d, x, "data", "");
                }
                yyjson_mut_arr_append(r, x);
            }
            yyjson_mut_arr_append(rows, r);
        }
        yyjson_mut_obj_add_val(d, o, "buttons", rows);
    }
    int have_media = 0;
    yyjson_arr_foreach(get(src, "attachments"), i, n, x) {
        const char *ct = uc_str(x, "content_type"), *url = uc_str(x, "url"), *name = uc_str(x, "filename");
        long w = (long)yyjson_get_int(get(x, "width")), h = (long)yyjson_get_int(get(x, "height"));
        char f[2200];
        if (!have_media && url && ct && !strncmp(ct, "image/", 6)) {
            snprintf(f, sizeof f, "u:%s", url);
            put_media(d, o, "photo", f, w, h);
            have_media = 1;
        } else if (!have_media && url && ct && !strncmp(ct, "video/", 6) && uc_str(x, "proxy_url")) {
            /* a still from Discord's media proxy; the whole video to play */
            const char *pu = uc_str(x, "proxy_url");
            snprintf(f, sizeof f, "u:%s%sformat=jpeg", pu, strchr(pu, '?') ? "&" : "?");
            put_media(d, o, "video", f, w, h);
            yyjson_mut_val *md = yyjson_mut_obj_get(o, "media"), *play = yyjson_mut_obj(d);
            snprintf(f, sizeof f, "u:%s", url);
            yyjson_mut_obj_add_strcpy(d, play, "file", f);
            yyjson_mut_obj_add_int(d, play, "duration", 0);
            yyjson_mut_obj_add_int(d, play, "size", yyjson_get_int(get(x, "size")));
            add_path(d, play, f);
            yyjson_mut_obj_add_val(d, md, "play", play);
            have_media = 1;
        } else {
            char l[300];
            snprintf(l, sizeof l, "%s[file %s]", tn ? "\n" : "", name ? name : "");
            add(&text, &tn, &cap, l, strlen(l));
        }
    }
    yyjson_arr_foreach(get(src, "sticker_items"), i, n, x) {
        const char *sid = uc_str(x, "id"), *name = uc_str(x, "name");
        int fmt = (int)yyjson_get_int(get(x, "format_type"));
        if (!have_media && sid && fmt != 3) {
            char f[200];
            snprintf(f, sizeof f, "u:https://media.discordapp.net/stickers/%s.%s?size=160", sid, fmt == 4 ? "gif" : "png");
            put_media(d, o, "sticker", f, 160, 160);
            have_media = 1;
        } else {
            char l[200];
            snprintf(l, sizeof l, "%s[sticker %s]", tn ? "\n" : "", name ? name : "");
            add(&text, &tn, &cap, l, strlen(l));
        }
    }
    yyjson_arr_foreach(get(src, "embeds"), i, n, x) {
        const char *et = uc_str(x, "type"), *eurl = uc_str(x, "url");
        yyjson_val *th = get(x, "thumbnail"), *vid = get(x, "video"), *img = get(x, "image");
        const char *thumb = uc_str(th, "proxy_url") ? uc_str(th, "proxy_url") : uc_str(th, "url");
        char f[2200];
        if (!have_media && et && !strcmp(et, "gifv") && thumb) {
            /* Tenor/Giphy GIFs: a still and the mp4 */
            snprintf(f, sizeof f, "u:%s", thumb);
            put_media(d, o, "gif", f, (long)yyjson_get_int(get(th, "width")), (long)yyjson_get_int(get(th, "height")));
            const char *vu = uc_str(vid, "proxy_url") ? uc_str(vid, "proxy_url") : uc_str(vid, "url");
            if (vu) {
                yyjson_mut_val *md = yyjson_mut_obj_get(o, "media"), *an = yyjson_mut_obj(d);
                snprintf(f, sizeof f, "u:%s", vu);
                yyjson_mut_obj_add_strcpy(d, an, "file", f);
                yyjson_mut_obj_add_str(d, an, "format", "mp4");
                add_path(d, an, f);
                yyjson_mut_obj_add_val(d, md, "anim", an);
            }
            have_media = 1;
            /* the link alone is the GIF: no text */
            if (eurl && !strcmp(text, eurl)) { text[0] = 0; tn = 0; }
        } else if (!have_media && et && !strcmp(et, "image") && thumb) {
            snprintf(f, sizeof f, "u:%s", thumb);
            put_media(d, o, "photo", f, (long)yyjson_get_int(get(th, "width")), (long)yyjson_get_int(get(th, "height")));
            have_media = 1;
            if (eurl && !strcmp(text, eurl)) { text[0] = 0; tn = 0; }
        } else if (!tn) {
            const char *title = uc_str(x, "title"), *desc = uc_str(x, "description");
            char l[1200];
            snprintf(l, sizeof l, "%s%s%s", title ? title : "", title && desc ? "\n" : "", desc ? desc : "");
            add(&text, &tn, &cap, l, strlen(l));
            if (!have_media && (img || th)) {
                const char *iu = img ? (uc_str(img, "proxy_url") ? uc_str(img, "proxy_url") : uc_str(img, "url")) : thumb;
                yyjson_val *dim = img ? img : th;
                if (iu) {
                    snprintf(f, sizeof f, "u:%s", iu);
                    put_media(d, o, "photo", f, (long)yyjson_get_int(get(dim, "width")), (long)yyjson_get_int(get(dim, "height")));
                    have_media = 1;
                }
            }
        }
    }
    yyjson_mut_obj_add_strcpy(d, o, "text", text);
    free(text);

    /* reactions */
    yyjson_val *rs = get(m, "reactions");
    if (rs) {
        yyjson_mut_val *arr = yyjson_mut_arr(d);
        yyjson_arr_foreach(rs, i, n, x) {
            yyjson_val *e = get(x, "emoji");
            const char *eid = uc_str(e, "id"), *en = uc_str(e, "name");
            char em[64];
            if (eid) {
                snprintf(em, sizeof em, "custom:%s", eid);
                if (en) mput(&emoji_names, eid, strdup(en));
            } else {
                snprintf(em, sizeof em, "%s", en ? en : "?");
            }
            yyjson_mut_val *r = yyjson_mut_obj(d);
            yyjson_mut_obj_add_strcpy(d, r, "emoji", em);
            yyjson_mut_obj_add_int(d, r, "count", yyjson_get_int(get(x, "count")));
            yyjson_mut_obj_add_bool(d, r, "mine", yyjson_get_bool(get(x, "me")));
            yyjson_mut_arr_append(arr, r);
        }
        yyjson_mut_obj_add_val(d, o, "reactions", arr);
    }

    /* an answer: which message, and that message aside */
    yyjson_val *ref = get(m, "message_reference");
    if (type == 19 && uc_str(ref, "message_id")) {
        yyjson_mut_obj_add_strcpy(d, o, "reply_to", uc_str(ref, "message_id"));
        yyjson_val *rm = get(m, "referenced_message");
        if (rm && yyjson_is_obj(rm) && !context) {
            yyjson_mut_doc *cd = msg_doc(rm, chat, 1);
            if (cd) uc_emit_doc(cd);
        }
    }
    return d;
}

/* id: of the command it answers, for `for` (NULL = none) */
static void emit_msg_for(yyjson_val *m, const char *chat, int context, const char *id) {
    pthread_mutex_lock(&mu);
    yyjson_mut_doc *d = msg_doc(m, chat, context);
    pthread_mutex_unlock(&mu);
    if (d && id) yyjson_mut_obj_add_strcpy(d, yyjson_mut_doc_get_root(d), "for", id);
    if (d) uc_emit_doc(d);
}

static void emit_msg(yyjson_val *m, const char *chat, int context) { emit_msg_for(m, chat, context, NULL); }

/* ---- REST ---- */

/* method + path (under API); JSON body or NULL; the answer in b */
static long rest(const char *method, const char *path, const char *json, buf *b) {
    long status = 0;
    for (int tries = 0; tries < 4; tries++) {
        free(b->p);
        b->p = NULL;
        b->n = 0;
        CURL *c = curl_easy_init();
        if (!c) return 0;
        char url[2048], auth[600];
        snprintf(url, sizeof url, "%s%s", API, path);
        snprintf(auth, sizeof auth, "Authorization: %s", token);
        struct curl_slist *h = curl_slist_append(NULL, auth);
        if (json) h = curl_slist_append(h, "Content-Type: application/json");
        curl_easy_setopt(c, CURLOPT_URL, url);
        curl_easy_setopt(c, CURLOPT_HTTPHEADER, h);
        curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
        curl_easy_setopt(c, CURLOPT_ACCEPT_ENCODING, "");
        curl_easy_setopt(c, CURLOPT_TIMEOUT, 30L);
        curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, on_body);
        curl_easy_setopt(c, CURLOPT_WRITEDATA, b);
        if (strcmp(method, "GET")) curl_easy_setopt(c, CURLOPT_CUSTOMREQUEST, method);
        if (json) curl_easy_setopt(c, CURLOPT_POSTFIELDS, json);
        else if (!strcmp(method, "PUT") || !strcmp(method, "POST")) {
            curl_easy_setopt(c, CURLOPT_POSTFIELDS, "");
            curl_easy_setopt(c, CURLOPT_POSTFIELDSIZE, 0L);
        }
        CURLcode rc = curl_easy_perform(c);
        curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &status);
        curl_slist_free_all(h);
        curl_easy_cleanup(c);
        if (rc != CURLE_OK) {
            fprintf(stderr, "%s %s: %s\n", method, path, curl_easy_strerror(rc));
            status = 0;
            sleep(1);
            continue;
        }
        if (status != 429) break;
        /* too fast: wait as told */
        yyjson_doc *r = yyjson_read(b->p ? b->p : "", b->n, 0);
        double wait = yyjson_get_num(get(yyjson_doc_get_root(r), "retry_after"));
        yyjson_doc_free(r);
        if (wait <= 0 || wait > 30) wait = 2;
        fprintf(stderr, "%s %s: rate limited, %.1f s\n", method, path, wait);
        usleep((useconds_t)(wait * 1e6));
    }
    if (status >= 300) fprintf(stderr, "%s %s: HTTP %ld: %.200s\n", method, path, status, b->p ? b->p : "");
    return status;
}

/* Discord's own words for a failure */
/* (id: of the command that failed) */
static void rest_error_for(const char *id, const char *what, long status, buf *b) {
    yyjson_doc *r = yyjson_read(b->p ? b->p : "", b->n, 0);
    const char *m = uc_str(yyjson_doc_get_root(r), "message");
    if (status == 0) uc_error_for(id, "%s: can't reach Discord", what);
    else uc_error_for(id, "%s: %s", what, m ? m : "Discord refused");
    yyjson_doc_free(r);
}

static void rest_error(const char *what, long status, buf *b) { rest_error_for(NULL, what, status, b); }

/* side: "before", "after" or "around" message `ref` (NULL: the newest) */
static void cmd_history(const char *chat, const char *side, const char *ref, int limit, const char *id) {
    char path[200];
    if (limit <= 0 || limit > 100) limit = 50;
    snprintf(path, sizeof path, "/channels/%s/messages?limit=%d%s%s", chat, limit, ref ? "&" : "", ref ? side : "");
    if (ref) snprintf(path + strlen(path), sizeof path - strlen(path), "=%s", ref);
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, chat);
    if (c) c->watched = 1;
    pthread_mutex_unlock(&mu);
    buf b = {0};
    long st = rest("GET", path, NULL, &b);
    if (st == 200) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        size_t i, n;
        yyjson_val *m;
        yyjson_arr_foreach(yyjson_doc_get_root(r), i, n, m) emit_msg_for(m, chat, 0, id);
        yyjson_doc_free(r);
    } else if (st == 403) {
        uc_error_for(id, "you can't read this channel");
    } else {
        rest_error_for(id, "history", st, &b);
    }
    free(b.p);
    uc_emit("history_done", "chat", chat, id ? "for" : NULL, id, NULL);
}

/* ---- find ----
 * People by name from what is known here; what people wrote and their files
 * (more) with Discord's own search, a server or chat at a time. */

static int has_words(const char *s, const char *lower) {
    if (!s) return 0;
    /* (letters beyond ASCII match as they are written) */
    return strcasestr(s, lower) != NULL;
}

static void find_people(const char *query, const char *id) {
    if (*query == '@') query++;
    int got = 0;
    pthread_mutex_lock(&mu);
    /* friends first, then others there is a chat with */
    for (int friends = 1; friends >= 0; friends--)
        for (size_t b = 0; b < users.nb && got < 20; b++)
            for (ent *e = users.b[b]; e && got < 20; e = e->next) {
                user *u = e->val;
                chan *dm = mget(&by_recipient, u->id);
                if (u->friend != friends || (!u->friend && !dm) || !strcmp(u->id, me) || (!has_words(u->name, query) && !has_words(u->tag, query))) continue;
                got++;
                yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
                yyjson_mut_val *o = yyjson_mut_obj(d);
                yyjson_mut_doc_set_root(d, o);
                char t[300];
                yyjson_mut_obj_add_str(d, o, "ev", "found");
                yyjson_mut_obj_add_strcpy(d, o, "for", id);
                yyjson_mut_obj_add_str(d, o, "kind", u->bot ? "bot" : "person");
                /* no chat with them yet: open_person makes it */
                if (dm) yyjson_mut_obj_add_strcpy(d, o, "chat", dm->id);
                else yyjson_mut_obj_add_strcpy(d, o, "user", u->id);
                yyjson_mut_obj_add_strcpy(d, o, "title", u->name ? u->name : "?");
                snprintf(t, sizeof t, "%s%s%s", u->tag ? "@" : "", u->tag ? u->tag : "", u->friend ? " · friend" : "");
                yyjson_mut_obj_add_strcpy(d, o, "sub", t);
                if (u->avatar) {
                    snprintf(t, sizeof t, "a:%s/%s", u->id, u->avatar);
                    yyjson_mut_obj_add_strcpy(d, o, "photo", t);
                }
                uc_emit_doc(d);
            }
    pthread_mutex_unlock(&mu);
}

/* where to search: a server ("g<id>") or a chat, the newest first */
typedef struct { char id[32]; uint64_t last; } place;
static int newer_place(const void *a, const void *b) {
    uint64_t x = ((const place *)a)->last, y = ((const place *)b)->last;
    return x < y ? 1 : x > y ? -1 : 0;
}

#define FIND_SERVERS 8
#define FIND_CHATS 6
static atomic_uint find_turn; /* a newer find ends the one before */

/* the matches in one place; false when Discord doesn't answer */
static int find_in(const char *where, const char *param, const char *words, const char *kind, const char *id) {
    char path[1600];
    snprintf(path, sizeof path, "/%s/%s/messages/search?%s=%s", *where == 'g' ? "guilds" : "channels", *where == 'g' ? where + 1 : where, param, words);
    buf b = {0};
    long st = rest("GET", path, NULL, &b);
    yyjson_doc *r = st == 200 ? yyjson_read(b.p, b.n, 0) : NULL;
    size_t i, n, j, k;
    yyjson_val *hit, *m;
    /* each hit is a list: the message, maybe with those around it */
    yyjson_arr_foreach(get(yyjson_doc_get_root(r), "messages"), i, n, hit) yyjson_arr_foreach(hit, j, k, m) {
        const char *cid = uc_str(m, "channel_id");
        if (!cid || (k > 1 && !yyjson_get_bool(get(m, "hit")))) continue;
        pthread_mutex_lock(&mu);
        yyjson_mut_doc *d = msg_doc(m, cid, 1);
        chan *c = mget(&chans, cid);
        char title[600] = "";
        if (c) snprintf(title, sizeof title, "%s%s%s", c->title ? c->title : "", c->g && c->g->name ? " · " : "", c->g && c->g->name ? c->g->name : "");
        char photo[200] = "";
        if (c && c->photo) snprintf(photo, sizeof photo, "%s", c->photo);
        pthread_mutex_unlock(&mu);
        if (!d) continue;
        yyjson_mut_val *o = yyjson_mut_doc_get_root(d);
        yyjson_mut_obj_remove_key(o, "context");
        yyjson_mut_obj_add_strcpy(d, o, "for", id);
        yyjson_mut_obj_add_str(d, o, "in", kind);
        yyjson_mut_obj_add_strcpy(d, o, "chat_title", title);
        if (*photo) yyjson_mut_obj_add_strcpy(d, o, "chat_photo", photo);
        uc_emit_doc(d);
    }
    yyjson_doc_free(r);
    free(b.p);
    return st == 200;
}

static void cmd_find(const char *query, int more, const char *id) {
    unsigned turn = atomic_fetch_add(&find_turn, 1) + 1;
    if (!more) {
        find_people(query, id);
        uc_emit("find_done", "for", id, NULL);
        return;
    }
    char *words = curl_easy_escape(NULL, query, 0);
    if (!words || strlen(words) > 1200) {
        curl_free(words);
        uc_emit("find_done", "for", id, "note", "too long to search for", NULL);
        return;
    }
    size_t np = 0, servers = 0, chats = 0, missed = 0;
    pthread_mutex_lock(&mu);
    place *ps = calloc(nchan + 1, sizeof *ps);
    for (size_t k = 0; ps && k < nchan; k++) {
        chan *c = chan_list[k];
        if (!c->visible || !c->last) continue;
        char at[32];
        snprintf(at, sizeof at, "%s%s", c->g ? "g" : "", c->g ? c->g->id : c->id);
        size_t p = 0;
        while (p < np && strcmp(ps[p].id, at)) p++;
        if (p == np) snprintf(ps[np++].id, sizeof ps[p].id, "%s", at);
        if (c->last > ps[p].last) ps[p].last = c->last;
    }
    pthread_mutex_unlock(&mu);
    if (np) qsort(ps, np, sizeof *ps, newer_place);
    for (size_t p = 0; p < np && atomic_load(&find_turn) == turn; p++) {
        size_t *count = *ps[p].id == 'g' ? &servers : &chats;
        if (*count >= (count == &servers ? FIND_SERVERS : FIND_CHATS)) continue;
        ++*count;
        /* (one after the other: Discord allows few searches at a time) */
        int ok = find_in(ps[p].id, "content", words, "messages", id);
        if (ok && atomic_load(&find_turn) == turn) ok = find_in(ps[p].id, "attachment_filename", words, "files", id);
        missed += !ok;
    }
    free(ps);
    curl_free(words);
    char note[200];
    snprintf(note, sizeof note, "Discord: searched the %zu newest servers and %zu newest chats", servers, chats);
    if (missed) snprintf(note + strlen(note), sizeof note - strlen(note), " (%zu didn't answer)", missed);
    uc_emit("find_done", "for", id, "note", note, NULL);
}

/* the chat with a person, made when there is none */
static void cmd_open_person(const char *uid, const char *id) {
    char body[80];
    snprintf(body, sizeof body, "{\"recipient_id\":\"%.24s\"}", uid);
    buf b = {0};
    long st = strspn(uid, "0123456789") == strlen(uid) ? rest("POST", "/users/@me/channels", body, &b) : 400;
    if (st == 200) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        pthread_mutex_lock(&mu);
        chan *c = note_chan(yyjson_doc_get_root(r), NULL);
        char cid[24] = "";
        if (c) {
            snprintf(cid, sizeof cid, "%s", c->id);
            emit_chat(c, NULL);
        }
        pthread_mutex_unlock(&mu);
        yyjson_doc_free(r);
        if (*cid) uc_emit("opened", "chat", cid, id ? "for" : NULL, id, NULL);
    } else {
        rest_error_for(id, "can't open that chat", st, &b);
    }
    free(b.p);
}

/* one message (users can't ask for it alone: the one around it) */
static yyjson_doc *fetch_one(const char *chat, const char *msg, yyjson_val **out) {
    char path[200];
    snprintf(path, sizeof path, "/channels/%s/messages?around=%s&limit=1", chat, msg);
    buf b = {0};
    *out = NULL;
    yyjson_doc *r = NULL;
    if (rest("GET", path, NULL, &b) == 200) {
        r = yyjson_read(b.p, b.n, 0);
        size_t i, n;
        yyjson_val *m;
        yyjson_arr_foreach(yyjson_doc_get_root(r), i, n, m) {
            const char *id = uc_str(m, "id");
            if (id && !strcmp(id, msg)) *out = m;
        }
    }
    free(b.p);
    return r;
}

static void cmd_get(const char *chat, const char *msg, int context) {
    yyjson_val *m;
    yyjson_doc *r = fetch_one(chat, msg, &m);
    if (m) emit_msg(m, chat, context);
    yyjson_doc_free(r);
}

static char *nonce(void) {
    static atomic_ullong n;
    char *s = malloc(32);
    snprintf(s, 32, "%llu", (unsigned long long)((uint64_t)time(NULL) * 1000 - 1420070400000ULL) << 22 | (atomic_fetch_add(&n, 1) & 0x3fffff));
    return s;
}

static void cmd_send(const char *chat, const char *text, const char *reply_to, const char *id) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "content", text ? text : "");
    char *nc = nonce();
    yyjson_mut_obj_add_strcpy(d, o, "nonce", nc);
    free(nc);
    if (reply_to) {
        yyjson_mut_val *r = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, r, "message_id", reply_to);
        yyjson_mut_obj_add_val(d, o, "message_reference", r);
    }
    char *body = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    char path[100];
    snprintf(path, sizeof path, "/channels/%s/messages", chat);
    buf b = {0};
    long st = rest("POST", path, body, &b);
    free(body);
    if (st == 200) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        emit_msg(yyjson_doc_get_root(r), chat, 0);
        const char *mid = uc_str(yyjson_doc_get_root(r), "id");
        if (id && mid) uc_emit("sent", "for", id, "chat", chat, "message", mid, NULL);
        yyjson_doc_free(r);
    } else {
        rest_error_for(id, "not sent", st, &b);
    }
    free(b.p);
}

static void cmd_send_file(const char *chat, const char *file, const char *caption, const char *reply_to, const char *id) {
    /* (curl would leave the file out and post the caption alone) */
    if (!file || access(file, R_OK)) {
        uc_error_for(id, "file not sent: can't read %s", file ? file : "it");
        return;
    }
    CURL *c = curl_easy_init();
    if (!c) {
        uc_error_for(id, "file not sent");
        return;
    }
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "content", caption ? caption : "");
    char *nc = nonce();
    yyjson_mut_obj_add_strcpy(d, o, "nonce", nc);
    free(nc);
    if (reply_to) {
        yyjson_mut_val *r = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, r, "message_id", reply_to);
        yyjson_mut_obj_add_val(d, o, "message_reference", r);
    }
    char *payload = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    curl_mime *mime = curl_mime_init(c);
    curl_mimepart *p = curl_mime_addpart(mime);
    curl_mime_name(p, "payload_json");
    curl_mime_data(p, payload, CURL_ZERO_TERMINATED);
    curl_mime_type(p, "application/json");
    p = curl_mime_addpart(mime);
    curl_mime_name(p, "files[0]");
    curl_mime_filedata(p, file);
    char url[200], auth[600];
    snprintf(url, sizeof url, "%s/channels/%s/messages", API, chat);
    snprintf(auth, sizeof auth, "Authorization: %s", token);
    struct curl_slist *h = curl_slist_append(NULL, auth);
    buf b = {0};
    curl_easy_setopt(c, CURLOPT_URL, url);
    curl_easy_setopt(c, CURLOPT_HTTPHEADER, h);
    curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
    curl_easy_setopt(c, CURLOPT_MIMEPOST, mime);
    curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, on_body);
    curl_easy_setopt(c, CURLOPT_WRITEDATA, &b);
    curl_easy_setopt(c, CURLOPT_TIMEOUT, 300L);
    CURLcode rc = curl_easy_perform(c);
    long st = 0;
    curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &st);
    curl_mime_free(mime);
    curl_slist_free_all(h);
    curl_easy_cleanup(c);
    free(payload);
    if (rc == CURLE_OK && st == 200) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        emit_msg(yyjson_doc_get_root(r), chat, 0);
        const char *mid = uc_str(yyjson_doc_get_root(r), "id");
        if (id && mid) uc_emit("sent", "for", id, "chat", chat, "message", mid, NULL);
        yyjson_doc_free(r);
    } else {
        rest_error_for(id, "file not sent", rc == CURLE_OK ? st : 0, &b);
    }
    free(b.p);
}

static void cmd_read(const char *chat, const char *msg) {
    char path[200];
    snprintf(path, sizeof path, "/channels/%s/messages/%s/ack", chat, msg);
    buf b = {0};
    long st = rest("POST", path, "{\"token\":null}", &b);
    free(b.p);
    if (st != 200) return;
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, chat);
    if (c) {
        uint64_t id = u64(msg);
        if (id > c->read) c->read = id;
        c->mentions = 0;
        emit_chat(c, NULL);
        emit_guild(c->g);
    }
    pthread_mutex_unlock(&mu);
}

static void cmd_edit(const char *chat, const char *msg, const char *text) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "content", text ? text : "");
    char *body = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    char path[200];
    snprintf(path, sizeof path, "/channels/%s/messages/%s", chat, msg);
    buf b = {0};
    long st = rest("PATCH", path, body, &b);
    free(body);
    if (st == 200) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        emit_msg(yyjson_doc_get_root(r), chat, 0);
        yyjson_doc_free(r);
    } else {
        rest_error("not changed", st, &b);
    }
    free(b.p);
}

static void emit_deleted(const char *chat, const char *msg) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "deleted");
    yyjson_mut_obj_add_strcpy(d, o, "chat", chat);
    yyjson_mut_val *ids = yyjson_mut_arr(d);
    yyjson_mut_arr_add_strcpy(d, ids, msg);
    yyjson_mut_obj_add_val(d, o, "ids", ids);
    uc_emit_doc(d);
}

static void cmd_delete(const char *chat, const char *msg) {
    char path[200];
    snprintf(path, sizeof path, "/channels/%s/messages/%s", chat, msg);
    buf b = {0};
    long st = rest("DELETE", path, NULL, &b);
    if (st == 204 || st == 200) emit_deleted(chat, msg);
    else rest_error("not deleted", st, &b);
    free(b.p);
}

static void cmd_react(const char *chat, const char *msg, const char *emoji, int on) {
    char em[200];
    if (!strncmp(emoji, "custom:", 7)) {
        pthread_mutex_lock(&mu);
        const char *name = mget(&emoji_names, emoji + 7);
        snprintf(em, sizeof em, "%s:%s", name ? name : "_", emoji + 7);
        pthread_mutex_unlock(&mu);
    } else {
        snprintf(em, sizeof em, "%s", emoji);
    }
    char *enc = curl_easy_escape(NULL, em, 0);
    char path[400];
    snprintf(path, sizeof path, "/channels/%s/messages/%s/reactions/%s/@me", chat, msg, enc);
    curl_free(enc);
    buf b = {0};
    long st = rest(on ? "PUT" : "DELETE", path, NULL, &b);
    if (st != 204 && st != 200) rest_error("reaction", st, &b);
    free(b.p);
    cmd_get(chat, msg, 0);
}

/* A channel's threads (a forum's posts): chat events under it, then
 * topics_done. Active ones first, then recently archived. */
static void cmd_topics(const char *chat) {
    if (chat[0] == 'g') {
        /* a server: its channels (already sent; again for this window) */
        pthread_mutex_lock(&mu);
        for (size_t k = 0; k < nchan; k++)
            if (chan_list[k]->g && !*chan_list[k]->parent && !strcmp(chan_list[k]->g->id, chat + 1)) emit_chat(chan_list[k], NULL);
        pthread_mutex_unlock(&mu);
        uc_emit("topics_done", "chat", chat, NULL);
        return;
    }
    pthread_mutex_lock(&mu);
    chan *pc = mget(&chans, chat);
    guild *g = pc ? pc->g : NULL;
    if (pc) pc->watched = 1;
    /* the ones already known */
    for (size_t k = 0; k < nchan; k++)
        if (!strcmp(chan_list[k]->parent, chat)) emit_chat(chan_list[k], NULL);
    pthread_mutex_unlock(&mu);
    const char *paths[] = {"/channels/%s/threads/search?archived=false&sort_by=last_message_time&sort_order=desc&limit=25",
                           "/channels/%s/threads/search?archived=true&sort_by=last_message_time&sort_order=desc&limit=25",
                           "/channels/%s/threads/archived/public?limit=25"};
    int found = 0;
    for (int p = 0; p < 3; p++) {
        if (p == 2 && found) break;
        char path[300];
        snprintf(path, sizeof path, paths[p], chat);
        buf b = {0};
        if (rest("GET", path, NULL, &b) == 200) {
            yyjson_doc *r = yyjson_read(b.p, b.n, 0);
            size_t i, n;
            yyjson_val *x;
            pthread_mutex_lock(&mu);
            yyjson_arr_foreach(get(yyjson_doc_get_root(r), "threads"), i, n, x) {
                chan *c = note_chan(x, g);
                if (c) { emit_chat(c, NULL); found++; }
            }
            pthread_mutex_unlock(&mu);
            yyjson_doc_free(r);
        }
        free(b.p);
    }
    uc_emit("topics_done", "chat", chat, NULL);
}

static void cmd_info(const char *chat) {
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, chat);
    char text[2000] = "";
    if (c && c->topic) snprintf(text, sizeof text, "%s", c->topic);
    else if (c && c->g && c->g->description) snprintf(text, sizeof text, "%s", c->g->description);
    pthread_mutex_unlock(&mu);
    uc_emit("info", "chat", chat, "text", text, NULL);
}

static void cmd_reaction_choices(const char *msg) {
    static const char *common[] = {"👍", "❤️", "😂", "😮", "😢", "🔥", "🎉", "👀", "✅", "🙏", "💀", "😭"};
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "reaction_choices");
    yyjson_mut_obj_add_strcpy(d, o, "for", msg);
    yyjson_mut_val *arr = yyjson_mut_arr(d);
    for (size_t i = 0; i < sizeof common / sizeof *common; i++) yyjson_mut_arr_add_str(d, arr, common[i]);
    yyjson_mut_obj_add_val(d, o, "emojis", arr);
    uc_emit_doc(d);
}

static void cmd_custom_emoji(const char *ids) {
    char *copy = strdup(ids), *save = NULL;
    for (char *id = strtok_r(copy, ",", &save); id; id = strtok_r(NULL, ",", &save)) {
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *o = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, o);
        yyjson_mut_obj_add_str(d, o, "ev", "custom_emoji");
        yyjson_mut_obj_add_strcpy(d, o, "id", id);
        char f[64];
        snprintf(f, sizeof f, "e:%s", id);
        put_media(d, o, "sticker", f, 96, 96);
        uc_emit_doc(d);
    }
    free(copy);
}

/* ---- files ---- */

static void cmd_download(const char *file) {
    char url[2200], path[4400], tmp[4500];
    if (!file_place(file, url, sizeof url, path, sizeof path)) return;
    struct stat sb;
    if (stat(path, &sb) == 0 && sb.st_size > 0) {
        uc_emit("file", "file", file, "path", path, NULL);
        return;
    }
    pthread_mutex_lock(&mu);
    int busy = mget(&fetching, file) != NULL;
    if (!busy) mput(&fetching, file, (void *)1);
    pthread_mutex_unlock(&mu);
    if (busy) return;
    snprintf(tmp, sizeof tmp, "%s.part", path);
    FILE *f = fopen(tmp, "wb");
    int ok = 0;
    if (f) {
        CURL *c = curl_easy_init();
        curl_easy_setopt(c, CURLOPT_URL, url);
        curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
        curl_easy_setopt(c, CURLOPT_WRITEDATA, f);
        curl_easy_setopt(c, CURLOPT_FOLLOWLOCATION, 1L);
        curl_easy_setopt(c, CURLOPT_TIMEOUT, 600L);
        curl_easy_setopt(c, CURLOPT_FAILONERROR, 1L);
        CURLcode rc = curl_easy_perform(c);
        curl_easy_cleanup(c);
        ok = fclose(f) == 0 && rc == CURLE_OK;
        if (!ok) fprintf(stderr, "download %.120s: %s\n", file, curl_easy_strerror(rc));
    }
    if (ok && rename(tmp, path) == 0) uc_emit("file", "file", file, "path", path, NULL);
    else unlink(tmp);
    pthread_mutex_lock(&mu);
    mput(&fetching, file, NULL);
    pthread_mutex_unlock(&mu);
}

/* ---- commands run off the reading thread, a few at a time ---- */

static pthread_mutex_t slots_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t slots_cv = PTHREAD_COND_INITIALIZER;
static int slots = 6;
/* texts go out in the order they were written, one at a time: whose turn it
 * is, and the number the next one gets (given by the reading thread) */
static unsigned long turn, next_turn;
typedef struct { char *json; int text; unsigned long turn; } job_t;

/* The people picked with @ ([{"text":"@Nick","id"}], in order) as Discord
 * mentions: each text becomes <@id>. A new string. */
static char *with_mentions(const char *text, yyjson_val *mentions) {
    size_t cap = strlen(text ? text : "") * 2 + 64 * (yyjson_arr_size(mentions) + 1), n = 0;
    char *out = malloc(cap);
    const char *from = text ? text : "";
    size_t i, k;
    yyjson_val *m;
    yyjson_arr_foreach(mentions, i, k, m) {
        const char *t = uc_str(m, "text"), *id = uc_str(m, "id");
        if (!t || !*t || !id) continue;
        const char *at = strstr(from, t);
        if (!at) continue;
        n += (size_t)snprintf(out + n, cap - n, "%.*s<@%s>", (int)(at - from), from, id);
        from = at + strlen(t);
    }
    snprintf(out + n, cap - n, "%s", from);
    return out;
}

/* ---- @: who can be mentioned here ---- */

/* the newest member search per server: its chat and words, for the answer */
static char want_guild[24], want_chat[64], want_query[128];

static void emit_people(const char *chat, const char *query, yyjson_val *members, const char *one_user) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d), *arr = yyjson_mut_arr(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "members");
    yyjson_mut_obj_add_strcpy(d, e, "chat", chat);
    yyjson_mut_obj_add_strcpy(d, e, "query", query);
    size_t i, n;
    yyjson_val *m;
    pthread_mutex_lock(&mu);
    yyjson_arr_foreach(members, i, n, m) {
        yyjson_val *u = get(m, "user");
        note_user(u);
        const char *uid = uc_str(u, "id");
        if (!uid) continue;
        yyjson_mut_val *p = yyjson_mut_obj(d);
        const char *nick = uc_str(m, "nick");
        yyjson_mut_obj_add_strcpy(d, p, "id", uid);
        yyjson_mut_obj_add_strcpy(d, p, "name", nick ? nick : user_name(uid));
        if (uc_str(u, "username")) yyjson_mut_obj_add_strcpy(d, p, "username", uc_str(u, "username"));
        if (uc_str(u, "avatar")) {
            char a[160];
            snprintf(a, sizeof a, "a:%s/%s", uid, uc_str(u, "avatar"));
            yyjson_mut_obj_add_strcpy(d, p, "avatar", a);
        }
        yyjson_mut_arr_append(arr, p);
    }
    if (one_user) {
        yyjson_mut_val *p = yyjson_mut_obj(d);
        user *u = mget(&users, one_user);
        yyjson_mut_obj_add_strcpy(d, p, "id", one_user);
        yyjson_mut_obj_add_strcpy(d, p, "name", user_name(one_user));
        if (u && u->avatar) {
            char a[160];
            snprintf(a, sizeof a, "a:%s/%s", one_user, u->avatar);
            yyjson_mut_obj_add_strcpy(d, p, "avatar", a);
        }
        yyjson_mut_arr_append(arr, p);
    }
    pthread_mutex_unlock(&mu);
    yyjson_mut_obj_add_val(d, e, "people", arr);
    uc_emit_doc(d);
}

/* a group DM's members matching query: a members event */
static void emit_group_dm(const char *chat, const char *query, const char *ids) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d), *arr = yyjson_mut_arr(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "members");
    yyjson_mut_obj_add_strcpy(d, e, "chat", chat);
    yyjson_mut_obj_add_strcpy(d, e, "query", query);
    char list[400];
    snprintf(list, sizeof list, "%s", ids);
    pthread_mutex_lock(&mu);
    for (char *save, *uid = strtok_r(list, ",", &save); uid; uid = strtok_r(NULL, ",", &save)) {
        const char *name = user_name(uid);
        if (*query && !strcasestr(name, query)) continue;
        yyjson_mut_val *p = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, p, "id", uid);
        yyjson_mut_obj_add_strcpy(d, p, "name", name);
        user *u = mget(&users, uid);
        if (u && u->avatar) {
            char a[160];
            snprintf(a, sizeof a, "a:%s/%s", uid, u->avatar);
            yyjson_mut_obj_add_strcpy(d, p, "avatar", a);
        }
        yyjson_mut_arr_append(arr, p);
    }
    pthread_mutex_unlock(&mu);
    yyjson_mut_obj_add_val(d, e, "people", arr);
    uc_emit_doc(d);
}

static void cmd_members(const char *chat, const char *query) {
    char gid[24] = "", rec[24] = "", group[400] = "";
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, chat);
    if (c && c->g) snprintf(gid, sizeof gid, "%s", c->g->id);
    else if (c && c->type == 3) snprintf(group, sizeof group, "%s", c->members);
    else if (c) snprintf(rec, sizeof rec, "%s", c->recipient);
    pthread_mutex_unlock(&mu);
    if (*group) {
        emit_group_dm(chat, query, group);
        return;
    }
    if (!*gid) {
        /* a DM: the person in it */
        emit_people(chat, query, NULL, *rec ? rec : NULL);
        return;
    }
    snprintf(want_guild, sizeof want_guild, "%s", gid);
    snprintf(want_chat, sizeof want_chat, "%s", chat);
    snprintf(want_query, sizeof want_query, "%s", query);
    /* the gateway's member search, as Discord's own @ list asks */
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d), *dd = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_int(d, o, "op", 8);
    yyjson_mut_obj_add_strcpy(d, dd, "guild_id", gid);
    yyjson_mut_obj_add_strcpy(d, dd, "query", query);
    yyjson_mut_obj_add_int(d, dd, "limit", 10);
    yyjson_mut_obj_add_bool(d, dd, "presences", false);
    yyjson_mut_obj_add_val(d, o, "d", dd);
    char *j = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    dc_gw_send(j);
    free(j);
}

/* vote: answer ids (none = take the vote back), then the poll again */
static void cmd_vote(const char *chat, const char *msg, yyjson_val *options) {
    char path[200], body[600];
    int n = snprintf(body, sizeof body, "{\"answer_ids\":[");
    size_t i, k;
    yyjson_val *v;
    yyjson_arr_foreach(options, i, k, v) if (yyjson_get_str(v)) n += snprintf(body + n, sizeof body - n, "%s\"%s\"", i ? "," : "", yyjson_get_str(v));
    snprintf(body + n, sizeof body - n, "]}");
    snprintf(path, sizeof path, "/channels/%s/polls/%s/answers/@me", chat, msg);
    buf b = {0};
    long st = rest("PUT", path, body, &b);
    if (st >= 300 || st == 0) rest_error("vote", st, &b);
    free(b.p);
    cmd_get(chat, msg, 0);
}

/* ---- the picker: GIFs (Tenor, as Discord's own picker) and server emoji ---- */

/* a page of GIFs from Discord's GIF search ([] of {url, src, preview, width, height}) */
static void emit_gifs(const char *title, yyjson_val *list) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d), *items = yyjson_mut_arr(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "stickers");
    yyjson_mut_obj_add_str(d, e, "section", "gifs");
    yyjson_mut_obj_add_strcpy(d, e, "title", title);
    size_t i, n;
    yyjson_val *x;
    yyjson_arr_foreach(list, i, n, x) {
        const char *url = uc_str(x, "url"), *src = uc_str(x, "src"), *pre = uc_str(x, "preview");
        if (!url || !src || !pre) continue;
        char send[1200], still[1200], moving[1200];
        snprintf(send, sizeof send, "gif:%s", url);
        snprintf(still, sizeof still, "u:%s", pre);
        snprintf(moving, sizeof moving, "u:%s", src);
        long w = (long)yyjson_get_int(get(x, "width")), h = (long)yyjson_get_int(get(x, "height"));
        yyjson_mut_val *it = yyjson_mut_obj(d), *m = yyjson_mut_obj(d), *an = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, it, "send", send);
        yyjson_mut_obj_add_str(d, it, "kind", "gif");
        yyjson_mut_obj_add_int(d, it, "w", w);
        yyjson_mut_obj_add_int(d, it, "h", h);
        yyjson_mut_obj_add_str(d, m, "kind", "gif");
        yyjson_mut_obj_add_strcpy(d, m, "file", still);
        yyjson_mut_obj_add_int(d, m, "w", w);
        yyjson_mut_obj_add_int(d, m, "h", h);
        yyjson_mut_obj_add_strcpy(d, an, "file", moving);
        yyjson_mut_obj_add_str(d, an, "format", "mp4");
        yyjson_mut_obj_add_val(d, m, "anim", an);
        yyjson_mut_obj_add_val(d, it, "media", m);
        yyjson_mut_arr_append(items, it);
    }
    yyjson_mut_obj_add_val(d, e, "items", items);
    uc_emit_doc(d);
}

static void cmd_gifs(const char *query) {
    char path[600];
    if (query && *query) {
        char *q = curl_easy_escape(NULL, query, 0);
        snprintf(path, sizeof path, "/gifs/search?q=%s&media_format=mp4&provider=tenor&locale=en-US", q ? q : "");
        curl_free(q);
    } else {
        snprintf(path, sizeof path, "/gifs/trending-gifs?media_format=mp4&provider=tenor&locale=en-US");
    }
    buf b = {0};
    long st = rest("GET", path, NULL, &b);
    if (st == 200) {
        yyjson_doc *doc = yyjson_read(b.p, b.n, 0);
        char title[200];
        snprintf(title, sizeof title, query && *query ? "GIFs: %s" : "GIFs", query ? query : "");
        emit_gifs(title, yyjson_doc_get_root(doc));
        yyjson_doc_free(doc);
    } else {
        rest_error("GIFs", st, &b);
    }
    free(b.p);
}

/* the servers' emoji as a picker page: picking one puts <:name:id> in the line */
static void emit_server_emoji(void) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d), *items = yyjson_mut_arr(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "stickers");
    yyjson_mut_obj_add_str(d, e, "section", "server_emoji");
    yyjson_mut_obj_add_str(d, e, "title", "server emoji");
    pthread_mutex_lock(&mu);
    for (size_t k = 0; k < ngemojis; k++) {
        gemoji *g = &gemojis[k];
        char send[200], file[200];
        snprintf(send, sizeof send, "text:<%s:%s:%s>", g->animated ? "a" : "", g->name, g->id);
        snprintf(file, sizeof file, "u:https://cdn.discordapp.com/emojis/%s.%s?size=96", g->id, g->animated ? "gif" : "png");
        yyjson_mut_val *it = yyjson_mut_obj(d), *m = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, it, "send", send);
        yyjson_mut_obj_add_str(d, it, "kind", "sticker");
        yyjson_mut_obj_add_strcpy(d, it, "emoji", g->name);
        yyjson_mut_obj_add_str(d, m, "kind", "sticker");
        yyjson_mut_obj_add_strcpy(d, m, "file", file);
        yyjson_mut_obj_add_int(d, m, "w", 96);
        yyjson_mut_obj_add_int(d, m, "h", 96);
        yyjson_mut_obj_add_val(d, it, "media", m);
        yyjson_mut_arr_append(items, it);
    }
    pthread_mutex_unlock(&mu);
    yyjson_mut_obj_add_val(d, e, "items", items);
    uc_emit_doc(d);
}

/* ---- the list's preview lines: Discord gives only the last message's id ---- */

/* fetch the last message of each chat (ids comma-separated) and show it in
 * the list; spaced out, Discord limits how fast */
static void cmd_previews(const char *ids) {
    char *list = strdup(ids ? ids : "");
    for (char *save, *id = strtok_r(list, ",", &save); id; id = strtok_r(NULL, ",", &save)) {
        pthread_mutex_lock(&mu);
        chan *c = mget(&chans, id);
        int want = c && !c->previewed && c->last;
        if (c) c->previewed = 1;
        pthread_mutex_unlock(&mu);
        if (!want) continue;
        char path[120];
        snprintf(path, sizeof path, "/channels/%s/messages?limit=1", id);
        buf b = {0};
        long st = rest("GET", path, NULL, &b);
        if (st == 200) {
            yyjson_doc *doc = yyjson_read(b.p, b.n, 0);
            yyjson_val *m = yyjson_arr_get(yyjson_doc_get_root(doc), 0);
            if (m) {
                pthread_mutex_lock(&mu);
                yyjson_mut_doc *md = msg_doc(m, id, 0);
                chan *cc = mget(&chans, id);
                if (cc && md) emit_chat(cc, md);
                if (md) yyjson_mut_doc_free(md);
                pthread_mutex_unlock(&mu);
            }
            yyjson_doc_free(doc);
        }
        free(b.p);
        usleep(300000);
    }
    free(list);
}

/* after READY: the newest DMs' previews, in the background */
static void *preview_dms(void *arg) {
    (void)arg;
    char ids[30 * 25] = "";
    pthread_mutex_lock(&mu);
    /* the 30 newest DMs and group DMs */
    chan *best[30] = {0};
    for (size_t k = 0; k < nchan; k++) {
        chan *c = chan_list[k];
        if (c->g || (c->type != 1 && c->type != 3) || !c->last) continue;
        for (int i = 0; i < 30; i++)
            if (!best[i] || best[i]->last < c->last) {
                memmove(&best[i + 1], &best[i], (29 - i) * sizeof *best);
                best[i] = c;
                break;
            }
    }
    for (int i = 0; i < 30 && best[i]; i++) snprintf(ids + strlen(ids), sizeof ids - strlen(ids), "%s%s", *ids ? "," : "", best[i]->id);
    pthread_mutex_unlock(&mu);
    cmd_previews(ids);
    return NULL;
}

static void cmd_press(const char *chat, const char *msg, const char *custom_id, const char *app);

static void *job(void *arg) {
    job_t j = *(job_t *)arg;
    free(arg);
    yyjson_doc *doc = yyjson_read(j.json, strlen(j.json), 0);
    free(j.json);
    yyjson_val *c = yyjson_doc_get_root(doc);
    const char *cmd = uc_str(c, "cmd"), *chat = uc_str(c, "chat"), *msg = uc_str(c, "message");
    pthread_mutex_lock(&slots_mu);
    while (slots == 0 || (j.text && turn != j.turn)) pthread_cond_wait(&slots_cv, &slots_mu);
    slots--;
    pthread_mutex_unlock(&slots_mu);
    if (!strcmp(cmd, "history") && chat)
    {
        const char *side = uc_str(c, "around") ? "around" : uc_str(c, "after") ? "after" : "before";
        cmd_history(chat, side, uc_str(c, side), (int)yyjson_get_int(get(c, "limit")), uc_str(c, "id"));
    }
    else if (!strcmp(cmd, "find") && uc_str(c, "query") && uc_str(c, "id"))
        cmd_find(uc_str(c, "query"), yyjson_get_bool(get(c, "more")), uc_str(c, "id"));
    else if (!strcmp(cmd, "open_person") && uc_str(c, "user"))
        cmd_open_person(uc_str(c, "user"), uc_str(c, "id"));
    else if (!strcmp(cmd, "send") && chat) {
        char *text = with_mentions(uc_str(c, "text"), get(c, "mentions"));
        cmd_send(chat, text, uc_str(c, "reply_to"), uc_str(c, "id"));
        free(text);
    }
    else if (!strcmp(cmd, "send_file") && chat && uc_str(c, "path"))
        cmd_send_file(chat, uc_str(c, "path"), uc_str(c, "caption"), uc_str(c, "reply_to"), uc_str(c, "id"));
    else if (!strcmp(cmd, "read") && chat && msg)
        cmd_read(chat, msg);
    else if (!strcmp(cmd, "get") && chat && msg)
        cmd_get(chat, msg, 1);
    else if (!strcmp(cmd, "edit") && chat && msg)
        cmd_edit(chat, msg, uc_str(c, "text") ? uc_str(c, "text") : uc_str(c, "caption"));
    else if (!strcmp(cmd, "delete") && chat && msg)
        cmd_delete(chat, msg);
    else if (!strcmp(cmd, "react") && chat && msg && uc_str(c, "emoji"))
        cmd_react(chat, msg, uc_str(c, "emoji"), !get(c, "on") || yyjson_get_bool(get(c, "on")));
    else if (!strcmp(cmd, "download") && uc_str(c, "file"))
        cmd_download(uc_str(c, "file"));
    else if (!strcmp(cmd, "topics") && chat)
        cmd_topics(chat);
    else if (!strcmp(cmd, "press") && chat && msg && uc_str(c, "data"))
        cmd_press(chat, msg, uc_str(c, "data"), uc_str(c, "app"));
    else if (!strcmp(cmd, "previews"))
        cmd_previews(uc_str(c, "chats"));
    else if (!strcmp(cmd, "vote") && chat && msg)
        cmd_vote(chat, msg, get(c, "options"));
    else if (!strcmp(cmd, "stickers")) {
        emit_server_emoji();
        cmd_gifs(NULL);
    } else if (!strcmp(cmd, "gif_search"))
        cmd_gifs(uc_str(c, "query"));
    else if (!strcmp(cmd, "send_gif") && chat && uc_str(c, "file") && !strncmp(uc_str(c, "file"), "gif:", 4))
        /* a GIF goes as its Tenor link: Discord shows it as a GIF */
        cmd_send(chat, uc_str(c, "file") + 4, uc_str(c, "reply_to"), NULL);
    pthread_mutex_lock(&slots_mu);
    slots++;
    if (j.text) turn++;
    pthread_cond_broadcast(&slots_cv);
    pthread_mutex_unlock(&slots_mu);
    yyjson_doc_free(doc);
    return NULL;
}

const char *dc_me(void) { return me; }
const char *dc_dir(void) { return dir; }

void dc_chat_title(const char *id, char *out, size_t cap) {
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, id);
    snprintf(out, cap, "%s", c && c->title ? c->title : "");
    pthread_mutex_unlock(&mu);
}

void dc_chat_guild(const char *id, char *out, size_t cap) {
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, id);
    snprintf(out, cap, "%s", c && c->g && c->type == 2 ? c->g->id : "");
    pthread_mutex_unlock(&mu);
}

long dc_rest(const char *method, const char *path, const char *json) {
    buf b = {0};
    long st = rest(method, path, json, &b);
    free(b.p);
    return st;
}

/* gateway messages from other threads, sent by the gateway loop */
static pthread_mutex_t gwq_mu = PTHREAD_MUTEX_INITIALIZER;
static char *gwq[16];
static int ngwq;
/* ends the gateway loop's wait: something to send, or to stop */
static int gw_wake = -1;

static void wake_gw(void) {
    uint64_t one = 1;
    if (gw_wake >= 0 && write(gw_wake, &one, sizeof one) < 0) return;
}

void dc_gw_send(const char *json) {
    pthread_mutex_lock(&gwq_mu);
    if (ngwq < 16) gwq[ngwq++] = strdup(json);
    pthread_mutex_unlock(&gwq_mu);
    wake_gw();
}

int dc_cmd(const char *cmd, yyjson_val *c) {
    if (dc_call_cmd(cmd, c)) return 1;
    static const char *slow[] = {"history", "find", "open_person", "send", "send_file", "read", "get", "edit", "delete", "react", "download", "topics", "vote", "stickers", "gif_search", "send_gif", "previews", "press"};
    for (size_t i = 0; i < sizeof slow / sizeof *slow; i++)
        if (!strcmp(cmd, slow[i])) {
            if (!*token) { uc_error_for(uc_str(c, "id"), "not logged in to Discord"); return 1; }
            job_t *j = malloc(sizeof *j);
            j->json = yyjson_val_write(c, 0, NULL);
            j->text = !strcmp(cmd, "send") || !strcmp(cmd, "send_gif");
            j->turn = next_turn;
            int text = j->text;
            pthread_t t;
            if (j->json && pthread_create(&t, NULL, job, j) == 0) {
                pthread_detach(t);
                next_turn += text;
            } else {
                free(j->json);
                free(j);
            }
            return 1;
        }
    if (!strcmp(cmd, "info") && uc_str(c, "chat")) { cmd_info(uc_str(c, "chat")); return 1; }
    if (!strcmp(cmd, "members") && uc_str(c, "chat")) { cmd_members(uc_str(c, "chat"), uc_str(c, "query") ? uc_str(c, "query") : ""); return 1; }
    if (!strcmp(cmd, "reaction_choices") && uc_str(c, "message")) { cmd_reaction_choices(uc_str(c, "message")); return 1; }
    if (!strcmp(cmd, "custom_emoji") && uc_str(c, "ids")) { cmd_custom_emoji(uc_str(c, "ids")); return 1; }
    /* Discord stickers: not yet (GIFs and emoji are) */
    if (!strcmp(cmd, "sticker_set") || !strcmp(cmd, "send_sticker")) return 1;
    return 0;
}

/* ---- the gateway ---- */

/* a voice state (someone joined, left, moved, muted…): the counts of the
 * channels on both ends change (re-shown when `show`), and a call there
 * hears about it. gid NULL = a DM call. Called with mu held. */
static void note_voice_state(const char *gid, yyjson_val *vs, int show, char *changed, char *moved_from, size_t cap) {
    const char *uid = uc_str(vs, "user_id"), *cid = uc_str(vs, "channel_id");
    if (!uid) return;
    note_user(get(get(vs, "member"), "user"));
    char k[64];
    snprintf(k, sizeof k, "%s/%s", gid ? gid : "", uid);
    vstate *was = mget(&voice_of, k);
    int mic_off = yyjson_get_bool(get(vs, "self_mute")) || yyjson_get_bool(get(vs, "mute"));
    int sound_off = yyjson_get_bool(get(vs, "self_deaf")) || yyjson_get_bool(get(vs, "deaf"));
    /* sharing their screen (Go Live), their camera on */
    int streaming = yyjson_get_bool(get(vs, "self_stream")), camera = yyjson_get_bool(get(vs, "self_video"));
    if (changed && cap) snprintf(changed, cap, "%s", cid ? cid : was ? was->chan : "");
    if (was && cid && !strcmp(was->chan, cid)) {
        was->mic_off = mic_off;
        was->sound_off = sound_off;
        was->streaming = streaming;
        was->camera = camera;
        return;
    }
    chan *old = was ? mget(&chans, was->chan) : NULL, *now = cid ? mget(&chans, cid) : NULL;
    if (old && old->in_voice > 0) old->in_voice--;
    if (now) now->in_voice++;
    /* moved: the old channel's call changes too */
    if (moved_from && cap && was && cid && strcmp(was->chan, cid)) snprintf(moved_from, cap, "%s", was->chan);
    free(was);
    vstate *v = NULL;
    if (cid) {
        v = calloc(1, sizeof *v);
        snprintf(v->chan, sizeof v->chan, "%s", cid);
        snprintf(v->user, sizeof v->user, "%s", uid);
        v->mic_off = mic_off;
        v->sound_off = sound_off;
        v->streaming = streaming;
        v->camera = camera;
    }
    mput(&voice_of, k, v);
    if (show && old) emit_chat(old, NULL);
    if (show && now) emit_chat(now, NULL);
}

int dc_voice_people(const char *chan_id, dc_person *out, int max) {
    int n = 0;
    pthread_mutex_lock(&mu);
    for (size_t b = 0; b < voice_of.nb && n < max; b++)
        for (ent *e = voice_of.b[b]; e && n < max; e = e->next) {
            vstate *v = e->val;
            if (!v || strcmp(v->chan, chan_id)) continue;
            dc_person *p = &out[n++];
            memset(p, 0, sizeof *p);
            snprintf(p->id, sizeof p->id, "%s", v->user);
            snprintf(p->name, sizeof p->name, "%s", user_name(v->user));
            user *u = mget(&users, v->user);
            if (u && u->avatar) snprintf(p->avatar, sizeof p->avatar, "a:%s/%s", v->user, u->avatar);
            p->mic_off = v->mic_off;
            p->sound_off = v->sound_off;
            p->streaming = v->streaming;
            p->camera = v->camera;
        }
    pthread_mutex_unlock(&mu);
    return n;
}

static void parse_guild(yyjson_val *g, yyjson_val *members) {
    const char *id = uc_str(g, "id");
    if (!id) return;
    yyjson_val *props = get(g, "properties");
    guild *x = mget(&guilds, id);
    if (!x) {
        x = calloc(1, sizeof *x);
        snprintf(x->id, sizeof x->id, "%s", id);
        mput(&guilds, id, x);
    }
    const char *name = uc_str(g, "name") ? uc_str(g, "name") : uc_str(props, "name");
    if (name) sset(&x->name, name);
    const char *icon = get(g, "icon") ? uc_str(g, "icon") : uc_str(props, "icon");
    sset(&x->icon, icon);
    const char *desc = get(g, "description") ? uc_str(g, "description") : uc_str(props, "description");
    sset(&x->description, desc);
    yyjson_val *lv = get(g, "default_message_notifications") ? get(g, "default_message_notifications") : get(props, "default_message_notifications");
    if (yyjson_is_int(lv)) x->level = (int)yyjson_get_int(lv);
    const char *owner = uc_str(g, "owner_id") ? uc_str(g, "owner_id") : uc_str(props, "owner_id");
    if (owner) snprintf(x->owner, sizeof x->owner, "%s", owner);
    size_t i, n;
    yyjson_val *r;
    yyjson_arr_foreach(get(g, "roles"), i, n, r) {
        const char *rid = uc_str(r, "id");
        if (!rid) continue;
        uint64_t *p = malloc(sizeof *p);
        *p = u64(uc_str(r, "permissions"));
        free(mget(&x->roles, rid)); /* (a reconnect sends them again) */
        mput(&x->roles, rid, p);
        if (uc_str(r, "name")) {
            free(mget(&x->role_names, rid));
            mput(&x->role_names, rid, strdup(uc_str(r, "name")));
        }
    }
    /* my roles: from merged_members, or the guild's own member list */
    yyjson_val *mine = NULL;
    yyjson_arr_foreach(members, i, n, r) {
        const char *uid = uc_str(r, "user_id") ? uc_str(r, "user_id") : uc_str(get(r, "user"), "id");
        if (uid && !strcmp(uid, me)) mine = r;
    }
    yyjson_arr_foreach(get(g, "members"), i, n, r) {
        const char *uid = uc_str(get(r, "user"), "id") ? uc_str(get(r, "user"), "id") : uc_str(r, "user_id");
        if (uid && !strcmp(uid, me)) mine = r;
    }
    if (mine) {
        for (int k = 0; k < x->nmy; k++) free(x->my[k]);
        free(x->my);
        yyjson_val *roles = get(mine, "roles");
        x->nmy = (int)yyjson_arr_size(roles);
        x->my = calloc((size_t)x->nmy + 1, sizeof *x->my);
        int k = 0;
        yyjson_arr_foreach(roles, i, n, r) x->my[k++] = sdup(yyjson_get_str(r));
        x->my_known = 1;
    }
    yyjson_arr_foreach(get(g, "channels"), i, n, r) note_chan(r, x);
    yyjson_arr_foreach(get(g, "threads"), i, n, r) note_chan(r, x);
    yyjson_arr_foreach(get(g, "emojis"), i, n, r) {
        const char *eid = uc_str(r, "id"), *ename = uc_str(r, "name");
        if (!eid || !ename || ngemojis >= 2000) continue;
        size_t k;
        for (k = 0; k < ngemojis && strcmp(gemojis[k].id, eid); k++)
            ;
        if (k < ngemojis) continue;
        gemojis = realloc(gemojis, (ngemojis + 1) * sizeof *gemojis);
        snprintf(gemojis[ngemojis].id, sizeof gemojis[ngemojis].id, "%s", eid);
        snprintf(gemojis[ngemojis].name, sizeof gemojis[ngemojis].name, "%s", ename);
        gemojis[ngemojis].animated = yyjson_get_bool(get(r, "animated"));
        ngemojis++;
    }
    yyjson_arr_foreach(get(g, "voice_states"), i, n, r) note_voice_state(id, r, 0, NULL, NULL, 0);
}

static void note_reads(yyjson_val *rs) {
    if (yyjson_is_obj(rs)) rs = get(rs, "entries");
    size_t i, n;
    yyjson_val *r;
    yyjson_arr_foreach(rs, i, n, r) {
        const char *id = uc_str(r, "id");
        if (!id) continue;
        /* only channel read states (type 0 or absent) */
        if (get(r, "read_state_type") && yyjson_get_int(get(r, "read_state_type")) != 0) continue;
        readst *x = mget(&reads, id);
        if (!x) { x = calloc(1, sizeof *x); mput(&reads, id, x); }
        x->read = u64(uc_str(r, "last_message_id"));
        x->mentions = (int)yyjson_get_int(get(r, "mention_count"));
        chan *c = mget(&chans, id);
        if (c) { c->read = x->read; c->mentions = x->mentions; }
    }
}

static void emit_presence(const char *uid, const char *status) {
    if (!uid || !status) return;
    const char *state = !strcmp(status, "offline") || !strcmp(status, "invisible") ? "offline" : "online";
    chan *c = mget(&by_recipient, uid);
    /* a private chat's id is its channel id */
    uc_emit("presence", "user", c ? c->id : uid, "state", state, "was", "0", NULL);
}

static nset *put_nset(map *m, const char *id, yyjson_val *v) {
    nset *s = mget(m, id);
    if (!s) mput(m, id, s = calloc(1, sizeof *s));
    s->muted = yyjson_get_bool(get(v, "muted"));
    s->until = iso_time(uc_str(get(v, "mute_config"), "end_time"));
    s->level = yyjson_is_int(get(v, "message_notifications")) ? (int)yyjson_get_int(get(v, "message_notifications")) : 3;
    return s;
}

/* One server's (or the DMs') settings, whole. With mu held. */
static void note_settings(yyjson_val *v) {
    const char *gid = uc_str(v, "guild_id") ? uc_str(v, "guild_id") : "";
    nset *g = put_nset(&gsets, gid, v);
    g->no_everyone = yyjson_get_bool(get(v, "suppress_everyone"));
    g->no_roles = yyjson_get_bool(get(v, "suppress_roles"));
    /* a channel not named any more has none of its own: its gen is old */
    static unsigned gen;
    g->gen = ++gen;
    size_t i, n;
    yyjson_val *x;
    yyjson_arr_foreach(get(v, "channel_overrides"), i, n, x)
        if (uc_str(x, "channel_id")) put_nset(&csets, uc_str(x, "channel_id"), x)->gen = gen;
}

static void note_sessions(yyjson_val *arr) {
    size_t i, n;
    yyjson_val *x;
    dnd = 0;
    yyjson_arr_foreach(arr, i, n, x)
        if (uc_str(x, "status") && !strcmp(uc_str(x, "status"), "dnd")) dnd = 1;
}

static int is_muted(const nset *s) { return s && s->muted && (!s->until || s->until > (long long)time(NULL)); }

/* Whether the user's Discord settings let a new message notify. With mu held. */
static int notifies(yyjson_val *m, chan *c) {
    const char *uid = uc_str(get(m, "author"), "id");
    if (dnd || !c || !uid || !strcmp(uid, me)) return 0;
    if (yyjson_get_int(get(m, "flags")) & (1 << 12)) return 0; /* sent with @silent */
    user *u = mget(&users, uid);
    if (u && u->blocked) return 0;
    int type = (int)yyjson_get_int(get(m, "type"));
    if (type == 3) return 0; /* a call: that rings */
    nset *g = mget(&gsets, c->g ? c->g->id : "");
    /* a thread goes by its channel, a channel by its category */
    chan *base = *c->parent && mget(&chans, c->parent) ? mget(&chans, c->parent) : c;
    nset *own[3] = { mget(&csets, c->id), base == c ? NULL : mget(&csets, base->id), *base->cat ? mget(&csets, base->cat) : NULL };
    int muted = is_muted(g), level = 3;
    for (int i = 0; i < 3; i++) {
        if (!own[i] || !g || own[i]->gen != g->gen) continue;
        muted |= is_muted(own[i]);
        if (level == 3) level = own[i]->level;
    }
    if (!c->g) return !muted;
    if (type != 0 && type != 19 && type != 20 && type != 23) return 0; /* joined, boosted, pinned */
    if (level == 3 && g) level = g->level;
    if (level == 3) level = c->g->level;
    if (level == 2) return 0;
    int to_me = 0;
    size_t i, n;
    yyjson_val *x;
    yyjson_arr_foreach(get(m, "mentions"), i, n, x)
        if (uc_str(x, "id") && !strcmp(uc_str(x, "id"), me)) to_me = 1;
    if (yyjson_get_bool(get(m, "mention_everyone")) && !(g && g->no_everyone)) to_me = 1;
    if (!(g && g->no_roles))
        yyjson_arr_foreach(get(m, "mention_roles"), i, n, x)
            for (int k = 0; k < c->g->nmy; k++)
                if (yyjson_is_str(x) && !strcmp(yyjson_get_str(x), c->g->my[k])) to_me = 1;
    /* every message of a thread only reaches those in it, which isn't known here */
    return to_me || (level == 0 && !muted && base == c);
}

static void on_ready(yyjson_val *d) {
    pthread_mutex_lock(&mu);
    const char *mid = uc_str(get(d, "user"), "id");
    if (mid) snprintf(me, sizeof me, "%s", mid);
    note_user(get(d, "user"));
    size_t i, n;
    yyjson_val *x;
    yyjson_arr_foreach(get(d, "users"), i, n, x) note_user(x);
    yyjson_arr_foreach(get(d, "relationships"), i, n, x) {
        /* (the person whole, or their id with the person in `users`) */
        user *u = get(x, "user") ? note_user(get(x, "user")) : mget(&users, uc_str(x, "id"));
        if (u) u->friend = yyjson_get_int(get(x, "type")) == 1;
        if (u) u->blocked = yyjson_get_int(get(x, "type")) == 2;
    }
    yyjson_val *us = get(d, "user_guild_settings");
    if (yyjson_is_obj(us)) us = get(us, "entries");
    yyjson_arr_foreach(us, i, n, x) note_settings(x);
    note_sessions(get(d, "sessions"));
    note_reads(get(d, "read_state"));
    yyjson_arr_foreach(get(d, "private_channels"), i, n, x) note_chan(x, NULL);
    yyjson_val *merged = get(d, "merged_members");
    yyjson_arr_foreach(get(d, "guilds"), i, n, x) parse_guild(x, yyjson_arr_get(merged, i));
    for (size_t k = 0; k < nchan; k++) emit_chat(chan_list[k], NULL);
    for (size_t k = 0; k < guilds.nb; k++)
        for (ent *e = guilds.b[k]; e; e = e->next) emit_guild(e->val);
    yyjson_val *pr = get(d, "presences");
    if (!pr) pr = get(get(d, "merged_presences"), "friends");
    yyjson_arr_foreach(pr, i, n, x) {
        const char *uid = uc_str(get(x, "user"), "id") ? uc_str(get(x, "user"), "id") : uc_str(x, "user_id");
        emit_presence(uid, uc_str(x, "status"));
    }
    size_t visible = 0;
    for (size_t k = 0; k < nchan; k++) visible += chan_list[k]->visible;
    fprintf(stderr, "ready: %zu guilds, %zu chats (%zu visible)\n", guilds.n, nchan, visible);
    pthread_mutex_unlock(&mu);
    pthread_t pt;
    if (pthread_create(&pt, NULL, preview_dms, NULL) == 0) pthread_detach(pt);
}

static void on_message_create(yyjson_val *m) {
    const char *chat = uc_str(m, "channel_id");
    pthread_mutex_lock(&mu);
    yyjson_mut_doc *d = msg_doc(m, chat, 0);
    chan *c = mget(&chans, chat);
    if (c && d) {
        uint64_t id = u64(uc_str(m, "id"));
        if (id > c->last) c->last = id;
        const char *uid = uc_str(get(m, "author"), "id");
        if (uid && !strcmp(uid, me)) {
            c->read = c->last;
            c->mentions = 0;
        } else if (!c->g) {
            c->mentions++;
        } else {
            /* mentions of me in a server */
            size_t i, n;
            yyjson_val *x;
            yyjson_arr_foreach(get(m, "mentions"), i, n, x)
                if (uc_str(x, "id") && !strcmp(uc_str(x, "id"), me)) c->mentions++;
        }
        if (notifies(m, c)) yyjson_mut_obj_add_str(d, yyjson_mut_doc_get_root(d), "notify", "text");
        emit_chat(c, d);
        emit_guild(c->g);
    }
    pthread_mutex_unlock(&mu);
    if (d) uc_emit_doc(d);
}

/* a reaction changed: the message again, for chats being looked at */
static void *refetch(void *arg) {
    char *s = arg, *msg = strchr(s, ' ');
    if (msg) {
        *msg++ = 0;
        cmd_get(s, msg, 0);
    }
    free(s);
    return NULL;
}

static void dispatch(const char *t, yyjson_val *d) {
    if (dc_call_event(t, d)) return;
    if (!strcmp(t, "GUILD_MEMBERS_CHUNK")) {
        /* the answer to the newest @ search on this server */
        if (uc_str(d, "guild_id") && !strcmp(uc_str(d, "guild_id"), want_guild))
            emit_people(want_chat, want_query, get(d, "members"), NULL);
        return;
    }
    if (!strcmp(t, "VOICE_STATE_UPDATE")) {
        char ch[24] = "", from[24] = "";
        pthread_mutex_lock(&mu);
        note_voice_state(uc_str(d, "guild_id"), d, 1, ch, from, sizeof ch);
        pthread_mutex_unlock(&mu);
        if (*ch) dc_call_people_changed(ch);
        if (*from) dc_call_people_changed(from);
        return;
    }
    if (!strcmp(t, "CALL_CREATE") || !strcmp(t, "CALL_UPDATE")) {
        /* who is already talking in a DM call */
        size_t i, n;
        yyjson_val *v;
        pthread_mutex_lock(&mu);
        yyjson_arr_foreach(get(d, "voice_states"), i, n, v) note_voice_state(NULL, v, 0, NULL, NULL, 0);
        pthread_mutex_unlock(&mu);
        if (uc_str(d, "channel_id")) dc_call_people_changed(uc_str(d, "channel_id"));
        return;
    }
    if (!strcmp(t, "READY")) {
        on_ready(d);
    } else if (!strcmp(t, "GUILD_CREATE")) {
        pthread_mutex_lock(&mu);
        size_t before = nchan;
        parse_guild(d, NULL);
        for (size_t k = before; k < nchan; k++) emit_chat(chan_list[k], NULL);
        emit_guild(mget(&guilds, uc_str(d, "id")));
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "THREAD_LIST_SYNC")) {
        pthread_mutex_lock(&mu);
        guild *g = mget(&guilds, uc_str(d, "guild_id"));
        size_t i, n;
        yyjson_val *x;
        yyjson_arr_foreach(get(d, "threads"), i, n, x) {
            chan *c = note_chan(x, g);
            if (c) emit_chat(c, NULL);
        }
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "CHANNEL_CREATE") || !strcmp(t, "CHANNEL_UPDATE") || !strcmp(t, "THREAD_CREATE") || !strcmp(t, "THREAD_UPDATE")) {
        pthread_mutex_lock(&mu);
        chan *c = note_chan(d, uc_str(d, "guild_id") ? mget(&guilds, uc_str(d, "guild_id")) : NULL);
        if (c) emit_chat(c, NULL);
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "USER_GUILD_SETTINGS_UPDATE")) {
        pthread_mutex_lock(&mu);
        note_settings(d);
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "SESSIONS_REPLACE")) {
        pthread_mutex_lock(&mu);
        note_sessions(d);
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "MESSAGE_CREATE")) {
        on_message_create(d);
    } else if (!strcmp(t, "MESSAGE_UPDATE")) {
        /* embeds arriving later come without the author: skip those */
        if (get(d, "author")) emit_msg(d, NULL, 0);
    } else if (!strcmp(t, "MESSAGE_DELETE")) {
        if (uc_str(d, "channel_id") && uc_str(d, "id")) emit_deleted(uc_str(d, "channel_id"), uc_str(d, "id"));
    } else if (!strcmp(t, "MESSAGE_ACK")) {
        pthread_mutex_lock(&mu);
        chan *c = mget(&chans, uc_str(d, "channel_id"));
        if (c) {
            uint64_t id = u64(uc_str(d, "message_id"));
            if (id > c->read) c->read = id;
            c->mentions = 0;
            emit_chat(c, NULL);
            emit_guild(c->g);
        }
        pthread_mutex_unlock(&mu);
    } else if (!strcmp(t, "MESSAGE_REACTION_ADD") || !strcmp(t, "MESSAGE_REACTION_REMOVE") || !strcmp(t, "MESSAGE_POLL_VOTE_ADD") ||
               !strcmp(t, "MESSAGE_POLL_VOTE_REMOVE")) {
        pthread_mutex_lock(&mu);
        chan *c = mget(&chans, uc_str(d, "channel_id"));
        int watched = c && c->watched;
        pthread_mutex_unlock(&mu);
        if (watched && uc_str(d, "message_id")) {
            char *s;
            if (asprintf(&s, "%s %s", uc_str(d, "channel_id"), uc_str(d, "message_id")) > 0) {
                pthread_t th;
                if (pthread_create(&th, NULL, refetch, s) == 0) pthread_detach(th);
                else free(s);
            }
        }
    } else if (!strcmp(t, "TYPING_START")) {
        const char *uid = uc_str(d, "user_id"), *chat = uc_str(d, "channel_id");
        if (!uid || !chat || !strcmp(uid, me)) return;
        pthread_mutex_lock(&mu);
        yyjson_val *mu_ = get(d, "member");
        if (mu_) note_user(get(mu_, "user"));
        const char *nick = uc_str(mu_, "nick");
        char who[200];
        snprintf(who, sizeof who, "%s", nick ? nick : user_name(uid));
        pthread_mutex_unlock(&mu);
        uc_emit("action", "chat", chat, "user", uid, "who", who, "action", "typing", NULL);
    } else if (!strcmp(t, "PRESENCE_UPDATE")) {
        if (uc_str(d, "guild_id")) return;
        pthread_mutex_lock(&mu);
        emit_presence(uc_str(get(d, "user"), "id"), uc_str(d, "status"));
        pthread_mutex_unlock(&mu);
    }
}

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000L + t.tv_nsec / 1000000;
}

static int ws_text(CURL *c, const char *s) {
    size_t sent, off = 0, len = strlen(s);
    while (off < len) {
        CURLcode rc = curl_ws_send(c, s + off, len - off, &sent, 0, CURLWS_TEXT);
        if (rc == CURLE_AGAIN) { usleep(10000); continue; }
        if (rc != CURLE_OK) return -1;
        off += sent;
    }
    return 0;
}

static char session_id[128], resume_url[256];
static long long seq = -1;

/* a bot's button pressed: an interaction, as Discord's own client sends it */
static void cmd_press(const char *chat, const char *msg, const char *custom_id, const char *app) {
    char gid[24] = "";
    pthread_mutex_lock(&mu);
    chan *c = mget(&chans, chat);
    if (c && c->g) snprintf(gid, sizeof gid, "%s", c->g->id);
    pthread_mutex_unlock(&mu);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d), *dd = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    char *n = nonce();
    yyjson_mut_obj_add_int(d, o, "type", 3);
    yyjson_mut_obj_add_strcpy(d, o, "nonce", n);
    free(n);
    if (*gid) yyjson_mut_obj_add_strcpy(d, o, "guild_id", gid);
    yyjson_mut_obj_add_strcpy(d, o, "channel_id", chat);
    yyjson_mut_obj_add_int(d, o, "message_flags", 0);
    yyjson_mut_obj_add_strcpy(d, o, "message_id", msg);
    yyjson_mut_obj_add_strcpy(d, o, "application_id", app ? app : "");
    yyjson_mut_obj_add_strcpy(d, o, "session_id", session_id);
    yyjson_mut_obj_add_int(d, dd, "component_type", 2);
    yyjson_mut_obj_add_strcpy(d, dd, "custom_id", custom_id);
    yyjson_mut_obj_add_val(d, o, "data", dd);
    char *body = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    buf b = {0};
    long st = rest("POST", "/interactions", body, &b);
    free(body);
    if (st >= 300 || st == 0) rest_error("button", st, &b);
    free(b.p);
}

enum { GW_AGAIN, GW_STOP, GW_FRESH };

static int gw_session(int gen) {
    char url[400];
    int resuming = *session_id && *resume_url;
    snprintf(url, sizeof url, "%s/?v=9&encoding=json", resuming ? resume_url : GATEWAY);
    CURL *c = curl_easy_init();
    curl_easy_setopt(c, CURLOPT_URL, url);
    curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
    curl_easy_setopt(c, CURLOPT_CONNECT_ONLY, 2L);
    curl_easy_setopt(c, CURLOPT_CONNECTTIMEOUT, 20L);
    CURLcode rc = curl_easy_perform(c);
    if (rc != CURLE_OK) {
        fprintf(stderr, "gateway: %s\n", curl_easy_strerror(rc));
        curl_easy_cleanup(c);
        return GW_AGAIN;
    }
    curl_socket_t sock;
    curl_easy_getinfo(c, CURLINFO_ACTIVESOCKET, &sock);
    buf msg = {0};
    long interval = 0, next_hb = 0;
    int acked = 1, result = GW_AGAIN;
    for (;;) {
        if (atomic_load(&gw_gen) != gen) { result = GW_STOP; break; }
        static char tmp[65536];
        size_t got;
        const struct curl_ws_frame *m;
        int ended = 0;
        while (!ended && (rc = curl_ws_recv(c, tmp, sizeof tmp, &got, &m)) == CURLE_OK) {
            if (m->flags & CURLWS_CLOSE) {
                int code = got >= 2 ? ((unsigned char)tmp[0] << 8 | (unsigned char)tmp[1]) : 0;
                fprintf(stderr, "gateway closed: %d\n", code);
                if (code == 4004) {
                    uc_error("Discord logged this session out; log in again");
                    result = GW_STOP;
                } else if (code == 4007 || code == 4009) {
                    result = GW_FRESH;
                } else if (code >= 4010 && code <= 4014) {
                    uc_error("Discord closed the connection (%d)", code);
                    result = GW_STOP;
                }
                ended = 1;
                break;
            }
            if (!(m->flags & (CURLWS_TEXT | CURLWS_CONT))) continue;
            char *p = realloc(msg.p, msg.n + got + 1);
            if (!p) { ended = 1; break; }
            memcpy(p + msg.n, tmp, got);
            msg.n += got;
            p[msg.n] = 0;
            msg.p = p;
            if (m->bytesleft || (m->flags & CURLWS_CONT)) continue;
            yyjson_doc *doc = yyjson_read(msg.p, msg.n, 0);
            msg.n = 0;
            yyjson_val *v = yyjson_doc_get_root(doc);
            int op = (int)yyjson_get_int(get(v, "op"));
            yyjson_val *s = get(v, "s");
            if (s && yyjson_is_int(s)) seq = yyjson_get_sint(s);
            if (op == 10) {
                interval = (long)yyjson_get_num(get(get(v, "d"), "heartbeat_interval"));
                if (interval < 1000) interval = 41250;
                next_hb = now_ms() + interval / 2;
                yyjson_mut_doc *id = yyjson_mut_doc_new(NULL);
                yyjson_mut_val *o = yyjson_mut_obj(id), *dd = yyjson_mut_obj(id);
                yyjson_mut_doc_set_root(id, o);
                yyjson_mut_obj_add_strcpy(id, dd, "token", token);
                if (resuming) {
                    yyjson_mut_obj_add_int(id, o, "op", 6);
                    yyjson_mut_obj_add_strcpy(id, dd, "session_id", session_id);
                    yyjson_mut_obj_add_int(id, dd, "seq", seq);
                } else {
                    yyjson_mut_obj_add_int(id, o, "op", 2);
                    yyjson_mut_val *props = yyjson_mut_obj(id);
                    yyjson_mut_obj_add_str(id, props, "os", "Linux");
                    yyjson_mut_obj_add_str(id, props, "browser", "underchat");
                    yyjson_mut_obj_add_str(id, props, "device", "underchat");
                    yyjson_mut_obj_add_val(id, dd, "properties", props);
                    yyjson_mut_obj_add_bool(id, dd, "compress", false);
                    yyjson_mut_val *pres = yyjson_mut_obj(id);
                    yyjson_mut_obj_add_str(id, pres, "status", "online");
                    yyjson_mut_obj_add_int(id, pres, "since", 0);
                    yyjson_mut_obj_add_val(id, pres, "activities", yyjson_mut_arr(id));
                    yyjson_mut_obj_add_bool(id, pres, "afk", false);
                    yyjson_mut_obj_add_val(id, dd, "presence", pres);
                }
                yyjson_mut_obj_add_val(id, o, "d", dd);
                char *out = yyjson_mut_write(id, 0, NULL);
                yyjson_mut_doc_free(id);
                ws_text(c, out);
                free(out);
            } else if (op == 0) {
                const char *t = uc_str(v, "t");
                yyjson_val *d = get(v, "d");
                if (t && !strcmp(t, "READY")) {
                    snprintf(session_id, sizeof session_id, "%s", uc_str(d, "session_id") ? uc_str(d, "session_id") : "");
                    snprintf(resume_url, sizeof resume_url, "%s", uc_str(d, "resume_gateway_url") ? uc_str(d, "resume_gateway_url") : "");
                }
                if (t) dispatch(t, d);
            } else if (op == 1) {
                next_hb = 0;
            } else if (op == 7) {
                ended = 1;
            } else if (op == 9) {
                result = yyjson_get_bool(get(v, "d")) ? GW_AGAIN : GW_FRESH;
                ended = 1;
            } else if (op == 11) {
                acked = 1;
            }
            yyjson_doc_free(doc);
        }
        if (ended) break;
        if (rc != CURLE_AGAIN) {
            fprintf(stderr, "gateway: %s\n", curl_easy_strerror(rc));
            break;
        }
        pthread_mutex_lock(&gwq_mu);
        for (int i = 0; i < ngwq; i++) {
            ws_text(c, gwq[i]);
            free(gwq[i]);
        }
        ngwq = 0;
        pthread_mutex_unlock(&gwq_mu);
        long now = now_ms();
        if (interval && now >= next_hb) {
            if (!acked) { fprintf(stderr, "gateway: no heartbeat answer\n"); break; }
            char hb[64];
            if (seq >= 0) snprintf(hb, sizeof hb, "{\"op\":1,\"d\":%lld}", seq);
            else snprintf(hb, sizeof hb, "{\"op\":1,\"d\":null}");
            ws_text(c, hb);
            acked = 0;
            next_hb = now + interval;
        }
        struct pollfd pfd[2] = {{.fd = sock, .events = POLLIN}, {.fd = gw_wake, .events = POLLIN}};
        long wait = interval ? next_hb - now : 500, most = gw_wake >= 0 ? 5000 : 100;
        poll(pfd, 2, (int)(wait < 0 ? 0 : wait > most ? most : wait));
        uint64_t n;
        if (pfd[1].revents && read(gw_wake, &n, sizeof n) < 0) continue;
    }
    free(msg.p);
    curl_easy_cleanup(c);
    return result;
}

static void *gw_thread(void *arg) {
    int gen = (int)(intptr_t)arg, wait = 1;
    while (atomic_load(&gw_gen) == gen) {
        long start = now_ms();
        int r = gw_session(gen);
        if (r == GW_STOP) break;
        if (r == GW_FRESH) { session_id[0] = 0; seq = -1; }
        /* back off when it keeps failing fast */
        wait = now_ms() - start > 60000 ? 1 : (wait * 2 > 60 ? 60 : wait * 2);
        for (int i = 0; i < wait * 10 && atomic_load(&gw_gen) == gen; i++) usleep(100000);
    }
    return NULL;
}

void dc_start(const char *tok, const char *d) {
    snprintf(token, sizeof token, "%s", tok);
    snprintf(dir, sizeof dir, "%s", d);
    char files[4200];
    snprintf(files, sizeof files, "%s/files", dir);
    mkdir(files, 0700);
    if (gw_wake < 0) gw_wake = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    int gen = atomic_fetch_add(&gw_gen, 1) + 1;
    session_id[0] = 0;
    seq = -1;
    pthread_t t;
    if (pthread_create(&t, NULL, gw_thread, (void *)(intptr_t)gen) == 0) pthread_detach(t);
}

void dc_stop(void) {
    dc_call_quit();
    atomic_fetch_add(&gw_gen, 1);
    wake_gw();
    token[0] = 0;
}
