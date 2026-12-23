/* Chats and messages for uc-telegram: keeps the chat list from TDLib updates
 * and turns it into `chat` / `message` events (docs/PROTOCOL.md).
 * Everything here runs on the TDLib receive thread, except the tg_cmd_*
 * functions, which only call td_send (thread-safe). */
#define _GNU_SOURCE
#include "tgchats.h"
#include "../common/uc.h"
#include <inttypes.h>
#include <stdbool.h>
#include <locale.h>
#include <wchar.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <string.h>
#include <strings.h>
#include <unistd.h>
#include <td/telegram/td_json_client.h>

typedef struct {
    int64_t id;
    char *title;
    int64_t order;     /* position in the main list; 0 = not in it */
    bool listed;       /* the windows have it in their list */
    int unread;
    int64_t last_id;
    char *last_text;
    char *last_from;
    int64_t last_time;
    bool last_mine;
    int64_t photo;     /* small chat photo file id; 0 = none */
    char kind;         /* 'u' private, 'b' basic group, 's' supergroup/channel */
    int64_t kind_id;   /* the user, basic group or supergroup id */
    bool forum;        /* a group made of topics */
    bool channel;      /* a broadcast channel (the list's channels section) */
    bool topics_asked; /* its topics were listed: keep them current */
    int32_t topic;     /* this entry is a topic of chat `id` (0 = a chat) */
    int64_t read_out;  /* our messages up to this id are read by the others */
    bool own_mute, own_preview, own_mentions; /* set here, not by the kind of chat */
    int64_t mute_until; /* unix seconds */
    bool preview, no_mentions;
} chat_t;

/* what people, groups and channels do unless a chat says otherwise */
static struct { int64_t mute_until; bool no_preview, no_mentions; } scopes[3];

/* groups and channels by supergroup id, for what `find` says of them */
typedef struct { int64_t id, members; char *username; } sgroup_t;
static sgroup_t *sgroups;
static size_t nsgroups, capsgroups;

/* supergroups that are forums (updateSupergroup comes before the chat) */
static int64_t *forums;
static size_t nforums;

typedef struct {
    int64_t id;
    char *name;
    int64_t photo;     /* small profile photo file id; 0 = none */
    bool asked_full;   /* getUserFullInfo sent for a public photo */
    char *username;    /* @username without the @; NULL = none */
    char *placeholder; /* an inline bot's hint ("Search Images"); NULL = not one */
    char *phone;       /* digits; NULL = not known to us */
    bool bot;
} user_t;

static chat_t *chats;
static size_t nchats, capchats;
static user_t *users;
static size_t nusers, capusers;
static pthread_mutex_t known_mu = PTHREAD_MUTEX_INITIALIZER;
void tg_lock(void) { pthread_mutex_lock(&known_mu); }
void tg_unlock(void) { pthread_mutex_unlock(&known_mu); }
static bool ready;

static int64_t int64_of(yyjson_val *v) {
    if (yyjson_is_str(v)) return strtoll(yyjson_get_str(v), NULL, 10);
    return yyjson_get_sint(v) ? yyjson_get_sint(v) : (int64_t)yyjson_get_uint(v);
}

static void set_str(char **dst, const char *s) {
    free(*dst);
    *dst = s ? strdup(s) : NULL;
}

static chat_t *topic_get(int64_t chat, int32_t topic, bool create);

static chat_t *chat_get(int64_t id, bool create) {
    return topic_get(id, 0, create);
}

/* a chat (topic 0) or one of its topics; pointers last until the next create */
static chat_t *topic_get(int64_t id, int32_t topic, bool create) {
    for (size_t i = 0; i < nchats; i++)
        if (chats[i].id == id && chats[i].topic == topic) return &chats[i];
    if (!create) return NULL;
    if (nchats == capchats) {
        capchats = capchats ? capchats * 2 : 256;
        chats = realloc(chats, capchats * sizeof *chats);
    }
    chat_t *c = &chats[nchats++];
    memset(c, 0, sizeof *c);
    c->id = id;
    c->topic = topic;
    return c;
}

static user_t *user_find(int64_t id) {
    for (size_t i = 0; i < nusers; i++)
        if (users[i].id == id) return &users[i];
    return NULL;
}

const char *tg_user_name(int64_t id);

static const char *user_name(int64_t id) {
    return tg_user_name(id);
}

const char *tg_user_name(int64_t id) {
    user_t *u = user_find(id);
    return u ? u->name : NULL;
}

/* The small picture's file id of a chatPhotoInfo / profilePhoto, or 0. */
static int64_t small_photo(yyjson_val *photo) {
    if (!photo || yyjson_is_null(photo)) return 0;
    return int64_of(yyjson_obj_get(yyjson_obj_get(photo, "small"), "id"));
}

static void user_set(yyjson_val *u) {
    int64_t id = int64_of(yyjson_obj_get(u, "id"));
    const char *f = uc_str(u, "first_name"), *l = uc_str(u, "last_name");
    char name[256];
    snprintf(name, sizeof name, "%s%s%s", f ? f : "", (l && *l) ? " " : "", (l && *l) ? l : "");
    uc_trim_cut(name);
    int64_t photo = small_photo(yyjson_obj_get(u, "profile_photo"));
    const char *un = yyjson_get_str(yyjson_arr_get(yyjson_obj_get(yyjson_obj_get(u, "usernames"), "active_usernames"), 0));
    yyjson_val *ty = yyjson_obj_get(u, "type");
    const char *ph = NULL;
    if (uc_str(ty, "@type") && !strcmp(uc_str(ty, "@type"), "userTypeBot") && yyjson_get_bool(yyjson_obj_get(ty, "is_inline")))
        ph = uc_str(ty, "inline_query_placeholder") ? uc_str(ty, "inline_query_placeholder") : "";
    bool bot = uc_str(ty, "@type") && !strcmp(uc_str(ty, "@type"), "userTypeBot");
    const char *phone = uc_str(u, "phone_number");
    if (phone && !*phone) phone = NULL;
    user_t *have = user_find(id);
    if (have) {
        set_str(&have->name, name); have->photo = photo; set_str(&have->username, un); set_str(&have->placeholder, ph);
        set_str(&have->phone, phone); have->bot = bot;
        return;
    }
    if (nusers == capusers) {
        capusers = capusers ? capusers * 2 : 1024;
        users = realloc(users, capusers * sizeof *users);
    }
    users[nusers].id = id;
    users[nusers].name = strdup(name);
    users[nusers].photo = photo;
    users[nusers].asked_full = false;
    users[nusers].username = un ? strdup(un) : NULL;
    users[nusers].placeholder = ph ? strdup(ph) : NULL;
    users[nusers].phone = phone ? strdup(phone) : NULL;
    users[nusers].bot = bot;
    nusers++;
}

/* Rich messages (bots' pages of blocks) as plain text. A small growing
 * writer: what doesn't fit `cap` is cut. */
/* `glue`: the next block goes on the current line (a list item's label). */
typedef struct { char *buf; size_t cap, len; bool glue; } out_t;

static void put(out_t *o, const char *s) {
    if (!s || o->cap == 0) return;
    size_t n = strlen(s);
    bool cut = o->len + n >= o->cap;
    if (cut) n = o->cap - 1 - o->len;
    memcpy(o->buf + o->len, s, n);
    o->len += n;
    o->buf[o->len] = 0;
    if (cut) {
        uc_trim_cut(o->buf + o->len - n);
        o->len += strlen(o->buf + o->len - n) - n;
    }
}

/* A line break, unless the text is empty or already ends a line. */
static void put_break(out_t *o) {
    if (o->len && o->buf[o->len - 1] != '\n') put(o, "\n");
}

static void rich_text(out_t *o, yyjson_val *r);

/* A button as [label] (its label is rich text), `space` before it; nothing
 * when the label is empty. True when one was written. */
static bool put_button(out_t *o, yyjson_val *btn, bool space) {
    size_t before = o->len;
    if (space) put(o, " ");
    put(o, "[");
    size_t start = o->len;
    rich_text(o, yyjson_obj_get(btn, "text"));
    bool empty = true;
    for (size_t i = start; i < o->len; i++)
        if (o->buf[i] != ' ') { empty = false; break; }
    if (empty) {
        o->len = before;
        if (o->cap) o->buf[before] = 0;
        return false;
    }
    put(o, "]");
    return true;
}

static void rich_text(out_t *o, yyjson_val *r) {
    if (!r || yyjson_is_null(r)) return;
    if (yyjson_is_str(r)) { put(o, yyjson_get_str(r)); return; }
    const char *t = uc_str(r, "@type");
    if (!t) return;
    if (!strcmp(t, "richTextPlain")) { put(o, uc_str(r, "text")); return; }
    if (!strcmp(t, "richTexts")) {
        size_t i, n; yyjson_val *x;
        yyjson_arr_foreach(yyjson_obj_get(r, "texts"), i, n, x) rich_text(o, x);
        return;
    }
    if (!strcmp(t, "richTextCustomEmoji")) { put(o, uc_str(r, "alternative_text")); return; }
    if (!strcmp(t, "richTextMathematicalExpression")) { put(o, uc_str(r, "expression")); return; }
    if (!strcmp(t, "richTextButton")) {
        put_button(o, yyjson_obj_get(r, "button"), false);
        return;
    }
    /* bold, italic, links, mentions...: their text (a link keeps its address
     * when the text is not the address itself) */
    rich_text(o, yyjson_obj_get(r, "text"));
    if (!strcmp(t, "richTextUrl")) {
        const char *url = uc_str(r, "url");
        if (url && *url && !strstr(o->buf, url)) { put(o, " ("); put(o, url); put(o, ")"); }
    }
}

static void page_blocks(out_t *o, yyjson_val *blocks, const char *indent);

/* Text-style by default, an emoji with U+FE0F (chat's text.rs list). */
static bool emoji_base(unsigned u) {
    return u == 0xa9 || u == 0xae || u == 0x203c || u == 0x2049 || u == 0x2122 || u == 0x2139 || (u >= 0x2194 && u <= 0x21aa) ||
           (u >= 0x231a && u <= 0x23ff) || u == 0x24c2 || (u >= 0x25aa && u <= 0x25fe) || (u >= 0x2600 && u <= 0x27bf) || u == 0x2934 ||
           u == 0x2935 || (u >= 0x2b05 && u <= 0x2b55) || u == 0x3030 || u == 0x303d || u == 0x3297 || u == 0x3299 || (u >= 0x1f000 && u <= 0x1faff);
}

/* Terminal columns of UTF-8 `s` (`n` bytes), counted as chat counts them
 * (text.rs: Unicode widths, one character at a time, U+FE0F widening a
 * text-style emoji), so table columns line up in its view. */
static int text_width(const char *s, size_t n) {
    static locale_t utf8;
    if (!utf8) utf8 = newlocale(LC_CTYPE_MASK, "C.UTF-8", (locale_t)0);
    locale_t was = utf8 ? uselocale(utf8) : (locale_t)0;
    int w = 0, prev_w = 0;
    unsigned prev = 0;
    mbstate_t st;
    memset(&st, 0, sizeof st);
    for (size_t i = 0; i < n;) {
        wchar_t wc;
        size_t len = mbrtowc(&wc, s + i, n - i, &st);
        if (len == 0 || len == (size_t)-1 || len == (size_t)-2) {
            /* not UTF-8: a column a byte */
            memset(&st, 0, sizeof st);
            i++;
            w++;
            continue;
        }
        i += len;
        unsigned u = (unsigned)wc;
        int cw;
        if (u == 0xfe0f) cw = emoji_base(prev) && prev_w == 1;
        else if (u == 0xad) cw = 0;
        else {
            cw = wcwidth(wc);
            if (cw < 0) cw = 1;
        }
        w += cw;
        prev = u;
        prev_w = cw;
    }
    if (was) uselocale(was);
    return w;
}

/* `n` copies of `s`. */
static void put_n(out_t *o, const char *s, int n) {
    for (int i = 0; i < n; i++) put(o, s);
}

/* The end of the next piece of `s` that fits `width` columns: words whole
 * where they fit, a word longer than a line cut. *used gets its columns;
 * spaces after it are skipped by the caller. */
static size_t fit_piece(const char *s, int width, int *used) {
    size_t end = 0, last_space = 0;
    int w = 0, at_space = 0;
    while (s[end]) {
        size_t len = 1;
        unsigned char c = (unsigned char)s[end];
        if (c >= 0xf0) len = 4; else if (c >= 0xe0) len = 3; else if (c >= 0xc0) len = 2;
        len = strnlen(s + end, len);
        int cw = text_width(s + end, len);
        if (s[end] == ' ') { last_space = end; at_space = w; }
        if (w + cw > width && end > 0) {
            if (last_space > 0) { *used = at_space; return last_space; }
            *used = w;
            return end;
        }
        w += cw;
        end += len;
    }
    *used = w;
    return end;
}

/* Lines of `s` in `width` columns: how many (at most `max`), each into
 * lines[i] / cols[i]. */
static int wrap_cell(const char *s, int width, char lines[][256], int cols[], int max) {
    int n = 0;
    if (width < 1) width = 1;
    while (*s == ' ') s++;
    while (*s && n < max) {
        int used;
        size_t len = fit_piece(s, width, &used);
        if (len >= 256) len = 255;
        memcpy(lines[n], s, len);
        lines[n][len] = 0;
        uc_trim_cut(lines[n]);
        len = strlen(lines[n]);
        /* no spaces at the end */
        while (len && lines[n][len - 1] == ' ') lines[n][--len] = 0;
        cols[n] = text_width(lines[n], len);
        n++;
        s += len;
        while (*s == ' ') s++;
    }
    if (!n) { lines[0][0] = 0; cols[0] = 0; n = 1; }
    return n;
}

/* Widest a table is drawn (columns shrink, their text wraps, to fit a
 * chat pane). */
#define TABLE_WIDTH 72
/* Lines a cell takes at most. */
#define CELL_LINES 8
#define TABLE_MAX 32
/* A table with box lines, columns as wide as their widest cell, each cell
 * aligned as it asks, cells spanning columns and rows. */
static void put_table(out_t *o, yyjson_val *rows, const char *indent) {
    size_t nrows = yyjson_arr_size(rows);
    if (!nrows) return;
    if (nrows > TABLE_MAX) nrows = TABLE_MAX;
    typedef struct { char *text; int width, span, align; bool header, start, used; } slot_t;
    slot_t grid[TABLE_MAX][TABLE_MAX];
    memset(grid, 0, sizeof grid);
    int ncols = 0;
    char cell[1024];
    for (size_t ri = 0; ri < nrows; ri++) {
        yyjson_val *row = yyjson_arr_get(rows, ri);
        size_t ci, cn; yyjson_val *c;
        int col = 0;
        yyjson_arr_foreach(row, ci, cn, c) {
            while (col < TABLE_MAX && grid[ri][col].used) col++;
            if (col >= TABLE_MAX) break;
            out_t co = {cell, sizeof cell, 0, false};
            cell[0] = 0;
            rich_text(&co, yyjson_obj_get(c, "text"));
            for (char *q = cell; *q; q++) if (*q == '\n' || *q == '\t') *q = ' ';
            int span = (int)yyjson_get_int(yyjson_obj_get(c, "colspan")), down = (int)yyjson_get_int(yyjson_obj_get(c, "rowspan"));
            if (span < 1) span = 1;
            if (down < 1) down = 1;
            if (col + span > TABLE_MAX) span = TABLE_MAX - col;
            const char *al = uc_str(yyjson_obj_get(c, "align"), "@type");
            int align = !al ? 0 : strstr(al, "Center") ? 1 : strstr(al, "Right") ? 2 : 0;
            for (int dr = 0; dr < down && ri + dr < nrows; dr++)
                for (int dc = 0; dc < span; dc++) grid[ri + dr][col + dc].used = true;
            slot_t *sl = &grid[ri][col];
            sl->start = true;
            sl->text = strdup(cell);
            sl->width = text_width(cell, strlen(cell));
            sl->span = span;
            sl->align = align;
            sl->header = yyjson_get_bool(yyjson_obj_get(c, "is_header"));
            col += span;
            if (col > ncols) ncols = col;
        }
    }
    if (!ncols) return;
    int width[TABLE_MAX] = {0};
    for (size_t ri = 0; ri < nrows; ri++)
        for (int c = 0; c < ncols; c++)
            if (grid[ri][c].start && grid[ri][c].span == 1 && grid[ri][c].width > width[c]) width[c] = grid[ri][c].width;
    /* a wide cell over several columns widens the last of them */
    for (size_t ri = 0; ri < nrows; ri++)
        for (int c = 0; c < ncols; c++) {
            slot_t *sl = &grid[ri][c];
            if (!sl->start || sl->span < 2) continue;
            int have = 3 * (sl->span - 1);
            for (int k = 0; k < sl->span && c + k < ncols; k++) have += width[c + k];
            if (sl->width > have) width[c + sl->span - 1] += sl->width - have;
        }
    /* too wide for a pane: narrow the widest column, a column at a time */
    for (;;) {
        int total = 1, widest = 0;
        for (int c = 0; c < ncols; c++) {
            total += width[c] + 3;
            if (width[c] > width[widest]) widest = c;
        }
        if (total <= TABLE_WIDTH || width[widest] <= 6) break;
        width[widest]--;
    }
    /* a line of the frame: `l` left, `m` between columns, `r` right */
    #define FRAME(l, m, r) do { \
        put_break(o); put(o, indent); put(o, l); \
        for (int c = 0; c < ncols; c++) { if (c) put(o, m); put_n(o, "─", width[c] + 2); } \
        put(o, r); } while (0)
    FRAME("┌", "┬", "┐");
    static _Thread_local char lines[TABLE_MAX][CELL_LINES][256];
    static _Thread_local int cols[TABLE_MAX][CELL_LINES], nlines[TABLE_MAX], spanw[TABLE_MAX];
    for (size_t ri = 0; ri < nrows; ri++) {
        /* each cell's lines in its width */
        int height = 1;
        bool all_header = true;
        for (int c = 0; c < ncols;) {
            slot_t *sl = &grid[ri][c];
            int span = sl->start ? sl->span : 1, w = 3 * (span - 1);
            for (int k = 0; k < span && c + k < ncols; k++) w += width[c + k];
            spanw[c] = w;
            nlines[c] = wrap_cell(sl->start && sl->text ? sl->text : "", w, lines[c], cols[c], CELL_LINES);
            if (nlines[c] > height) height = nlines[c];
            if (sl->start && !sl->header) all_header = false;
            c += span;
        }
        for (int line = 0; line < height; line++) {
            put_break(o);
            put(o, indent);
            put(o, "│");
            for (int c = 0; c < ncols;) {
                slot_t *sl = &grid[ri][c];
                int span = sl->start ? sl->span : 1;
                bool has = line < nlines[c];
                int pad = spanw[c] - (has ? cols[c][line] : 0);
                if (pad < 0) pad = 0;
                int left = sl->align == 1 ? pad / 2 : sl->align == 2 ? pad : 0;
                put(o, " ");
                put_n(o, " ", left);
                if (has) put(o, lines[c][line]);
                put_n(o, " ", pad - left);
                put(o, " │");
                c += span;
            }
        }
        if (all_header && ri + 1 < nrows) FRAME("├", "┼", "┤");
    }
    FRAME("└", "┴", "┘");
    #undef FRAME
    for (size_t ri = 0; ri < nrows; ri++)
        for (int c = 0; c < ncols; c++) free(grid[ri][c].text);
}

static void page_block(out_t *o, yyjson_val *b, const char *indent) {
    const char *t = uc_str(b, "@type");
    if (!t) return;
    if (o->glue) {
        o->glue = false;
        indent = "";
    } else {
        put_break(o);
    }
    if (!strcmp(t, "pageBlockDivider")) { put(o, indent); put(o, "──────────"); return; }
    if (!strcmp(t, "pageBlockMathematicalExpression")) { put(o, indent); put(o, uc_str(b, "expression")); return; }
    if (!strcmp(t, "pageBlockList")) {
        size_t i, n; yyjson_val *it;
        yyjson_arr_foreach(yyjson_obj_get(b, "items"), i, n, it) {
            put_break(o);
            put(o, indent);
            const char *label = uc_str(it, "label");
            if (yyjson_get_bool(yyjson_obj_get(it, "has_checkbox")))
                put(o, yyjson_get_bool(yyjson_obj_get(it, "is_checked")) ? "☑ " : "☐ ");
            else { put(o, label && *label ? label : "•"); put(o, " "); }
            /* the item's first block on the label's line */
            char deeper[64];
            snprintf(deeper, sizeof deeper, "%s  ", indent);
            o->glue = true;
            page_blocks(o, yyjson_obj_get(it, "blocks"), deeper);
            o->glue = false;
        }
        return;
    }
    if (!strcmp(t, "pageBlockTable")) {
        yyjson_val *cap = yyjson_obj_get(b, "caption");
        size_t before = o->len;
        put(o, indent);
        size_t after_indent = o->len;
        rich_text(o, cap);
        if (o->len == after_indent) { o->len = before; if (o->cap) o->buf[before] = 0; }
        else put(o, "\n");
        put_table(o, yyjson_obj_get(b, "cells"), indent);
        return;
    }
    if (!strcmp(t, "pageBlockBlockQuote") || !strcmp(t, "pageBlockExpandableBlockQuote") || !strcmp(t, "pageBlockPullQuote")) {
        char deeper[64];
        snprintf(deeper, sizeof deeper, "%s> ", indent);
        if (yyjson_obj_get(b, "text")) { put(o, deeper); rich_text(o, yyjson_obj_get(b, "text")); }
        page_blocks(o, yyjson_obj_get(b, "blocks"), deeper);
        yyjson_val *credit = yyjson_obj_get(b, "credit");
        if (credit && uc_str(credit, "@type")) { put_break(o); put(o, deeper); put(o, "— "); rich_text(o, credit); }
        return;
    }
    if (!strcmp(t, "pageBlockCover")) { page_block(o, yyjson_obj_get(b, "cover"), indent); return; }
    if (!strcmp(t, "pageBlockPhoto")) { put(o, indent); put(o, "[photo]"); }
    else if (!strcmp(t, "pageBlockVideo")) { put(o, indent); put(o, "[video]"); }
    else if (!strcmp(t, "pageBlockAnimation")) { put(o, indent); put(o, "[GIF]"); }
    else if (!strcmp(t, "pageBlockAudio") || !strcmp(t, "pageBlockVoiceNote")) { put(o, indent); put(o, "[audio]"); }
    else if (!strcmp(t, "pageBlockDocument")) { put(o, indent); put(o, "[file]"); }
    else if (!strcmp(t, "pageBlockMap")) { put(o, indent); put(o, "[location]"); }
    else if (!strcmp(t, "pageBlockChatLink")) { put(o, indent); put(o, "@"); put(o, uc_str(b, "username")); }
    else if (!strcmp(t, "pageBlockEmbedded") || !strcmp(t, "pageBlockEmbeddedPost")) { put(o, indent); put(o, uc_str(b, "url")); }
    else if (!strcmp(t, "pageBlockButtonRow")) {
        size_t i, n, start = o->len; yyjson_val *btn;
        bool any = false;
        put(o, indent);
        yyjson_arr_foreach(yyjson_obj_get(b, "buttons"), i, n, btn) any |= put_button(o, btn, any);
        if (!any) {
            /* no labels: no line (take back the indent and the break) */
            while (start > 0 && o->buf[start - 1] == '\n') start--;
            o->len = start;
            if (o->cap) o->buf[start] = 0;
        }
        return;
    } else if (!strcmp(t, "pageBlockRelatedArticles")) {
        put(o, indent); rich_text(o, yyjson_obj_get(b, "header"));
        size_t i, n; yyjson_val *a;
        yyjson_arr_foreach(yyjson_obj_get(b, "articles"), i, n, a) { put_break(o); put(o, indent); put(o, "• "); put(o, uc_str(a, "title")); }
        return;
    } else {
        /* the text-only blocks: title, header, paragraph, footer... */
        static const char *fields[] = {"title", "subtitle", "header", "subheader", "kicker", "text", "author", "footer"};
        for (size_t k = 0; k < sizeof fields / sizeof *fields; k++) {
            yyjson_val *f = yyjson_obj_get(b, fields[k]);
            if (f && !yyjson_is_null(f)) { put(o, indent); rich_text(o, f); break; }
        }
    }
    /* pictures, collages, details: their caption and inner blocks */
    yyjson_val *cap = yyjson_obj_get(b, "caption");
    if (cap && uc_str(cap, "@type") && !strcmp(uc_str(cap, "@type"), "pageBlockCaption")) {
        size_t before = o->len;
        put(o, " ");
        rich_text(o, yyjson_obj_get(cap, "text"));
        if (o->len == before + 1) { o->len = before; o->buf[before] = 0; }
    }
    page_blocks(o, yyjson_obj_get(b, "blocks"), indent);
}

static void page_blocks(out_t *o, yyjson_val *blocks, const char *indent) {
    size_t i, n; yyjson_val *b;
    yyjson_arr_foreach(blocks, i, n, b) page_block(o, b, indent);
}

/* Text shown for a message: its text, or a [media] label plus the caption. */
static void content_text(yyjson_val *content, char *buf, size_t cap) {
    const char *t = uc_str(content, "@type");
    const char *caption = uc_str(yyjson_obj_get(content, "caption"), "text");
    const char *label = NULL;
    if (!t) { snprintf(buf, cap, "[message]"); return; }
    if (!strcmp(t, "messageText")) {
        const char *s = uc_str(yyjson_obj_get(content, "text"), "text");
        snprintf(buf, cap, "%s", s ? s : "");
        return;
    }
    if (!strcmp(t, "messageRichMessage")) {
        out_t o = {buf, cap, 0, false};
        if (cap) buf[0] = 0;
        page_blocks(&o, yyjson_obj_get(yyjson_obj_get(content, "message"), "blocks"), "");
        if (!o.len) snprintf(buf, cap, "[message]");
        return;
    }
    if (!strcmp(t, "messageUnsupported")) {
        snprintf(buf, cap, "[a message this Telegram library can't show yet]");
        return;
    }
    if (!strcmp(t, "messageSticker")) {
        const char *e = uc_str(yyjson_obj_get(content, "sticker"), "emoji");
        snprintf(buf, cap, "[sticker %s]", e ? e : "");
        return;
    }
    if (!strcmp(t, "messageDocument")) {
        const char *f = uc_str(yyjson_obj_get(content, "document"), "file_name");
        snprintf(buf, cap, "[file %s]%s%s", f ? f : "", (caption && *caption) ? " " : "", caption ? caption : "");
        return;
    }
    if (!strcmp(t, "messagePhoto")) label = "photo";
    else if (!strcmp(t, "messageAnimation")) label = "GIF";
    else if (!strcmp(t, "messageVideo")) label = "video";
    else if (!strcmp(t, "messageVideoNote")) label = "video message";
    else if (!strcmp(t, "messageVoiceNote")) label = "voice message";
    else if (!strcmp(t, "messageAudio")) label = "audio";
    else if (!strcmp(t, "messageAnimatedEmoji")) {
        const char *e = uc_str(content, "emoji");
        snprintf(buf, cap, "%s", e ? e : "");
        return;
    } else if (!strcmp(t, "messagePoll")) {
        const char *q = uc_str(yyjson_obj_get(yyjson_obj_get(content, "poll"), "question"), "text");
        snprintf(buf, cap, "📊 %s", q ? q : "poll");
        return;
    }
    else if (!strcmp(t, "messageLocation") || !strcmp(t, "messageVenue")) label = "location";
    else if (!strcmp(t, "messageContact")) label = "contact";
    else if (!strcmp(t, "messageCall")) label = "call";
    else if (!strcmp(t, "messageChatAddMembers")) label = "joined";
    else if (!strcmp(t, "messageChatJoinByLink")) label = "joined by link";
    else if (!strcmp(t, "messageChatDeleteMember")) label = "left";
    else if (!strcmp(t, "messagePinMessage")) label = "pinned a message";
    else if (!strcmp(t, "messageChatChangeTitle")) label = "changed the title";
    else if (!strcmp(t, "messageChatChangePhoto")) label = "changed the photo";
    else label = t + (strncmp(t, "message", 7) ? 0 : 7);
    snprintf(buf, cap, "[%s]%s%s", label, (caption && *caption) ? " " : "", caption ? caption : "");
}

/* Who sent a message: a user's name, or the chat's title for channel posts. */
static const char *sender(yyjson_val *msg) {
    yyjson_val *s = yyjson_obj_get(msg, "sender_id");
    const char *t = uc_str(s, "@type");
    if (t && !strcmp(t, "messageSenderUser")) {
        const char *n = user_name(int64_of(yyjson_obj_get(s, "user_id")));
        return n ? n : "?";
    }
    chat_t *c = chat_get(int64_of(yyjson_obj_get(s, "chat_id")), false);
    return (c && c->title) ? c->title : "?";
}

/* The sender's id ("user id" or "chat id"), for avatar updates. */
static int64_t sender_id(yyjson_val *msg) {
    yyjson_val *s = yyjson_obj_get(msg, "sender_id");
    const char *t = uc_str(s, "@type");
    return int64_of(yyjson_obj_get(s, t && !strcmp(t, "messageSenderUser") ? "user_id" : "chat_id"));
}

/* The sender's small photo file id, or 0. A user who hides their photo
 * may still have a public one, which only the full profile has: asked for
 * once, it arrives later as an `avatar` event. */
static int64_t sender_photo(yyjson_val *msg) {
    yyjson_val *s = yyjson_obj_get(msg, "sender_id");
    const char *t = uc_str(s, "@type");
    if (t && !strcmp(t, "messageSenderUser")) {
        user_t *u = user_find(int64_of(yyjson_obj_get(s, "user_id")));
        if (u && !u->photo && !u->asked_full) {
            u->asked_full = true;
            char req[160];
            snprintf(req, sizeof req, "{\"@type\":\"getUserFullInfo\",\"user_id\":%" PRId64 ",\"@extra\":\"full:%" PRId64 "\"}", u->id, u->id);
            td_send(tg_client, req);
        }
        return u ? u->photo : 0;
    }
    chat_t *c = chat_get(int64_of(yyjson_obj_get(s, "chat_id")), false);
    return c ? c->photo : 0;
}

/* The smallest size of a chatPhoto (full profiles have these), or 0. */
static int64_t chat_photo_small(yyjson_val *photo) {
    yyjson_val *sizes = yyjson_obj_get(photo, "sizes"), *sz;
    size_t i, n;
    int64_t best = 0, bw = 0;
    yyjson_arr_foreach(sizes, i, n, sz) {
        int64_t w = int64_of(yyjson_obj_get(sz, "width"));
        if (!best || w < bw) { best = int64_of(yyjson_obj_get(yyjson_obj_get(sz, "photo"), "id")); bw = w; }
    }
    return best;
}

/* "key": "<file id>" when there is a picture. */
static void add_photo(yyjson_mut_doc *d, yyjson_mut_val *o, const char *key, int64_t file) {
    if (!file) return;
    char id[32];
    snprintf(id, sizeof id, "%" PRId64, file);
    yyjson_mut_obj_add_strcpy(d, o, key, id);
}

static void emit_chat(chat_t *c) {
    if (!ready || !c->title || (c->order == 0 && !c->listed)) return;
    /* it left the list (left, deleted, archived): said once */
    c->listed = c->order != 0;
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    char id[48];
    /* a topic: "<chat>:<topic>", under its chat */
    if (c->topic) snprintf(id, sizeof id, "%" PRId64 ":%d", c->id, c->topic);
    else snprintf(id, sizeof id, "%" PRId64, c->id);
    yyjson_mut_obj_add_str(d, o, "ev", "chat");
    yyjson_mut_obj_add_strcpy(d, o, "id", id);
    if (c->topic) {
        char p[32];
        snprintf(p, sizeof p, "%" PRId64, c->id);
        yyjson_mut_obj_add_strcpy(d, o, "parent", p);
    }
    if (c->forum) yyjson_mut_obj_add_bool(d, o, "forum", true);
    if (c->channel && !c->topic) yyjson_mut_obj_add_bool(d, o, "channel", true);
    yyjson_mut_obj_add_str(d, o, "title", c->title);
    yyjson_mut_obj_add_int(d, o, "order", c->order);
    if (!c->listed) yyjson_mut_obj_add_bool(d, o, "gone", true);
    yyjson_mut_obj_add_int(d, o, "unread", c->unread);
    add_photo(d, o, "photo", c->photo);
    if (c->last_text) {
        yyjson_mut_val *l = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, l, "from", c->last_from ? c->last_from : "");
        yyjson_mut_obj_add_str(d, l, "text", c->last_text);
        yyjson_mut_obj_add_int(d, l, "time", c->last_time);
        yyjson_mut_obj_add_bool(d, l, "mine", c->last_mine);
        char mid[32];
        snprintf(mid, sizeof mid, "%" PRId64, c->last_id);
        yyjson_mut_obj_add_strcpy(d, l, "id", mid);
        yyjson_mut_obj_add_val(d, o, "last", l);
    }
    uc_emit_doc(d);
}

/* A preview without a table's frame: border lines go, a row's bars become
 * spaces, runs of spaces one (in place). */
static void preview_plain(char *text) {
    char *w = text;
    for (char *line = text; *line;) {
        char *end = strchr(line, '\n');
        size_t n = end ? (size_t)(end - line) : strlen(line);
        const char *first = line;
        while (*first == ' ') first++;
        bool border = !strncmp(first, "┌", 3) || !strncmp(first, "├", 3) || !strncmp(first, "└", 3);
        if (!border) {
            if (w != text) *w++ = '\n';
            bool space = true;
            for (size_t i = 0; i < n;) {
                if (!strncmp(line + i, "│", 3)) { i += 3; if (!space) { *w++ = ' '; space = true; } continue; }
                if (line[i] == ' ') { i++; if (!space) { *w++ = ' '; space = true; } continue; }
                *w++ = line[i++];
                space = false;
            }
            while (w > text && w[-1] == ' ') w--;
        }
        line += n + (end ? 1 : 0);
    }
    *w = 0;
}

static void set_last(chat_t *c, yyjson_val *msg) {
    if (!msg || yyjson_is_null(msg)) return;
    char text[4096];
    content_text(yyjson_obj_get(msg, "content"), text, sizeof text);
    uc_trim_cut(text);
    preview_plain(text);
    set_str(&c->last_text, text);
    set_str(&c->last_from, sender(msg));
    c->last_time = int64_of(yyjson_obj_get(msg, "date"));
    c->last_id = int64_of(yyjson_obj_get(msg, "id"));
    c->last_mine = yyjson_get_bool(yyjson_obj_get(msg, "is_outgoing"));
}

/* Main-list order from a positions array or a single position. */
static void take_position(chat_t *c, yyjson_val *pos) {
    const char *list = uc_str(yyjson_obj_get(pos, "list"), "@type");
    if (list && !strcmp(list, "chatListMain")) c->order = int64_of(yyjson_obj_get(pos, "order"));
}

static void take_positions(chat_t *c, yyjson_val *arr) {
    size_t i, n;
    yyjson_val *p;
    /* all of them: a list that isn't there has lost the chat (left, deleted) */
    if (yyjson_is_arr(arr)) c->order = 0;
    yyjson_arr_foreach(arr, i, n, p) take_position(c, p);
}

/* Pictures the UI can show as a still: jpeg/png/webp/gif files. */
static bool still_format(yyjson_val *thumb) {
    const char *f = uc_str(yyjson_obj_get(thumb, "format"), "@type");
    return f && (!strcmp(f, "thumbnailFormatJpeg") || !strcmp(f, "thumbnailFormatPng") ||
                 !strcmp(f, "thumbnailFormatWebp") || !strcmp(f, "thumbnailFormatGif"));
}

/* "path" on m when the file is on disk */
static void add_path(yyjson_mut_doc *d, yyjson_mut_val *m, yyjson_val *file) {
    yyjson_val *local = yyjson_obj_get(file, "local");
    const char *path = uc_str(local, "path");
    if (yyjson_get_bool(yyjson_obj_get(local, "is_downloading_completed")) && path && *path)
        yyjson_mut_obj_add_strcpy(d, m, "path", path);
}

/* {"kind","file","w","h","path"?} for a TDLib file object. */
static yyjson_mut_val *add_media(yyjson_mut_doc *d, yyjson_mut_val *o, const char *kind, yyjson_val *file, int64_t w, int64_t h) {
    if (!file) return NULL;
    yyjson_mut_val *m = yyjson_mut_obj(d);
    char id[32];
    snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(file, "id")));
    yyjson_mut_obj_add_str(d, m, "kind", kind);
    yyjson_mut_obj_add_strcpy(d, m, "file", id);
    yyjson_mut_obj_add_int(d, m, "w", w);
    yyjson_mut_obj_add_int(d, m, "h", h);
    add_path(d, m, file);
    yyjson_mut_obj_add_val(d, o, "media", m);
    return m;
}

/* "anim": {"file","format"} on a media object: the moving version of a
 * sticker or GIF, played by the UI (`format` tgs, webm or mp4). */
static void add_anim(yyjson_mut_doc *d, yyjson_mut_val *m, yyjson_val *file, const char *format) {
    if (!m || !file) return;
    /* big GIFs stay still: downloading them all costs too much */
    if (int64_of(yyjson_obj_get(file, "size")) > 8 * 1024 * 1024) return;
    yyjson_mut_val *a = yyjson_mut_obj(d);
    char id[32];
    snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(file, "id")));
    yyjson_mut_obj_add_strcpy(d, a, "file", id);
    yyjson_mut_obj_add_str(d, a, "format", format);
    add_path(d, a, file);
    yyjson_mut_obj_add_val(d, m, "anim", a);
}

/* "play": {"file","duration","size"} on a media object: the whole video,
 * round video, voice or audio file, downloaded when the UI plays it. */
static void add_play(yyjson_mut_doc *d, yyjson_mut_val *m, yyjson_val *file, int64_t duration) {
    if (!m || !file) return;
    yyjson_mut_val *a = yyjson_mut_obj(d);
    char id[32];
    snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(file, "id")));
    yyjson_mut_obj_add_strcpy(d, a, "file", id);
    yyjson_mut_obj_add_int(d, a, "duration", duration);
    yyjson_mut_obj_add_int(d, a, "size", int64_of(yyjson_obj_get(file, "size")));
    add_path(d, a, file);
    yyjson_mut_obj_add_val(d, m, "play", a);
}

/* A media object without a picture (voice, audio): {"kind","file":""}. */
static yyjson_mut_val *add_sound(yyjson_mut_doc *d, yyjson_mut_val *o, const char *kind, int64_t w, int64_t h) {
    yyjson_mut_val *m = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, m, "kind", kind);
    yyjson_mut_obj_add_str(d, m, "file", "");
    yyjson_mut_obj_add_int(d, m, "w", w);
    yyjson_mut_obj_add_int(d, m, "h", h);
    yyjson_mut_obj_add_val(d, o, "media", m);
    return m;
}

/* A sticker object as "media" on `o`. */
static void sticker_media(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *st) {
    const char *f = uc_str(yyjson_obj_get(st, "format"), "@type");
    yyjson_val *thumb = yyjson_obj_get(st, "thumbnail");
    int64_t w = int64_of(yyjson_obj_get(st, "width")), h = int64_of(yyjson_obj_get(st, "height"));
    if (f && !strcmp(f, "stickerFormatWebp"))
        add_media(d, o, "sticker", yyjson_obj_get(st, "sticker"), w, h);
    else { /* animated: a still first, the moving one on top */
        yyjson_mut_val *m = thumb && still_format(thumb) ? add_media(d, o, "sticker", yyjson_obj_get(thumb, "file"), w, h)
                                                         : add_sound(d, o, "sticker", w, h);
        add_anim(d, m, yyjson_obj_get(st, "sticker"), f && !strcmp(f, "stickerFormatTgs") ? "tgs" : "webm");
    }
}

/* An animation (GIF) object as "media" on `o`. */
static void gif_media(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *an) {
    yyjson_val *thumb = yyjson_obj_get(an, "thumbnail");
    int64_t w = int64_of(yyjson_obj_get(an, "width")), h = int64_of(yyjson_obj_get(an, "height"));
    yyjson_mut_val *m = thumb && still_format(thumb) ? add_media(d, o, "gif", yyjson_obj_get(thumb, "file"), w, h)
                                                     : add_sound(d, o, "gif", w, h);
    add_anim(d, m, yyjson_obj_get(an, "animation"), "mp4");
}

/* A reaction's name for the UI: the emoji, "custom:<id>" (a custom emoji:
 * a small sticker, asked for with custom_emoji) or "paid" (stars). */
static const char *reaction_name(yyjson_val *type) {
    static char buf[48];
    const char *t = uc_str(type, "@type");
    if (t && !strcmp(t, "reactionTypeEmoji")) return uc_str(type, "emoji");
    if (t && !strcmp(t, "reactionTypePaid")) return "paid";
    if (t && !strcmp(t, "reactionTypeCustomEmoji")) {
        snprintf(buf, sizeof buf, "custom:%" PRId64, int64_of(yyjson_obj_get(type, "custom_emoji_id")));
        return buf;
    }
    return "custom";
}

/* Custom emoji (by id, comma separated) as stickers: `custom_emoji` events. */
void tg_cmd_custom_emoji(const char *ids) {
    char req[4096];
    int n = snprintf(req, sizeof req, "{\"@type\":\"getCustomEmojiStickers\",\"@extra\":\"emoji\",\"custom_emoji_ids\":[");
    for (const char *p = ids; *p && n < (int)sizeof req - 64;) {
        char *end;
        long long id = strtoll(p, &end, 10);
        if (end == p) break;
        n += snprintf(req + n, sizeof req - n, "%s%lld", req[n - 1] == '[' ? "" : ",", id);
        p = *end == ',' ? end + 1 : end;
    }
    snprintf(req + n, sizeof req - n, "]}");
    td_send(tg_client, req);
}

/* "reactions": [{"emoji","count","mine"}] from a messageInteractionInfo. */
static void add_reactions(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *info) {
    yyjson_val *list = yyjson_obj_get(yyjson_obj_get(info, "reactions"), "reactions");
    yyjson_mut_val *arr = yyjson_mut_arr(d);
    size_t i, n;
    yyjson_val *r;
    yyjson_arr_foreach(list, i, n, r) {
        const char *name = reaction_name(yyjson_obj_get(r, "type"));
        if (!name) continue;
        yyjson_mut_val *x = yyjson_mut_obj(d);
        yyjson_mut_obj_add_strcpy(d, x, "emoji", name);
        yyjson_mut_obj_add_int(d, x, "count", int64_of(yyjson_obj_get(r, "total_count")));
        yyjson_mut_obj_add_bool(d, x, "mine", yyjson_get_bool(yyjson_obj_get(r, "is_chosen")));
        yyjson_mut_arr_append(arr, x);
    }
    yyjson_mut_obj_add_val(d, o, "reactions", arr);
}

/* The sticker and GIF picker: `{"ev":"stickers","section","title","items"}`,
 * each item {"send": file id to send, "kind", "w", "h", "emoji",
 * "duration", "media"}. */
static void emit_pick(const char *section, const char *title, yyjson_val *arr, bool gifs) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "stickers");
    yyjson_mut_obj_add_strcpy(d, e, "section", section);
    yyjson_mut_obj_add_strcpy(d, e, "title", title);
    yyjson_mut_val *items = yyjson_mut_arr(d);
    size_t i, n;
    yyjson_val *x;
    yyjson_arr_foreach(arr, i, n, x) {
        yyjson_val *file = yyjson_obj_get(x, gifs ? "animation" : "sticker");
        if (!file) continue;
        yyjson_mut_val *it = yyjson_mut_obj(d);
        char id[32];
        snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(file, "id")));
        yyjson_mut_obj_add_strcpy(d, it, "send", id);
        yyjson_mut_obj_add_str(d, it, "kind", gifs ? "gif" : "sticker");
        yyjson_mut_obj_add_int(d, it, "w", int64_of(yyjson_obj_get(x, "width")));
        yyjson_mut_obj_add_int(d, it, "h", int64_of(yyjson_obj_get(x, "height")));
        yyjson_mut_obj_add_int(d, it, "duration", int64_of(yyjson_obj_get(x, "duration")));
        const char *emoji = uc_str(x, "emoji");
        if (emoji) yyjson_mut_obj_add_strcpy(d, it, "emoji", emoji);
        if (gifs) gif_media(d, it, x);
        else sticker_media(d, it, x);
        yyjson_mut_arr_append(items, it);
    }
    yyjson_mut_obj_add_val(d, e, "items", items);
    uc_emit_doc(d);
}

/* The picture to show for a message, if it has one. */
static void message_media(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *content) {
    const char *t = uc_str(content, "@type");
    if (!t) return;
    if (!strcmp(t, "messagePhoto")) {
        /* the biggest size up to 1280 px wide ('x' is 800, 'y' 1280) */
        yyjson_val *sizes = yyjson_obj_get(yyjson_obj_get(content, "photo"), "sizes"), *s, *best = NULL;
        size_t i, n;
        int64_t bw = 0;
        yyjson_arr_foreach(sizes, i, n, s) {
            int64_t w = int64_of(yyjson_obj_get(s, "width"));
            if ((w <= 1280 && w > bw) || !best) { best = s; bw = w; }
        }
        if (best)
            add_media(d, o, "photo", yyjson_obj_get(best, "photo"), bw, int64_of(yyjson_obj_get(best, "height")));
    } else if (!strcmp(t, "messageSticker")) {
        sticker_media(d, o, yyjson_obj_get(content, "sticker"));
    } else if (!strcmp(t, "messageAnimation") || !strcmp(t, "messageVideo") || !strcmp(t, "messageVideoNote")) {
        const char *key = !strcmp(t, "messageAnimation") ? "animation" : !strcmp(t, "messageVideo") ? "video" : "video_note";
        yyjson_val *thumb = yyjson_obj_get(yyjson_obj_get(content, key), "thumbnail");
        yyjson_val *v = yyjson_obj_get(content, key);
        const char *kind = !strcmp(t, "messageAnimation") ? "gif" : !strcmp(t, "messageVideo") ? "video" : "round";
        yyjson_mut_val *m = NULL;
        if (thumb && still_format(thumb))
            m = add_media(d, o, kind, yyjson_obj_get(thumb, "file"),
                          int64_of(yyjson_obj_get(thumb, "width")), int64_of(yyjson_obj_get(thumb, "height")));
        else { /* no still picture (GIFs often have an MPEG4 preview): the moving one only */
            int64_t len = int64_of(yyjson_obj_get(v, "length"));
            m = add_sound(d, o, kind, len ? len : int64_of(yyjson_obj_get(v, "width")), len ? len : int64_of(yyjson_obj_get(v, "height")));
        }
        if (!strcmp(t, "messageAnimation"))
            add_anim(d, m, yyjson_obj_get(v, "animation"), "mp4");
        else
            add_play(d, m, yyjson_obj_get(v, "video"), int64_of(yyjson_obj_get(v, "duration")));
    } else if (!strcmp(t, "messageVoiceNote")) {
        yyjson_val *v = yyjson_obj_get(content, "voice_note");
        add_play(d, add_sound(d, o, "voice", 0, 0), yyjson_obj_get(v, "voice"), int64_of(yyjson_obj_get(v, "duration")));
    } else if (!strcmp(t, "messageAudio")) {
        yyjson_val *v = yyjson_obj_get(content, "audio");
        add_play(d, add_sound(d, o, "audio", 0, 0), yyjson_obj_get(v, "audio"), int64_of(yyjson_obj_get(v, "duration")));
    }
}

/* A bot's buttons under its message: "buttons": rows of {"text","kind",
 * "data"} (kind callback | url | switch | copy | other); or its keyboard in
 * place of ours: "keyboard": rows of texts; "keyboard_off": it's gone. */
static void add_markup(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *msg) {
    yyjson_val *rm = yyjson_obj_get(msg, "reply_markup");
    const char *t = uc_str(rm, "@type");
    if (!t) return;
    size_t i, n, j, m;
    yyjson_val *row, *b;
    if (!strcmp(t, "replyMarkupInlineKeyboard")) {
        yyjson_mut_val *rows = yyjson_mut_arr(d);
        yyjson_arr_foreach(yyjson_obj_get(rm, "rows"), i, n, row) {
            yyjson_mut_val *r = yyjson_mut_arr(d);
            yyjson_arr_foreach(row, j, m, b) {
                yyjson_val *ty = yyjson_obj_get(b, "type");
                const char *bt = uc_str(ty, "@type");
                const char *kind = "other", *data = "";
                if (bt && !strcmp(bt, "inlineKeyboardButtonTypeCallback")) kind = "callback", data = uc_str(ty, "data");
                else if (bt && (!strcmp(bt, "inlineKeyboardButtonTypeUrl") || !strcmp(bt, "inlineKeyboardButtonTypeLoginUrl") || !strcmp(bt, "inlineKeyboardButtonTypeWebApp")))
                    kind = "url", data = uc_str(ty, "url");
                else if (bt && !strcmp(bt, "inlineKeyboardButtonTypeSwitchInline")) {
                    /* "@bot query": the line to write (the bot sent this, or via it) */
                    static char sw[600];
                    int64_t bid = int64_of(yyjson_obj_get(msg, "via_bot_user_id"));
                    if (!bid) bid = int64_of(yyjson_obj_get(yyjson_obj_get(msg, "sender_id"), "user_id"));
                    user_t *bu = user_find(bid);
                    snprintf(sw, sizeof sw, "@%s %s", bu && bu->username ? bu->username : "", uc_str(ty, "query") ? uc_str(ty, "query") : "");
                    kind = "switch", data = sw;
                }
                else if (bt && !strcmp(bt, "inlineKeyboardButtonTypeCopyText")) kind = "copy", data = uc_str(ty, "text");
                yyjson_mut_val *x = yyjson_mut_obj(d);
                yyjson_mut_obj_add_strcpy(d, x, "text", uc_str(b, "text") ? uc_str(b, "text") : "");
                yyjson_mut_obj_add_str(d, x, "kind", kind);
                yyjson_mut_obj_add_strcpy(d, x, "data", data ? data : "");
                yyjson_mut_arr_append(r, x);
            }
            yyjson_mut_arr_append(rows, r);
        }
        yyjson_mut_obj_add_val(d, o, "buttons", rows);
    } else if (!strcmp(t, "replyMarkupShowKeyboard")) {
        yyjson_mut_val *rows = yyjson_mut_arr(d);
        yyjson_arr_foreach(yyjson_obj_get(rm, "rows"), i, n, row) {
            yyjson_mut_val *r = yyjson_mut_arr(d);
            yyjson_arr_foreach(row, j, m, b) yyjson_mut_arr_add_strcpy(d, r, uc_str(b, "text") ? uc_str(b, "text") : "");
            yyjson_mut_arr_append(rows, r);
        }
        yyjson_mut_obj_add_val(d, o, "keyboard", rows);
    } else if (!strcmp(t, "replyMarkupRemoveKeyboard")) {
        yyjson_mut_obj_add_bool(d, o, "keyboard_off", true);
    }
}

/* a callback button pressed: the bot's answer (a note, or a link) comes back
 * as a `bot_answer` event */
void tg_cmd_press(int64_t chat, int64_t msg, const char *data) {
    char req[2400];
    snprintf(req, sizeof req,
             "{\"@type\":\"getCallbackQueryAnswer\",\"@extra\":\"press\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64
             ",\"payload\":{\"@type\":\"callbackQueryPayloadData\",\"data\":\"%s\"}}",
             chat, msg, data ? data : "");
    td_send(tg_client, req);
}

/* a bot's commands, for / (its chat, or the bots of a group): a `commands`
 * event */
void tg_cmd_commands(const char *uichat) {
    int64_t chat = strtoll(uichat, NULL, 10);
    tg_lock();
    chat_t *c = chat_get(chat, false);
    int64_t user = c && c->kind == 'u' ? c->kind_id : 0;
    tg_unlock();
    char req[300];
    if (user) {
        snprintf(req, sizeof req, "{\"@type\":\"getUserFullInfo\",\"@extra\":\"cmds:%s\",\"user_id\":%" PRId64 "}", uichat, user);
        td_send(tg_client, req);
    }
}

/* polls on screen: poll id → its message, so a vote anywhere refreshes it */
static struct { int64_t poll, chat, msg; } polls[256];
static int npolls;

/* "poll": {"question","options":[{"id","text","votes","percent","mine"}],
 * "total","multiple","quiz","closed"} */
static void add_poll(yyjson_mut_doc *d, yyjson_mut_val *o, yyjson_val *msg) {
    yyjson_val *content = yyjson_obj_get(msg, "content");
    const char *ct = uc_str(content, "@type");
    if (!ct || strcmp(ct, "messagePoll")) return;
    yyjson_val *p = yyjson_obj_get(content, "poll");
    int64_t pid = int64_of(yyjson_obj_get(p, "id"));
    int64_t chat = int64_of(yyjson_obj_get(msg, "chat_id")), mid = int64_of(yyjson_obj_get(msg, "id"));
    int k;
    for (k = 0; k < npolls && polls[k].poll != pid; k++)
        ;
    if (k == npolls) {
        k = npolls < 256 ? npolls++ : (int)(pid % 256 + 256) % 256;
        polls[k].poll = pid;
    }
    polls[k].chat = chat;
    polls[k].msg = mid;
    yyjson_mut_val *x = yyjson_mut_obj(d), *opts = yyjson_mut_arr(d);
    yyjson_mut_obj_add_strcpy(d, x, "question", uc_str(yyjson_obj_get(p, "question"), "text") ? uc_str(yyjson_obj_get(p, "question"), "text") : "");
    size_t i, n;
    yyjson_val *op;
    yyjson_arr_foreach(yyjson_obj_get(p, "options"), i, n, op) {
        yyjson_mut_val *y = yyjson_mut_obj(d);
        char id[24];
        snprintf(id, sizeof id, "%zu", i);
        yyjson_mut_obj_add_strcpy(d, y, "id", id);
        yyjson_mut_obj_add_strcpy(d, y, "text", uc_str(yyjson_obj_get(op, "text"), "text") ? uc_str(yyjson_obj_get(op, "text"), "text") : "");
        yyjson_mut_obj_add_int(d, y, "votes", int64_of(yyjson_obj_get(op, "voter_count")));
        yyjson_mut_obj_add_int(d, y, "percent", int64_of(yyjson_obj_get(op, "vote_percentage")));
        yyjson_mut_obj_add_bool(d, y, "mine", yyjson_get_bool(yyjson_obj_get(op, "is_chosen")));
        yyjson_mut_arr_append(opts, y);
    }
    yyjson_mut_obj_add_val(d, x, "options", opts);
    yyjson_mut_obj_add_int(d, x, "total", int64_of(yyjson_obj_get(p, "total_voter_count")));
    yyjson_mut_obj_add_bool(d, x, "multiple", yyjson_get_bool(yyjson_obj_get(p, "allows_multiple_answers")));
    const char *pt = uc_str(yyjson_obj_get(p, "type"), "@type");
    yyjson_mut_obj_add_bool(d, x, "quiz", pt && !strcmp(pt, "pollTypeQuiz"));
    yyjson_mut_obj_add_bool(d, x, "closed", yyjson_get_bool(yyjson_obj_get(p, "is_closed")));
    yyjson_mut_obj_add_val(d, o, "poll", x);
}

void tg_cmd_vote(int64_t chat, int64_t msg, yyjson_val *options) {
    size_t cap = 200 + 24 * yyjson_arr_size(options);
    char *req = malloc(cap);
    int n = snprintf(req, cap, "{\"@type\":\"setPollAnswer\",\"@extra\":\"vote\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64 ",\"option_ids\":[", chat, msg);
    size_t i, k;
    yyjson_val *v;
    yyjson_arr_foreach(options, i, k, v) {
        const char *sv = yyjson_get_str(v);
        long long o = sv ? strtoll(sv, NULL, 10) : yyjson_get_sint(v);
        n += snprintf(req + n, cap - n, "%s%lld", i ? "," : "", o);
    }
    snprintf(req + n, cap - n, "]}");
    td_send(tg_client, req);
    free(req);
}

/* `context`: fetched only because another message replies to it; the UI
 * keeps it aside instead of in the history. */
/* a topic's place among its siblings: the newest message first (pinned
 * ones too: the user wants the latest on top) */
static void topic_order(chat_t *t, bool pinned) {
    (void)pinned;
    t->order = t->last_time > 0 ? t->last_time : 1;
}

/* the forum topic a message is in (0 = not in a forum) */
static int32_t msg_topic(yyjson_val *msg) {
    yyjson_val *t = yyjson_obj_get(msg, "topic_id");
    const char *tt = uc_str(t, "@type");
    if (!tt || strcmp(tt, "messageTopicForum")) return 0;
    chat_t *c = chat_get(int64_of(yyjson_obj_get(msg, "chat_id")), false);
    if (!c || !c->forum) return 0;
    return (int32_t)int64_of(yyjson_obj_get(t, "forum_topic_id"));
}

/* the `for` of the messages being emitted (TDLib's thread only) */
static const char *answering;
/* the message is one `find` came upon: "messages" or "files" */
static const char *finding;

/* A chat's (or topic's) notification settings; what it leaves to others is
 * looked up when a message comes, since those change on their own. */
static void take_notify(chat_t *c, yyjson_val *s) {
    if (!yyjson_is_obj(s)) return;
    c->own_mute = !yyjson_get_bool(yyjson_obj_get(s, "use_default_mute_for"));
    c->mute_until = (int64_t)time(NULL) + int64_of(yyjson_obj_get(s, "mute_for"));
    c->own_preview = !yyjson_get_bool(yyjson_obj_get(s, "use_default_show_preview"));
    c->preview = yyjson_get_bool(yyjson_obj_get(s, "show_preview"));
    c->own_mentions = !yyjson_get_bool(yyjson_obj_get(s, "use_default_disable_mention_notifications"));
    c->no_mentions = yyjson_get_bool(yyjson_obj_get(s, "disable_mention_notifications"));
}

/* the message just came in (not history, an edit, or one asked for) */
static bool just_came;

/* Whether the user's Telegram settings let a new message notify;
 * *preview: and show what it says. */
static bool notifies(yyjson_val *msg, bool *preview) {
    chat_t *c = chat_get(int64_of(yyjson_obj_get(msg, "chat_id")), false);
    if (!c || yyjson_get_bool(yyjson_obj_get(msg, "is_outgoing"))) return false;
    /* a group or channel only looked at, or in the archive; (a person's
     * first message may come before the chat's place in the list) */
    if (c->kind != 'u' && !c->order) return false;
    const char *ct = uc_str(yyjson_obj_get(msg, "content"), "@type");
    if (ct && !strcmp(ct, "messageContactRegistered")) return false;
    int s = c->kind == 'u' ? 0 : c->channel ? 2 : 1;
    int32_t topic = msg_topic(msg);
    chat_t *t = topic ? topic_get(c->id, topic, false) : NULL;
    if (!t) t = c;
    int64_t until = t->own_mute ? t->mute_until : c->own_mute ? c->mute_until : scopes[s].mute_until;
    *preview = t->own_preview ? t->preview : c->own_preview ? c->preview : !scopes[s].no_preview;
    if (until <= (int64_t)time(NULL)) return true;
    /* muted: still when it is to us */
    bool none = t->own_mentions ? t->no_mentions : c->own_mentions ? c->no_mentions : scopes[s].no_mentions;
    return s == 1 && !none && yyjson_get_bool(yyjson_obj_get(msg, "contains_unread_mention"));
}

static void emit_message_as(yyjson_val *msg, const char *replaces, bool context) {
    char text[16384], id[32], chat[48];
    content_text(yyjson_obj_get(msg, "content"), text, sizeof text);
    uc_trim_cut(text);
    snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(msg, "id")));
    int64_t cid = int64_of(yyjson_obj_get(msg, "chat_id"));
    int32_t topic = msg_topic(msg);
    if (topic) snprintf(chat, sizeof chat, "%" PRId64 ":%d", cid, topic);
    else snprintf(chat, sizeof chat, "%" PRId64, cid);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "message");
    yyjson_mut_obj_add_strcpy(d, o, "chat", chat);
    yyjson_mut_obj_add_strcpy(d, o, "id", id);
    if (replaces) yyjson_mut_obj_add_strcpy(d, o, "replaces", replaces);
    if (answering) yyjson_mut_obj_add_strcpy(d, o, "for", answering);
    if (finding) {
        /* the window may not have the chat (archived, or only seen now) */
        chat_t *fc = chat_get(cid, false);
        yyjson_mut_obj_add_str(d, o, "in", finding);
        if (fc && fc->title) yyjson_mut_obj_add_strcpy(d, o, "chat_title", fc->title);
        if (fc) add_photo(d, o, "chat_photo", fc->photo);
        if (fc && fc->channel) yyjson_mut_obj_add_bool(d, o, "channel", true);
    }
    yyjson_mut_obj_add_strcpy(d, o, "from", sender(msg));
    yyjson_mut_obj_add_bool(d, o, "mine", yyjson_get_bool(yyjson_obj_get(msg, "is_outgoing")));
    if (yyjson_get_bool(yyjson_obj_get(msg, "is_outgoing"))) {
        /* ours: on its way, failed, sent, or read by the others */
        const char *ss = uc_str(yyjson_obj_get(msg, "sending_state"), "@type");
        chat_t *rc = chat_get(int64_of(yyjson_obj_get(msg, "chat_id")), false);
        const char *st = ss && !strcmp(ss, "messageSendingStatePending") ? "sending"
                       : ss && !strcmp(ss, "messageSendingStateFailed") ? "failed"
                       : rc && rc->read_out >= int64_of(yyjson_obj_get(msg, "id")) ? "read" : "sent";
        yyjson_mut_obj_add_str(d, o, "status", st);
        /* for finding wrong ticks: a chat whose read mark we never got */
        if (!strcmp(st, "sent") && (!rc || !rc->read_out)) {
            static int64_t told[64];
            int64_t cid = int64_of(yyjson_obj_get(msg, "chat_id"));
            int k;
            for (k = 0; k < 64 && told[k] && told[k] != cid; k++)
                ;
            if (k < 64 && !told[k]) {
                told[k] = cid;
                fprintf(stderr, "status: chat %" PRId64 " has no read mark (%s)\n", cid, rc ? "chat known" : "chat unknown");
            }
        }
    }
    yyjson_mut_obj_add_strcpy(d, o, "text", text);
    /* forwarded: from whom (a person, a hidden person, a group or channel) */
    yyjson_val *fwd = yyjson_obj_get(msg, "forward_info");
    if (fwd && !yyjson_is_null(fwd)) {
        yyjson_val *og = yyjson_obj_get(fwd, "origin");
        const char *ot = uc_str(og, "@type");
        char from[300] = "";
        int64_t fpic = 0;
        if (ot && !strcmp(ot, "messageOriginUser")) {
            int64_t fu = int64_of(yyjson_obj_get(og, "sender_user_id"));
            const char *n = user_name(fu);
            snprintf(from, sizeof from, "%s", n ? n : "");
            user_t *uu = user_find(fu);
            if (uu) fpic = uu->photo;
        } else if (ot && !strcmp(ot, "messageOriginHiddenUser")) {
            snprintf(from, sizeof from, "%s", uc_str(og, "sender_name") ? uc_str(og, "sender_name") : "");
        } else if (ot && (!strcmp(ot, "messageOriginChat") || !strcmp(ot, "messageOriginChannel"))) {
            chat_t *fc = chat_get(int64_of(yyjson_obj_get(og, !strcmp(ot, "messageOriginChat") ? "sender_chat_id" : "chat_id")), false);
            const char *sig = uc_str(og, "author_signature");
            snprintf(from, sizeof from, "%s%s%s", fc && fc->title ? fc->title : "a channel", sig && *sig ? " · " : "", sig && *sig ? sig : "");
            if (fc) fpic = fc->photo;
        }
        yyjson_mut_obj_add_strcpy(d, o, "forwarded", from);
        /* their picture, for beside it */
        add_photo(d, o, "forwarded_avatar", fpic);
    }
    yyjson_mut_obj_add_int(d, o, "time", int64_of(yyjson_obj_get(msg, "date")));
    add_photo(d, o, "avatar", sender_photo(msg));
    char sid[32];
    snprintf(sid, sizeof sid, "%" PRId64, sender_id(msg));
    yyjson_mut_obj_add_strcpy(d, o, "sender", sid);
    /* the member's tag in this group (Telegram shows it beside the name) */
    if (int64_of(yyjson_obj_get(msg, "edit_date")) > 0) yyjson_mut_obj_add_bool(d, o, "edited", true);
    add_reactions(d, o, yyjson_obj_get(msg, "interaction_info"));
    const char *tag = uc_str(msg, "sender_tag");
    if (tag && *tag) yyjson_mut_obj_add_strcpy(d, o, "tag", tag);
    message_media(d, o, yyjson_obj_get(msg, "content"));
    add_poll(d, o, msg);
    add_markup(d, o, msg);
    yyjson_val *rt = yyjson_obj_get(msg, "reply_to");
    const char *rtt = uc_str(rt, "@type");
    if (rtt && !strcmp(rtt, "messageReplyToMessage")) {
        int64_t rchat = int64_of(yyjson_obj_get(rt, "chat_id")), rid = int64_of(yyjson_obj_get(rt, "message_id"));
        if (rid && (!rchat || rchat == int64_of(yyjson_obj_get(msg, "chat_id")))) {
            char r[32];
            snprintf(r, sizeof r, "%" PRId64, rid);
            yyjson_mut_obj_add_strcpy(d, o, "reply_to", r);
        }
        /* a quoted part of it, when the sender picked one */
        const char *q = uc_str(yyjson_obj_get(yyjson_obj_get(rt, "quote"), "text"), "text");
        if (q && *q) yyjson_mut_obj_add_strcpy(d, o, "quote", q);
    }
    if (context) yyjson_mut_obj_add_bool(d, o, "context", true);
    bool preview = true;
    if (just_came && notifies(msg, &preview)) yyjson_mut_obj_add_str(d, o, "notify", preview ? "text" : "name");
    uc_emit_doc(d);
}

static void emit_message(yyjson_val *msg, const char *replaces) {
    emit_message_as(msg, replaces, false);
}

/* Commands with an id carry it at the end of their @extra, after "\x1f". The
 * hub's ids are short and plain; anything else counts as none, since it goes
 * into the request as it is. */
#define ID_SEP '\x1f'
const char *tg_extra_id(const char *extra) {
    const char *p = extra ? strrchr(extra, ID_SEP) : NULL;
    return p && p[1] ? p + 1 : NULL;
}

/* the id as it goes into JSON: "\u001f<id>", or "" */
static void id_json(char *out, size_t cap, const char *id) {
    *out = 0;
    if (!id || !*id || strlen(id) > 60) return;
    for (const char *p = id; *p; p++)
        if (!((*p >= 'a' && *p <= 'z') || (*p >= 'A' && *p <= 'Z') || (*p >= '0' && *p <= '9') || strchr(":._-", *p))) return;
    snprintf(out, cap, "\\u001f%s", id);
}

/* offset: below 0, that many of the messages are newer than `from`; more:
 * how many still to ask for when these don't do (0 = this once) */
static void request_history_at(int64_t chat, int32_t topic, int64_t from, int offset, int limit, int more, const char *id) {
    char req[420], tail[80];
    id_json(tail, sizeof tail, id);
    if (topic)
        snprintf(req, sizeof req,
                 "{\"@type\":\"getForumTopicHistory\",\"chat_id\":%" PRId64 ",\"forum_topic_id\":%d,\"from_message_id\":%" PRId64
                 ",\"offset\":%d,\"limit\":%d,\"@extra\":\"hist:%" PRId64 ":%d:%d%s\"}",
                 chat, topic, from, offset, limit, chat, more, topic, tail);
    else
        snprintf(req, sizeof req,
                 "{\"@type\":\"getChatHistory\",\"chat_id\":%" PRId64 ",\"from_message_id\":%" PRId64
                 ",\"offset\":%d,\"limit\":%d,\"only_local\":false,\"@extra\":\"hist:%" PRId64 ":%d:0%s\"}",
                 chat, from, offset, limit, chat, more, tail);
    td_send(tg_client, req);
}

static void request_history(int64_t chat, int32_t topic, int64_t from, int left, const char *id) {
    request_history_at(chat, topic, from, 0, left > 100 ? 100 : left, left, id);
}

static void on_history(yyjson_val *o, const char *extra) {
    int64_t chat = 0;
    int left = 0, topic = 0;
    if (sscanf(extra, "hist:%" SCNd64 ":%d:%d", &chat, &left, &topic) < 2) return;
    yyjson_val *msgs = yyjson_obj_get(o, "messages");
    size_t i, n, got = yyjson_arr_size(msgs);
    yyjson_val *m;
    int64_t oldest = 0;
    answering = tg_extra_id(extra);
    yyjson_arr_foreach(msgs, i, n, m) {
        if (yyjson_is_null(m)) continue;
        emit_message(m, NULL);
        oldest = int64_of(yyjson_obj_get(m, "id"));
    }
    answering = NULL;
    left -= (int)got;
    /* TDLib often answers with only what it has locally; ask on until done */
    if (got > 0 && left > 0 && oldest) {
        request_history(chat, topic, oldest, left, tg_extra_id(extra));
        return;
    }
    char id[48];
    if (topic) snprintf(id, sizeof id, "%" PRId64 ":%d", chat, topic);
    else snprintf(id, sizeof id, "%" PRId64, chat);
    if (tg_extra_id(extra)) uc_emit("history_done", "chat", id, "for", tg_extra_id(extra), NULL);
    else uc_emit("history_done", "chat", id, NULL);
}

/* ---- search ----
 * @extra: "srch:<left>:<chat, 0 = all>:<topic>\n<query>\x1f<id>" */

/* from: the next_from_message_id in a chat, or the next_offset over all */
static void request_search(int64_t chat, int32_t topic, const char *query, const char *from, int left, const char *id) {
    size_t n = strlen(query) + 160;
    char *extra = malloc(n);
    snprintf(extra, n, "srch:%d:%" PRId64 ":%d\n%s%c%s", left, chat, topic, query, ID_SEP, id ? id : "");
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", chat ? "searchChatMessages" : "searchMessages");
    yyjson_mut_obj_add_str(d, o, "@extra", extra);
    yyjson_mut_obj_add_str(d, o, "query", query);
    yyjson_mut_obj_add_int(d, o, "limit", left > 100 ? 100 : left);
    if (chat) {
        yyjson_mut_obj_add_int(d, o, "chat_id", chat);
        yyjson_mut_obj_add_int(d, o, "from_message_id", strtoll(from, NULL, 10));
        yyjson_mut_obj_add_int(d, o, "offset", 0);
        if (topic) {
            yyjson_mut_val *t = yyjson_mut_obj(d);
            yyjson_mut_obj_add_str(d, t, "@type", "messageTopicForum");
            yyjson_mut_obj_add_int(d, t, "forum_topic_id", topic);
            yyjson_mut_obj_add_val(d, o, "topic_id", t);
        }
    } else {
        yyjson_mut_obj_add_str(d, o, "offset", from);
    }
    char *s = yyjson_mut_write(d, 0, NULL);
    if (s) td_send(tg_client, s);
    else uc_error_for(id, "search: the text is not valid UTF-8");
    free(s);
    yyjson_mut_doc_free(d);
    free(extra);
}

/* foundChatMessages or foundMessages */
static void on_found(yyjson_val *o, const char *extra) {
    int64_t chat = 0;
    int left = 0, topic = 0;
    const char *q = strchr(extra, '\n'), *end = strrchr(extra, ID_SEP), *id = tg_extra_id(extra);
    if (sscanf(extra, "srch:%d:%" SCNd64 ":%d", &left, &chat, &topic) < 3 || !q || !end || end < q) return;
    size_t i, n;
    yyjson_val *m, *msgs = yyjson_obj_get(o, "messages");
    answering = id;
    yyjson_arr_foreach(msgs, i, n, m) {
        if (yyjson_is_null(m) || left <= 0) continue;
        emit_message(m, NULL);
        left--;
    }
    answering = NULL;
    char from[32];
    const char *next = uc_str(o, "next_offset");
    if (chat) {
        int64_t nx = int64_of(yyjson_obj_get(o, "next_from_message_id"));
        snprintf(from, sizeof from, "%" PRId64, nx);
        next = nx ? from : NULL;
    }
    if (left > 0 && next && *next) {
        char *query = strndup(q + 1, (size_t)(end - q - 1));
        request_search(chat, topic, query, next, left, id);
        free(query);
        return;
    }
    uc_emit("search_done", id ? "for" : NULL, id, NULL);
}

void tg_cmd_search(const char *uichat, const char *query, int limit, const char *id) {
    const char *t = uichat ? strchr(uichat, ':') : NULL;
    int64_t chat = uichat ? strtoll(uichat, NULL, 10) : 0;
    if (uichat && !chat) {
        uc_error_for(id, "search: no chat %s", uichat);
        return;
    }
    request_search(chat, t ? (int32_t)strtol(t + 1, NULL, 10) : 0, query, chat ? "0" : "", limit > 0 ? limit : 50, id);
}

/* ---- find: people, bots, groups, channels, messages and files by words ----
 * Several requests at once, @extra "find:<what>\x1f<id>"; the last answer
 * (or error) of them ends it. Under tg_lock. */
static struct { char id[64]; int left; } finds[8];
static unsigned finds_next;

static void find_sent(const char *id) {
    for (int i = 0; i < 8; i++)
        if (!strcmp(finds[i].id, id)) finds[i].left++;
}

static void find_answered(const char *id) {
    for (int i = 0; i < 8; i++)
        if (*finds[i].id && !strcmp(finds[i].id, id) && --finds[i].left == 0) {
            uc_emit("find_done", "for", id, NULL);
            *finds[i].id = 0;
        }
}

static void find_ask(const char *what, const char *type, const char *query, int limit, const char *filter, const char *id) {
    char extra[100];
    snprintf(extra, sizeof extra, "find:%s%c%.60s", what, ID_SEP, id);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", type);
    yyjson_mut_obj_add_str(d, o, "@extra", extra);
    yyjson_mut_obj_add_str(d, o, !strcmp(type, "searchPublicChat") ? "username" : !strcmp(type, "searchUserByPhoneNumber") ? "phone_number" : "query", query);
    if (limit) yyjson_mut_obj_add_int(d, o, "limit", limit);
    if (!strcmp(type, "searchMessages")) yyjson_mut_obj_add_str(d, o, "offset", "");
    if (filter) {
        yyjson_mut_val *f = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, f, "@type", filter);
        yyjson_mut_obj_add_val(d, o, "filter", f);
    }
    char *s = yyjson_mut_write(d, 0, NULL);
    if (s) {
        find_sent(id);
        td_send(tg_client, s);
    }
    free(s);
    yyjson_mut_doc_free(d);
}

static void found(const char *id, const char *kind, int64_t chat, const char *title, const char *username, const char *phone, int64_t members, int64_t photo) {
    char cid[32], sub[200] = "";
    snprintf(cid, sizeof cid, "%" PRId64, chat);
    if (username && *username) snprintf(sub, sizeof sub, "@%s", username);
    if (phone) snprintf(sub + strlen(sub), sizeof sub - strlen(sub), "%s+%s", *sub ? " · " : "", phone);
    if (members > 0) snprintf(sub + strlen(sub), sizeof sub - strlen(sub), "%s%" PRId64 " members", *sub ? " · " : "", members);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "found");
    yyjson_mut_obj_add_strcpy(d, o, "for", id);
    yyjson_mut_obj_add_str(d, o, "kind", kind);
    yyjson_mut_obj_add_strcpy(d, o, "chat", cid);
    yyjson_mut_obj_add_strcpy(d, o, "title", title ? title : "");
    yyjson_mut_obj_add_strcpy(d, o, "sub", sub);
    add_photo(d, o, "photo", photo);
    uc_emit_doc(d);
}

static void found_user(const char *id, int64_t uid) {
    user_t *u = user_find(uid);
    if (!u || !u->name || !*u->name) return; /* (a deleted account has no name) */
    if (!chat_get(uid, false)) {
        /* so that its messages can be asked for; only here, nobody hears of it */
        char req[160];
        snprintf(req, sizeof req, "{\"@type\":\"createPrivateChat\",\"user_id\":%" PRId64 ",\"force\":true,\"@extra\":\"quiet\"}", uid);
        td_send(tg_client, req);
    }
    found(id, u->bot ? "bot" : "person", uid, u->name, u->username, u->phone, 0, u->photo);
}

static void found_chat(const char *id, int64_t cid) {
    chat_t *c = chat_get(cid, false);
    if (!c || !c->title) return;
    if (c->kind == 'u' && c->id == c->kind_id) {
        found_user(id, c->kind_id);
        return;
    }
    sgroup_t *g = NULL;
    for (size_t i = 0; c->kind == 's' && i < nsgroups; i++)
        if (sgroups[i].id == c->kind_id) g = &sgroups[i];
    found(id, c->channel ? "channel" : c->kind == 'u' ? "person" : "group", cid, c->title, g ? g->username : NULL, NULL, g ? g->members : 0, c->photo);
}

bool tg_find_answer(const char *type, yyjson_val *o, const char *extra) {
    const char *id = tg_extra_id(extra);
    if (!id || strncmp(extra, "find:", 5)) return false;
    size_t i, n;
    yyjson_val *x;
    tg_lock();
    if (!strcmp(type, "chats")) {
        yyjson_arr_foreach(yyjson_obj_get(o, "chat_ids"), i, n, x) found_chat(id, int64_of(x));
    } else if (!strcmp(type, "users")) {
        yyjson_arr_foreach(yyjson_obj_get(o, "user_ids"), i, n, x) found_user(id, int64_of(x));
    } else if (!strcmp(type, "chat")) {
        found_chat(id, int64_of(yyjson_obj_get(o, "id")));
    } else if (!strcmp(type, "user")) {
        user_set(o);
        found_user(id, int64_of(yyjson_obj_get(o, "id")));
    } else if (!strcmp(type, "foundMessages")) {
        answering = id;
        finding = !strncmp(extra + 5, "files", 5) ? "files" : "messages";
        yyjson_arr_foreach(yyjson_obj_get(o, "messages"), i, n, x)
            if (!yyjson_is_null(x)) emit_message(x, NULL);
        answering = finding = NULL;
    }
    /* (an error, "nobody has that name" too, only ends that part) */
    find_answered(id);
    tg_unlock();
    return true;
}

void tg_cmd_find(const char *query, bool more, const char *id) {
    char digits[32] = "";
    size_t nd = 0;
    bool number = true;
    for (const char *p = query; *p; p++) {
        if (*p >= '0' && *p <= '9') {
            if (nd < sizeof digits - 1) digits[nd++] = *p, digits[nd] = 0;
        } else if (!strchr("+-() .", *p)) number = false;
    }
    number = number && nd >= 4;
    if (!id || !*id || strlen(id) > 60) return;
    tg_lock();
    unsigned at = finds_next++ % 8;
    snprintf(finds[at].id, sizeof finds[at].id, "%s", id);
    finds[at].left = 1; /* this one, until all are asked */
    if (more) {
        /* only on a press of enter: a number is asked of Telegram whole, not
         * at every digit */
        if (number && nd >= 7) find_ask("phone", "searchUserByPhoneNumber", digits, 0, NULL, id);
    } else {
        for (size_t i = 0, got = 0; number && i < nusers && got < 20; i++)
            if (users[i].phone && strstr(users[i].phone, digits)) found_user(id, users[i].id), got++;
        const char *name = *query == '@' ? query + 1 : query;
        find_ask("contacts", "searchContacts", name, 20, NULL, id);
        find_ask("chats", "searchChatsOnServer", name, 20, NULL, id);
        find_ask("public", "searchPublicChats", name, 0, NULL, id);
        /* the one with just this @name, which the above may leave out */
        size_t len = strlen(name);
        if (len >= 4 && len <= 32 && strspn(name, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_") == len)
            find_ask("name", "searchPublicChat", name, 0, NULL, id);
        find_ask("messages", "searchMessages", query, 40, "searchMessagesFilterEmpty", id);
        find_ask("files", "searchMessages", query, 20, "searchMessagesFilterDocument", id);
        find_ask("files2", "searchMessages", query, 10, "searchMessagesFilterAudio", id);
    }
    find_answered(id);
    tg_unlock();
}

/* ---- sends with an id: the temporary message each became, until the
 * server has it (under tg_lock, as tg_update) ---- */
static struct { int64_t chat, tmp; char id[64]; } on_way[32];
static unsigned on_way_next;

static void sending(yyjson_val *msg, const char *id) {
    unsigned k = on_way_next++ % 32;
    on_way[k].chat = int64_of(yyjson_obj_get(msg, "chat_id"));
    on_way[k].tmp = int64_of(yyjson_obj_get(msg, "id"));
    snprintf(on_way[k].id, sizeof on_way[k].id, "%s", id);
}

/* whose send this was ("" = no one asked), forgotten with that */
static void sending_over(yyjson_val *o, char id[64]) {
    int64_t chat = int64_of(yyjson_obj_get(yyjson_obj_get(o, "message"), "chat_id")), tmp = int64_of(yyjson_obj_get(o, "old_message_id"));
    *id = 0;
    for (int k = 0; k < 32; k++)
        if (*on_way[k].id && on_way[k].tmp == tmp && on_way[k].chat == chat) {
            snprintf(id, 64, "%s", on_way[k].id);
            *on_way[k].id = 0;
        }
}

/* ---- any TDLib request ---- @extra: "td\x1f<id>" */
void tg_cmd_td(yyjson_val *request, const char *id) {
    char extra[80];
    if (!id || !*id || !uc_str(request, "@type")) {
        uc_error_for(id, "td needs an id and a request with @type");
        return;
    }
    snprintf(extra, sizeof extra, "td%c%.60s", ID_SEP, id);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_val_mut_copy(d, request);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_remove_key(o, "@extra");
    yyjson_mut_obj_add_strcpy(d, o, "@extra", extra);
    char *s = yyjson_mut_write(d, 0, NULL);
    if (s) td_send(tg_client, s);
    else uc_error_for(id, "the request is not valid UTF-8");
    free(s);
    yyjson_mut_doc_free(d);
}

bool tg_td_answer(const char *type, yyjson_val *obj, const char *extra) {
    const char *id = tg_extra_id(extra);
    if (!id || strncmp(extra, "td\x1f", 3)) return false;
    if (!strcmp(type, "error")) {
        uc_error_for(id, "%s", uc_str(obj, "message") ? uc_str(obj, "message") : "Telegram error");
        return true;
    }
    const char *state = uc_str(yyjson_obj_get(obj, "sending_state"), "@type");
    if (!strcmp(type, "message") && state && !strcmp(state, "messageSendingStatePending")) {
        tg_lock();
        sending(obj, id); /* `sent`, or an error, follows */
        tg_unlock();
        return true;
    }
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "td");
    yyjson_mut_obj_add_strcpy(d, o, "for", id);
    yyjson_mut_obj_add_val(d, o, "result", yyjson_val_mut_copy(d, obj));
    uc_emit_doc(d);
    return true;
}

void tg_ready(void) {
    ready = true;
    for (size_t i = 0; i < nchats; i++) emit_chat(&chats[i]);
    td_send(tg_client, "{\"@type\":\"loadChats\",\"chat_list\":{\"@type\":\"chatListMain\"},\"limit\":500,\"@extra\":\"quiet\"}");
}

/* A user's online state: a `presence` event (a private chat's id is the
 * user's id). */
static void emit_presence(int64_t user, yyjson_val *status) {
    const char *t = uc_str(status, "@type");
    if (!t) return;
    const char *state = "long";
    int64_t was = 0;
    if (!strcmp(t, "userStatusOnline")) state = "online";
    else if (!strcmp(t, "userStatusOffline")) { state = "offline"; was = int64_of(yyjson_obj_get(status, "was_online")); }
    else if (!strcmp(t, "userStatusRecently")) state = "recently";
    else if (!strcmp(t, "userStatusLastWeek")) state = "week";
    else if (!strcmp(t, "userStatusLastMonth")) state = "month";
    else if (!strcmp(t, "userStatusEmpty")) return;
    char id[32], w[32];
    snprintf(id, sizeof id, "%" PRId64, user);
    snprintf(w, sizeof w, "%" PRId64, was);
    uc_emit("presence", "user", id, "state", state, "was", w, NULL);
}

/* "typing", "voice", "round", "video", "photo", "file", "sticker", … or ""
 * (stopped) for a chatAction. */
static const char *action_name(const char *t) {
    static const struct { const char *td, *name; } map[] = {
        {"chatActionTyping", "typing"},
        {"chatActionRecordingVoiceNote", "voice"},
        {"chatActionUploadingVoiceNote", "voice"},
        {"chatActionRecordingVideoNote", "round"},
        {"chatActionUploadingVideoNote", "round"},
        {"chatActionRecordingVideo", "video"},
        {"chatActionUploadingVideo", "video"},
        {"chatActionUploadingPhoto", "photo"},
        {"chatActionUploadingDocument", "file"},
        {"chatActionChoosingSticker", "sticker"},
        {"chatActionWatchingAnimations", "sticker"},
        {"chatActionChoosingLocation", "location"},
        {"chatActionChoosingContact", "contact"},
        {"chatActionStartPlayingGame", "game"},
    };
    for (size_t i = 0; i < sizeof map / sizeof *map; i++)
        if (!strcmp(t, map[i].td)) return map[i].name;
    return "";
}

static int split_extra(char *x, char **a, char **b, char **c);
static void emit_members(const char *uichat, const char *query, const int64_t *ids, size_t n);
static void send_req(yyjson_mut_doc *d, yyjson_mut_val *o, char *extra);
static char *extra_of(const char *tag, const char *a, const char *b, const char *c);
static void emit_inline(const char *uichat, const char *bot, const char *query, int count, const char *next, bool more);
static int emit_inline_items(const char *bot, const char *query, yyjson_val *o, bool more);
static void remember_bot(const char *name, int64_t id);
static void ask_inline(const char *uichat, const char *bot, int64_t bot_id, const char *query, const char *offset);
static char *extra_offset;

bool tg_update(const char *t, yyjson_val *o, const char *extra) {
    if (!strcmp(t, "updatePoll")) {
        /* votes changed: the message again, with them */
        int64_t pid = int64_of(yyjson_obj_get(yyjson_obj_get(o, "poll"), "id"));
        for (int k = 0; k < npolls; k++)
            if (polls[k].poll == pid) {
                char req[200];
                snprintf(req, sizeof req, "{\"@type\":\"getMessage\",\"@extra\":\"refetch\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64 "}", polls[k].chat, polls[k].msg);
                td_send(tg_client, req);
            }
        return true;
    }
    if (!strcmp(t, "updateUser")) {
        yyjson_val *u = yyjson_obj_get(o, "user");
        user_set(u);
        emit_presence(int64_of(yyjson_obj_get(u, "id")), yyjson_obj_get(u, "status"));
    } else if (!strcmp(t, "updateUserStatus")) {
        emit_presence(int64_of(yyjson_obj_get(o, "user_id")), yyjson_obj_get(o, "status"));
    } else if (!strcmp(t, "updateChatAction")) {
        /* someone is typing, recording, choosing a sticker… (or stopped) */
        yyjson_val *s = yyjson_obj_get(o, "sender_id");
        const char *st = uc_str(s, "@type");
        int64_t who = int64_of(yyjson_obj_get(s, st && !strcmp(st, "messageSenderUser") ? "user_id" : "chat_id"));
        const char *name = NULL;
        if (st && !strcmp(st, "messageSenderUser")) name = user_name(who);
        else {
            chat_t *wc = chat_get(who, false);
            name = wc ? wc->title : NULL;
        }
        const char *a = uc_str(yyjson_obj_get(o, "action"), "@type");
        char chat[32], w[32];
        snprintf(chat, sizeof chat, "%" PRId64, int64_of(yyjson_obj_get(o, "chat_id")));
        snprintf(w, sizeof w, "%" PRId64, who);
        uc_emit("action", "chat", chat, "user", w, "who", name ? name : "", "action", a ? action_name(a) : "", NULL);
    } else if (!strcmp(t, "updateNewChat")) {
        yyjson_val *ch = yyjson_obj_get(o, "chat");
        chat_t *c = chat_get(int64_of(yyjson_obj_get(ch, "id")), true);
        set_str(&c->title, uc_str(ch, "title"));
        c->unread = (int)yyjson_get_int(yyjson_obj_get(ch, "unread_count"));
        c->read_out = int64_of(yyjson_obj_get(ch, "last_read_outbox_message_id"));
        c->photo = small_photo(yyjson_obj_get(ch, "photo"));
        yyjson_val *ty = yyjson_obj_get(ch, "type");
        const char *tt = uc_str(ty, "@type");
        if (tt && (!strcmp(tt, "chatTypePrivate") || !strcmp(tt, "chatTypeSecret")))
            c->kind = 'u', c->kind_id = int64_of(yyjson_obj_get(ty, "user_id"));
        else if (tt && !strcmp(tt, "chatTypeBasicGroup"))
            c->kind = 'b', c->kind_id = int64_of(yyjson_obj_get(ty, "basic_group_id"));
        else if (tt && !strcmp(tt, "chatTypeSupergroup"))
            c->kind = 's', c->kind_id = int64_of(yyjson_obj_get(ty, "supergroup_id")),
            c->channel = yyjson_get_bool(yyjson_obj_get(ty, "is_channel"));
        for (size_t k = 0; c->kind == 's' && k < nforums; k++)
            if (forums[k] == c->kind_id) c->forum = true;
        take_positions(c, yyjson_obj_get(ch, "positions"));
        set_last(c, yyjson_obj_get(ch, "last_message"));
        take_notify(c, yyjson_obj_get(ch, "notification_settings"));
        emit_chat(c);
    } else if (!strcmp(t, "updateChatNotificationSettings")) {
        take_notify(chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true), yyjson_obj_get(o, "notification_settings"));
    } else if (!strcmp(t, "updateScopeNotificationSettings")) {
        const char *st = uc_str(yyjson_obj_get(o, "scope"), "@type");
        yyjson_val *ns = yyjson_obj_get(o, "notification_settings");
        int s = !st ? -1 : !strcmp(st, "notificationSettingsScopePrivateChats") ? 0 : !strcmp(st, "notificationSettingsScopeGroupChats") ? 1
              : !strcmp(st, "notificationSettingsScopeChannelChats") ? 2 : -1;
        if (s >= 0 && ns) {
            scopes[s].mute_until = (int64_t)time(NULL) + int64_of(yyjson_obj_get(ns, "mute_for"));
            scopes[s].no_preview = !yyjson_get_bool(yyjson_obj_get(ns, "show_preview"));
            scopes[s].no_mentions = yyjson_get_bool(yyjson_obj_get(ns, "disable_mention_notifications"));
        }
    } else if (!strcmp(t, "updateChatTitle")) {
        chat_t *c = chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true);
        set_str(&c->title, uc_str(o, "title"));
        emit_chat(c);
    } else if (!strcmp(t, "updateChatPhoto")) {
        chat_t *c = chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true);
        c->photo = small_photo(yyjson_obj_get(o, "photo"));
        emit_chat(c);
    } else if (!strcmp(t, "updateChatPosition")) {
        chat_t *c = chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true);
        take_position(c, yyjson_obj_get(o, "position"));
        emit_chat(c);
    } else if (!strcmp(t, "updateChatLastMessage")) {
        chat_t *c = chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true);
        set_last(c, yyjson_obj_get(o, "last_message"));
        take_positions(c, yyjson_obj_get(o, "positions"));
        emit_chat(c);
    } else if (!strcmp(t, "updateChatReadInbox")) {
        chat_t *c = chat_get(int64_of(yyjson_obj_get(o, "chat_id")), true);
        c->unread = (int)yyjson_get_int(yyjson_obj_get(o, "unread_count"));
        emit_chat(c);
    } else if (!strcmp(t, "updateSupergroup")) {
        /* forums: groups made of topics */
        yyjson_val *sg = yyjson_obj_get(o, "supergroup");
        int64_t sid = int64_of(yyjson_obj_get(sg, "id"));
        bool f = yyjson_get_bool(yyjson_obj_get(sg, "is_forum")), known = false;
        for (size_t i = 0; i < nforums; i++)
            if (forums[i] == sid) {
                known = true;
                if (!f) forums[i] = forums[--nforums];
                break;
            }
        sgroup_t *g = NULL;
        for (size_t i = 0; i < nsgroups; i++)
            if (sgroups[i].id == sid) g = &sgroups[i];
        if (!g) {
            if (nsgroups == capsgroups) {
                capsgroups = capsgroups ? capsgroups * 2 : 256;
                sgroups = realloc(sgroups, capsgroups * sizeof *sgroups);
            }
            g = &sgroups[nsgroups++];
            *g = (sgroup_t){.id = sid};
        }
        g->members = int64_of(yyjson_obj_get(sg, "member_count"));
        set_str(&g->username, yyjson_get_str(yyjson_arr_get(yyjson_obj_get(yyjson_obj_get(sg, "usernames"), "active_usernames"), 0)));
        if (f && !known) {
            forums = realloc(forums, (nforums + 1) * sizeof *forums);
            forums[nforums++] = sid;
        }
        for (size_t i = 0; i < nchats; i++)
            if (!chats[i].topic && chats[i].kind == 's' && chats[i].kind_id == sid && chats[i].forum != f) {
                chats[i].forum = f;
                emit_chat(&chats[i]);
            }
    } else if (!strcmp(t, "forumTopics") && extra && !strncmp(extra, "topics:", 7)) {
        int64_t cid = strtoll(extra + 7, NULL, 10);
        chat_t *pc = chat_get(cid, false);
        if (pc) pc->topics_asked = true;
        size_t i, n;
        yyjson_val *ft;
        yyjson_arr_foreach(yyjson_obj_get(o, "topics"), i, n, ft) {
            yyjson_val *info = yyjson_obj_get(ft, "info");
            int32_t tid = (int32_t)int64_of(yyjson_obj_get(info, "forum_topic_id"));
            if (!tid || yyjson_get_bool(yyjson_obj_get(info, "is_hidden"))) continue;
            chat_t *tc = topic_get(cid, tid, true);
            pc = chat_get(cid, false);
            set_str(&tc->title, uc_str(info, "name"));
            tc->unread = (int)yyjson_get_int(yyjson_obj_get(ft, "unread_count"));
            if (pc) tc->photo = pc->photo;
            set_last(tc, yyjson_obj_get(ft, "last_message"));
            topic_order(tc, yyjson_get_bool(yyjson_obj_get(ft, "is_pinned")));
            emit_chat(tc);
        }
        char id[32];
        snprintf(id, sizeof id, "%" PRId64, cid);
        uc_emit("topics_done", "chat", id, NULL);
    } else if (!strcmp(t, "updateForumTopicInfo")) {
        /* a topic made or renamed */
        yyjson_val *info = yyjson_obj_get(o, "info");
        int64_t cid = int64_of(yyjson_obj_get(info, "chat_id"));
        int32_t tid = (int32_t)int64_of(yyjson_obj_get(info, "forum_topic_id"));
        chat_t *pc = chat_get(cid, false);
        bool want = pc && pc->topics_asked;
        chat_t *tc = topic_get(cid, tid, want);
        if (tc) {
            pc = chat_get(cid, false);
            set_str(&tc->title, uc_str(info, "name"));
            if (pc) tc->photo = pc->photo;
            if (!tc->order) topic_order(tc, false);
            emit_chat(tc);
        }
    } else if (!strcmp(t, "updateForumTopic")) {
        /* read elsewhere */
        chat_t *tc = topic_get(int64_of(yyjson_obj_get(o, "chat_id")), (int32_t)int64_of(yyjson_obj_get(o, "forum_topic_id")), false);
        if (tc) take_notify(tc, yyjson_obj_get(o, "notification_settings"));
        if (tc && int64_of(yyjson_obj_get(o, "last_read_inbox_message_id")) >= tc->last_id && tc->unread) {
            tc->unread = 0;
            emit_chat(tc);
        }
    } else if (!strcmp(t, "updateNewMessage")) {
        yyjson_val *m = yyjson_obj_get(o, "message");
        just_came = true;
        if (ready) emit_message(m, NULL);
        just_came = false;
        /* the topic it went to: newest message, unread */
        int32_t tid = msg_topic(m);
        chat_t *tc = tid ? topic_get(int64_of(yyjson_obj_get(m, "chat_id")), tid, false) : NULL;
        if (tc) {
            set_last(tc, m);
            if (!yyjson_get_bool(yyjson_obj_get(m, "is_outgoing"))) tc->unread++;
            topic_order(tc, false);
            emit_chat(tc);
        }
    } else if (!strcmp(t, "updateNewCallbackQuery") || !strcmp(t, "updateNewInlineQuery") || !strcmp(t, "updateNewChatJoinRequest") ||
               !strcmp(t, "updateChatMember")) {
        /* what only a bot is told: a button pressed, an inline query, a
         * request to join, a member changed */
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *e = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, e);
        yyjson_mut_obj_add_str(d, e, "ev", "bot_update");
        yyjson_mut_obj_add_val(d, e, "update", yyjson_val_mut_copy(d, o));
        uc_emit_doc(d);
    } else if (!strcmp(t, "updateMessageSendSucceeded")) {
        char old[32];
        snprintf(old, sizeof old, "%" PRId64, int64_of(yyjson_obj_get(o, "old_message_id")));
        /* (one for later is not in the chat yet: it comes as a new message) */
        bool later = yyjson_is_obj(yyjson_obj_get(yyjson_obj_get(o, "message"), "scheduling_state"));
        if (!later) emit_message(yyjson_obj_get(o, "message"), old);
        char id[64], chat[32], msg[32];
        sending_over(o, id);
        if (*id) {
            snprintf(chat, sizeof chat, "%" PRId64, int64_of(yyjson_obj_get(yyjson_obj_get(o, "message"), "chat_id")));
            snprintf(msg, sizeof msg, "%" PRId64, int64_of(yyjson_obj_get(yyjson_obj_get(o, "message"), "id")));
            uc_emit("sent", "for", id, "chat", chat, "message", msg, later ? "scheduled" : NULL, "1", NULL);
        }
    } else if (!strcmp(t, "updateMessageContent") || !strcmp(t, "updateMessageEdited")) {
        /* edited here or elsewhere: the whole message again (it replaces the old one) */
        char req[200];
        snprintf(req, sizeof req, "{\"@type\":\"getMessage\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64 ",\"@extra\":\"refetch\"}",
                 int64_of(yyjson_obj_get(o, "chat_id")), int64_of(yyjson_obj_get(o, "message_id")));
        td_send(tg_client, req);
    } else if (!strcmp(t, "stickers") && extra && !strcmp(extra, "emoji")) {
        /* custom emoji, one event each */
        size_t i, n;
        yyjson_val *st;
        yyjson_arr_foreach(yyjson_obj_get(o, "stickers"), i, n, st) {
            yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *e = yyjson_mut_obj(d);
            yyjson_mut_doc_set_root(d, e);
            yyjson_mut_obj_add_str(d, e, "ev", "custom_emoji");
            char id[32];
            snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(yyjson_obj_get(st, "full_type"), "custom_emoji_id")));
            yyjson_mut_obj_add_strcpy(d, e, "id", id);
            const char *emoji = uc_str(st, "emoji");
            if (emoji) yyjson_mut_obj_add_strcpy(d, e, "emoji", emoji);
            sticker_media(d, e, st);
            uc_emit_doc(d);
        }
    } else if (!strcmp(t, "updateMessageInteractionInfo")) {
        /* someone reacted (or took a reaction back) */
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *e = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, e);
        yyjson_mut_obj_add_str(d, e, "ev", "reactions");
        char chat[32], msg[32];
        snprintf(chat, sizeof chat, "%" PRId64, int64_of(yyjson_obj_get(o, "chat_id")));
        snprintf(msg, sizeof msg, "%" PRId64, int64_of(yyjson_obj_get(o, "message_id")));
        yyjson_mut_obj_add_strcpy(d, e, "chat", chat);
        yyjson_mut_obj_add_strcpy(d, e, "message", msg);
        add_reactions(d, e, yyjson_obj_get(o, "interaction_info"));
        uc_emit_doc(d);
    } else if (!strcmp(t, "availableReactions") && extra && !strncmp(extra, "react:", 6)) {
        /* what can be put on a message: top, recent, popular (emoji only) */
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *e = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, e);
        yyjson_mut_obj_add_str(d, e, "ev", "reaction_choices");
        yyjson_mut_obj_add_strcpy(d, e, "for", extra + 6);
        yyjson_mut_val *arr = yyjson_mut_arr(d);
        const char *lists[] = {"top_reactions", "recent_reactions", "popular_reactions"};
        for (int l = 0; l < 3; l++) {
            size_t i, n;
            yyjson_val *r;
            yyjson_arr_foreach(yyjson_obj_get(o, lists[l]), i, n, r) {
                yyjson_val *type = yyjson_obj_get(r, "type");
                const char *tt = uc_str(type, "@type");
                if (!tt || strcmp(tt, "reactionTypeEmoji") || yyjson_get_bool(yyjson_obj_get(r, "needs_premium"))) continue;
                yyjson_mut_arr_add_strcpy(d, arr, uc_str(type, "emoji"));
            }
        }
        yyjson_mut_obj_add_val(d, e, "emojis", arr);
        uc_emit_doc(d);
    } else if (!strcmp(t, "updateDeleteMessages")) {
        /* gone for good (not only out of TDLib's cache) */
        if (yyjson_get_bool(yyjson_obj_get(o, "is_permanent")) && !yyjson_get_bool(yyjson_obj_get(o, "from_cache"))) {
            yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *e = yyjson_mut_obj(d);
            yyjson_mut_doc_set_root(d, e);
            yyjson_mut_obj_add_str(d, e, "ev", "deleted");
            char chat[32];
            snprintf(chat, sizeof chat, "%" PRId64, int64_of(yyjson_obj_get(o, "chat_id")));
            yyjson_mut_obj_add_strcpy(d, e, "chat", chat);
            yyjson_mut_val *ids = yyjson_mut_arr(d);
            size_t i, n;
            yyjson_val *x;
            yyjson_arr_foreach(yyjson_obj_get(o, "message_ids"), i, n, x) {
                char id[32];
                snprintf(id, sizeof id, "%" PRId64, int64_of(x));
                yyjson_mut_arr_add_strcpy(d, ids, id);
            }
            yyjson_mut_obj_add_val(d, e, "ids", ids);
            uc_emit_doc(d);
        }
    } else if (!strcmp(t, "updateMessageSendFailed")) {
        const char *e = uc_str(yyjson_obj_get(o, "error"), "message");
        char id[64];
        sending_over(o, id);
        uc_error_for(id, "message not sent: %s", e ? e : "unknown error");
        /* shown as failed (⚠) in place of the one on its way */
        char old[32];
        snprintf(old, sizeof old, "%" PRId64, int64_of(yyjson_obj_get(o, "old_message_id")));
        emit_message_as(yyjson_obj_get(o, "message"), old, false);
    } else if (!strcmp(t, "updateChatReadOutbox")) {
        /* the others read our messages up to this one */
        int64_t cid = int64_of(yyjson_obj_get(o, "chat_id")), up = int64_of(yyjson_obj_get(o, "last_read_outbox_message_id"));
        chat_t *c = chat_get(cid, false);
        if (c) c->read_out = up;
        char cs[32], ms[32];
        snprintf(cs, sizeof cs, "%" PRId64, cid);
        snprintf(ms, sizeof ms, "%" PRId64, up);
        uc_emit("read_up_to", "chat", cs, "message", ms, NULL);
    } else if (!strcmp(t, "updateFile")) {
        /* a download finished: tell the UI where the file is */
        yyjson_val *f = yyjson_obj_get(o, "file"), *local = yyjson_obj_get(f, "local");
        const char *path = uc_str(local, "path");
        if (yyjson_get_bool(yyjson_obj_get(local, "is_downloading_completed")) && path && *path) {
            char id[32];
            snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(f, "id")));
            uc_emit("file", "file", id, "path", path, NULL);
        }
    } else if (!strcmp(t, "file") && extra && !strcmp(extra, "dl")) {
        /* downloadFile answer: already on disk, so no updateFile follows */
        yyjson_val *local = yyjson_obj_get(o, "local");
        const char *path = uc_str(local, "path");
        if (yyjson_get_bool(yyjson_obj_get(local, "is_downloading_completed")) && path && *path) {
            char id[32];
            snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(o, "id")));
            uc_emit("file", "file", id, "path", path, NULL);
        }
    } else if (!strcmp(t, "userFullInfo") && extra && !strncmp(extra, "full:", 5)) {
        /* a photo for someone who hides theirs: the one they set for
         * everyone else (or the one we set for a contact) */
        int64_t uid = strtoll(extra + 5, NULL, 10), f = 0;
        yyjson_val *p = yyjson_obj_get(o, "personal_photo");
        if (!p || yyjson_is_null(p)) p = yyjson_obj_get(o, "public_photo");
        if (p && !yyjson_is_null(p)) f = chat_photo_small(p);
        user_t *u = user_find(uid);
        if (u && f) {
            u->photo = f;
            char sid[32], fid[32];
            snprintf(sid, sizeof sid, "%" PRId64, uid);
            snprintf(fid, sizeof fid, "%" PRId64, f);
            uc_emit("avatar", "sender", sid, "file", fid, NULL);
        }
    } else if (extra && !strncmp(extra, "inh:", 4)) {
        /* a bot's hint, or that it isn't an inline bot */
        char *x = strdup(extra), *a, *b, *c;
        if (split_extra(x, &a, &b, &c)) {
            yyjson_val *ty = yyjson_obj_get(o, "type");
            user_t *u = NULL;
            if (!strcmp(t, "chat") && uc_str(ty, "@type") && !strcmp(uc_str(ty, "@type"), "chatTypePrivate")) {
                int64_t uid = int64_of(yyjson_obj_get(ty, "user_id"));
                u = user_find(uid);
                if (u && u->placeholder) remember_bot(b, uid);
            }
            yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *e = yyjson_mut_obj(d);
            yyjson_mut_doc_set_root(d, e);
            yyjson_mut_obj_add_str(d, e, "ev", "inline_hint");
            yyjson_mut_obj_add_strcpy(d, e, "bot", b);
            yyjson_mut_obj_add_bool(d, e, "inline", u && u->placeholder);
            if (u && u->placeholder) yyjson_mut_obj_add_strcpy(d, e, "placeholder", u->placeholder);
            uc_emit_doc(d);
        }
        free(x);
    } else if (extra && !strcmp(extra, "press")) {
        /* a bot's answer to a pressed button */
        if (!strcmp(t, "callbackQueryAnswer")) {
            const char *txt = uc_str(o, "text"), *url = uc_str(o, "url");
            uc_emit("bot_answer", "text", txt ? txt : "", "url", url ? url : "", "alert", yyjson_get_bool(yyjson_obj_get(o, "show_alert")) ? "1" : "", NULL);
        } else if (!strcmp(t, "error")) {
            uc_emit("bot_answer", "text", uc_str(o, "message") ? uc_str(o, "message") : "the bot didn't answer", "url", "", "alert", "", NULL);
        }
    } else if (extra && !strncmp(extra, "cmds:", 5) && !strcmp(t, "userFullInfo")) {
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *e = yyjson_mut_obj(d), *arr = yyjson_mut_arr(d);
        yyjson_mut_doc_set_root(d, e);
        yyjson_mut_obj_add_str(d, e, "ev", "commands");
        yyjson_mut_obj_add_strcpy(d, e, "chat", extra + 5);
        size_t i, n;
        yyjson_val *cm;
        yyjson_arr_foreach(yyjson_obj_get(yyjson_obj_get(o, "bot_info"), "commands"), i, n, cm) {
            yyjson_mut_val *x = yyjson_mut_obj(d);
            yyjson_mut_obj_add_strcpy(d, x, "command", uc_str(cm, "command") ? uc_str(cm, "command") : "");
            yyjson_mut_obj_add_strcpy(d, x, "description", uc_str(cm, "description") ? uc_str(cm, "description") : "");
            yyjson_mut_arr_append(arr, x);
        }
        yyjson_mut_obj_add_val(d, e, "commands", arr);
        uc_emit_doc(d);
    } else if (extra && !strcmp(extra, "vote") && !strcmp(t, "error")) {
        uc_error("vote: %s", uc_str(o, "message") ? uc_str(o, "message") : "refused");
    } else if (extra && (!strncmp(extra, "mem:", 4) || !strncmp(extra, "inl:", 4) || !strncmp(extra, "inr:", 4))) {
        char *x = strdup(extra), *a, *b, *c;
        if (split_extra(x, &a, &b, &c)) {
            if (!strncmp(extra, "mem:", 4)) {
                int64_t ids[24];
                size_t k = 0, i, n;
                yyjson_val *m;
                if (!strcmp(t, "chatMembers"))
                    yyjson_arr_foreach(yyjson_obj_get(o, "members"), i, n, m) {
                        yyjson_val *s = yyjson_obj_get(m, "member_id");
                        if (k < 24 && uc_str(s, "@type") && !strcmp(uc_str(s, "@type"), "messageSenderUser")) ids[k++] = int64_of(yyjson_obj_get(s, "user_id"));
                    }
                emit_members(a, b, ids, k);
            } else if (!strncmp(extra, "inl:", 4)) {
                /* the bot's chat found: ask it */
                yyjson_val *ty = yyjson_obj_get(o, "type");
                if (!strcmp(t, "chat") && uc_str(ty, "@type") && !strcmp(uc_str(ty, "@type"), "chatTypePrivate")) {
                    int64_t uid = int64_of(yyjson_obj_get(ty, "user_id"));
                    remember_bot(b, uid);
                    ask_inline(a, b, uid, c, "");
                } else {
                    emit_inline(a, b, c, 0, NULL, false);
                }
            } else {
                bool more = *extra_offset != 0;
                int count = !strcmp(t, "inlineQueryResults") ? emit_inline_items(b, c, o, more) : 0;
                emit_inline(a, b, c, count, !strcmp(t, "inlineQueryResults") ? uc_str(o, "next_offset") : NULL, more);
            }
        }
        free(x);
    } else if (extra && !strncmp(extra, "stk:", 4)) {
        /* the sticker and GIF picker's lists */
        if (!strcmp(t, "stickers") && !strcmp(extra, "stk:recent"))
            emit_pick("recent", "recent", yyjson_obj_get(o, "stickers"), false);
        else if (!strcmp(t, "stickers") && !strcmp(extra, "stk:favorite"))
            emit_pick("favorite", "favourites", yyjson_obj_get(o, "stickers"), false);
        else if (!strcmp(t, "animations"))
            emit_pick("gifs", "GIFs", yyjson_obj_get(o, "animations"), true);
        else if (!strcmp(t, "stickerSet")) {
            char section[48];
            snprintf(section, sizeof section, "set:%" PRId64, int64_of(yyjson_obj_get(o, "id")));
            const char *title = uc_str(o, "title");
            emit_pick(section, title ? title : "stickers", yyjson_obj_get(o, "stickers"), false);
        } else if (!strcmp(t, "stickerSets")) {
            yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
            yyjson_mut_val *e = yyjson_mut_obj(d);
            yyjson_mut_doc_set_root(d, e);
            yyjson_mut_obj_add_str(d, e, "ev", "sticker_sets");
            yyjson_mut_val *sets = yyjson_mut_arr(d);
            size_t i, n;
            yyjson_val *x;
            yyjson_arr_foreach(yyjson_obj_get(o, "sets"), i, n, x) {
                yyjson_mut_val *s = yyjson_mut_obj(d);
                char id[32];
                snprintf(id, sizeof id, "%" PRId64, int64_of(yyjson_obj_get(x, "id")));
                yyjson_mut_obj_add_strcpy(d, s, "id", id);
                const char *title = uc_str(x, "title");
                yyjson_mut_obj_add_strcpy(d, s, "title", title ? title : "");
                yyjson_mut_arr_append(sets, s);
            }
            yyjson_mut_obj_add_val(d, e, "sets", sets);
            uc_emit_doc(d);
        }
    } else if (extra && !strncmp(extra, "info:", 5) &&
               (!strcmp(t, "userFullInfo") || !strcmp(t, "basicGroupFullInfo") || !strcmp(t, "supergroupFullInfo"))) {
        /* the right pane: a person's bio, a group's description, members */
        yyjson_val *about = yyjson_obj_get(o, "bio");
        const char *text = about ? uc_str(about, "text") : uc_str(o, "description");
        int64_t members = yyjson_obj_get(o, "members") ? (int64_t)yyjson_arr_size(yyjson_obj_get(o, "members"))
                                                       : int64_of(yyjson_obj_get(o, "member_count"));
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *e = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, e);
        yyjson_mut_obj_add_str(d, e, "ev", "info");
        yyjson_mut_obj_add_strcpy(d, e, "chat", extra + 5);
        yyjson_mut_obj_add_strcpy(d, e, "text", text ? text : "");
        if (members > 0) yyjson_mut_obj_add_int(d, e, "members", members);
        uc_emit_doc(d);
    } else if (!strcmp(t, "message") && extra && !strcmp(extra, "ctx")) {
        emit_message_as(o, NULL, true);
    } else if (!strcmp(t, "message") && extra && !strcmp(extra, "refetch")) {
        emit_message_as(o, NULL, false);
    } else if (!strcmp(t, "messages") && extra && !strncmp(extra, "hist:", 5)) {
        on_history(o, extra);
    } else if ((!strcmp(t, "foundChatMessages") || !strcmp(t, "foundMessages")) && extra && !strncmp(extra, "srch:", 5)) {
        on_found(o, extra);
    } else if (!strcmp(t, "message") && extra && !strncmp(extra, "send", 4) && tg_extra_id(extra)) {
        sending(o, tg_extra_id(extra));
    } else {
        return false;
    }
    return true;
}

void tg_cmd_history(int64_t chat, int32_t topic, int64_t before, int limit, const char *id) {
    if (limit <= 0) limit = 50;
    request_history(chat, topic, before, limit, id);
}

void tg_cmd_history_near(int64_t chat, int32_t topic, int64_t message, bool after, int limit, const char *id) {
    if (limit <= 0) limit = 50;
    if (limit > 98) limit = 98;
    /* after: the ones newer than it; else half newer, half older */
    if (after) request_history_at(chat, topic, message, -limit, limit + 1, 0, id);
    else request_history_at(chat, topic, message, -limit / 2, limit, limit, id);
}

/* A forum's topics: chat events under it, then topics_done. */
void tg_cmd_topics(int64_t chat) {
    char req[320];
    snprintf(req, sizeof req,
             "{\"@type\":\"getForumTopics\",\"chat_id\":%" PRId64 ",\"query\":\"\",\"icon_custom_emoji_id\":0,\"exclude_open\":false,"
             "\"exclude_closed\":false,\"offset_date\":0,\"offset_message_id\":0,\"offset_forum_topic_id\":0,\"limit\":100,"
             "\"@extra\":\"topics:%" PRId64 "\"}",
             chat, chat);
    td_send(tg_client, req);
}



static yyjson_mut_val *formatted(yyjson_mut_doc *d, const char *text) {
    yyjson_mut_val *ft = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, ft, "@type", "formattedText");
    yyjson_mut_obj_add_strcpy(d, ft, "text", text ? text : "");
    return ft;
}

/* sendMessage with `content`, as a reply to `reply_to` when not 0. */
static void send_content(yyjson_mut_doc *d, yyjson_mut_val *content, int64_t chat, int32_t topic, int64_t reply_to, const char *id) {
    char extra[80];
    if (id && *id) snprintf(extra, sizeof extra, "send%c%.60s", ID_SEP, id);
    else snprintf(extra, sizeof extra, "send");
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", "sendMessage");
    yyjson_mut_obj_add_strcpy(d, o, "@extra", extra);
    yyjson_mut_obj_add_int(d, o, "chat_id", chat);
    if (topic) {
        yyjson_mut_val *t = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, t, "@type", "messageTopicForum");
        yyjson_mut_obj_add_int(d, t, "forum_topic_id", topic);
        yyjson_mut_obj_add_val(d, o, "topic_id", t);
    }
    if (reply_to) {
        yyjson_mut_val *r = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, r, "@type", "inputMessageReplyToMessage");
        yyjson_mut_obj_add_int(d, r, "message_id", reply_to);
        yyjson_mut_obj_add_val(d, o, "reply_to", r);
    }
    yyjson_mut_obj_add_val(d, o, "input_message_content", content);
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

/* UTF-16 units in the first n bytes of UTF-8 s (Telegram counts so) */
static int64_t utf16_len(const char *s, size_t n) {
    int64_t u = 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        if ((c & 0xc0) == 0x80) continue;
        u += c >= 0xf0 ? 2 : 1;
    }
    return u;
}

/* The people picked with @ become mentions: [{"text":"@Nick","id":"123"}],
 * found in order in the text. @username → a mention by name, anyone else →
 * a mention linked to the person. */
static void add_mentions(yyjson_mut_doc *d, yyjson_mut_val *ft, const char *text, yyjson_val *mentions) {
    if (!text || !yyjson_arr_size(mentions)) return;
    yyjson_mut_val *ents = yyjson_mut_arr(d);
    const char *from = text;
    size_t i, n;
    yyjson_val *m;
    yyjson_arr_foreach(mentions, i, n, m) {
        const char *t = uc_str(m, "text");
        int64_t uid = int64_of(yyjson_obj_get(m, "id"));
        if (!t || !*t || !uid) continue;
        const char *at = strstr(from, t);
        if (!at) continue;
        user_t *u = user_find(uid);
        bool by_name = t[0] == '@' && u && u->username && !strcasecmp(t + 1, u->username);
        yyjson_mut_val *e = yyjson_mut_obj(d), *ty = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, e, "@type", "textEntity");
        yyjson_mut_obj_add_int(d, e, "offset", utf16_len(text, (size_t)(at - text)));
        yyjson_mut_obj_add_int(d, e, "length", utf16_len(at, strlen(t)));
        yyjson_mut_obj_add_str(d, ty, "@type", by_name ? "textEntityTypeMention" : "textEntityTypeMentionName");
        if (!by_name) yyjson_mut_obj_add_int(d, ty, "user_id", uid);
        yyjson_mut_obj_add_val(d, e, "type", ty);
        yyjson_mut_arr_append(ents, e);
        from = at + strlen(t);
    }
    yyjson_mut_obj_add_val(d, ft, "entities", ents);
}

void tg_cmd_send(int64_t chat, int32_t topic, const char *text, int64_t reply_to, yyjson_val *mentions, const char *id) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *content = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, content, "@type", "inputMessageText");
    yyjson_mut_val *ft = formatted(d, text);
    tg_lock();
    add_mentions(d, ft, text, mentions);
    tg_unlock();
    yyjson_mut_obj_add_val(d, content, "text", ft);
    send_content(d, content, chat, topic, reply_to, id);
}

/* ---- @: people in a chat, inline bots ---- */

/* {"ev":"members","chat","query","people":[{"id","name","username","avatar"}]} */
static void emit_members(const char *uichat, const char *query, const int64_t *ids, size_t n) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d), *arr = yyjson_mut_arr(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "members");
    yyjson_mut_obj_add_strcpy(d, e, "chat", uichat);
    yyjson_mut_obj_add_strcpy(d, e, "query", query);
    for (size_t i = 0; i < n; i++) {
        user_t *u = user_find(ids[i]);
        if (!u) continue;
        yyjson_mut_val *p = yyjson_mut_obj(d);
        char id[32], ph[32];
        snprintf(id, sizeof id, "%" PRId64, ids[i]);
        yyjson_mut_obj_add_strcpy(d, p, "id", id);
        yyjson_mut_obj_add_strcpy(d, p, "name", u->name ? u->name : "");
        if (u->username) yyjson_mut_obj_add_strcpy(d, p, "username", u->username);
        if (u->photo) {
            snprintf(ph, sizeof ph, "%" PRId64, u->photo);
            yyjson_mut_obj_add_strcpy(d, p, "avatar", ph);
        }
        yyjson_mut_arr_append(arr, p);
    }
    yyjson_mut_obj_add_val(d, e, "people", arr);
    uc_emit_doc(d);
}

/* extra strings: "<tag>:<ui chat>\n<field>\n<field>" */
static char *extra_of(const char *tag, const char *a, const char *b, const char *c) {
    size_t n = strlen(tag) + strlen(a) + strlen(b) + strlen(c ? c : "") + 8;
    char *x = malloc(n);
    snprintf(x, n, "%s:%s\n%s%s%s", tag, a, b, c ? "\n" : "", c ? c : "");
    return x;
}

static void send_req(yyjson_mut_doc *d, yyjson_mut_val *o, char *extra) {
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_strcpy(d, o, "@extra", extra);
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    free(extra);
    yyjson_mut_doc_free(d);
}

void tg_cmd_members(const char *uichat, const char *query) {
    int64_t chat = strtoll(uichat, NULL, 10);
    if (chat > 0) {
        /* a person's chat: them */
        tg_lock();
        emit_members(uichat, query, &chat, 1);
        tg_unlock();
        return;
    }
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, o, "@type", "searchChatMembers");
    yyjson_mut_obj_add_int(d, o, "chat_id", chat);
    yyjson_mut_obj_add_strcpy(d, o, "query", query);
    yyjson_mut_obj_add_int(d, o, "limit", 20);
    send_req(d, o, extra_of("mem", uichat, query, NULL));
}

void tg_cmd_inline(const char *uichat, const char *bot, const char *query) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, o, "@type", "searchPublicChat");
    yyjson_mut_obj_add_strcpy(d, o, "username", bot);
    send_req(d, o, extra_of("inl", uichat, bot, query));
}

void tg_cmd_send_inline(int64_t chat, int32_t topic, const char *query_id, const char *result_id, int64_t reply_to) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", "sendInlineQueryResultMessage");
    yyjson_mut_obj_add_str(d, o, "@extra", "send");
    yyjson_mut_obj_add_int(d, o, "chat_id", chat);
    if (topic) {
        yyjson_mut_val *t = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, t, "@type", "messageTopicForum");
        yyjson_mut_obj_add_int(d, t, "forum_topic_id", topic);
        yyjson_mut_obj_add_val(d, o, "topic_id", t);
    }
    if (reply_to) {
        yyjson_mut_val *r = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, r, "@type", "inputMessageReplyToMessage");
        yyjson_mut_obj_add_int(d, r, "message_id", reply_to);
        yyjson_mut_obj_add_val(d, o, "reply_to", r);
    }
    yyjson_mut_obj_add_strcpy(d, o, "query_id", query_id);
    yyjson_mut_obj_add_strcpy(d, o, "result_id", result_id);
    yyjson_mut_obj_add_bool(d, o, "hide_via_bot", false);
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

/* {"ev":"inline","chat","bot","query","count"} (+ the results as the
 * picker's "inline" section), or "none": not an inline bot / no results */
static void emit_inline(const char *uichat, const char *bot, const char *query, int count, const char *next, bool more) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, e);
    yyjson_mut_obj_add_str(d, e, "ev", "inline");
    yyjson_mut_obj_add_strcpy(d, e, "chat", uichat);
    yyjson_mut_obj_add_strcpy(d, e, "bot", bot);
    yyjson_mut_obj_add_strcpy(d, e, "query", query);
    yyjson_mut_obj_add_int(d, e, "count", count);
    if (next && *next) yyjson_mut_obj_add_strcpy(d, e, "next", next);
    if (more) yyjson_mut_obj_add_bool(d, e, "more", true);
    if (!count && !more) yyjson_mut_obj_add_bool(d, e, "none", true);
    uc_emit_doc(d);
}

/* split "<tag>:a\nb\nc[\toffset]" into its parts (in place); the offset of
 * a "more results" ask rides after a tab */
static char *extra_offset = "";
static int split_extra(char *x, char **a, char **b, char **c) {
    char *p = strchr(x, ':');
    if (!p) return 0;
    *a = p + 1;
    char *n1 = strchr(*a, '\n');
    if (!n1) return 0;
    *n1 = 0;
    *b = n1 + 1;
    char *n2 = strchr(*b, '\n');
    if (n2) {
        *n2 = 0;
        *c = n2 + 1;
    } else {
        *c = "";
    }
    char *tab = strchr(*c, '\t');
    extra_offset = "";
    if (tab) {
        *tab = 0;
        extra_offset = tab + 1;
    }
    return 1;
}

/* bots asked about: their user ids, for more results without looking up */
static struct { char name[40]; int64_t id; } bots[32];
static int nbots;

static void remember_bot(const char *name, int64_t id) {
    for (int i = 0; i < nbots; i++)
        if (!strcasecmp(bots[i].name, name)) { bots[i].id = id; return; }
    if (nbots < 32) {
        snprintf(bots[nbots].name, sizeof bots[nbots].name, "%s", name);
        bots[nbots++].id = id;
    }
}

static int64_t known_bot(const char *name) {
    for (int i = 0; i < nbots; i++)
        if (!strcasecmp(bots[i].name, name)) return bots[i].id;
    return 0;
}

static void ask_inline(const char *uichat, const char *bot, int64_t bot_id, const char *query, const char *offset) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *q = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, q, "@type", "getInlineQueryResults");
    yyjson_mut_obj_add_int(d, q, "bot_user_id", bot_id);
    yyjson_mut_obj_add_int(d, q, "chat_id", strtoll(uichat, NULL, 10));
    yyjson_mut_obj_add_strcpy(d, q, "query", query);
    yyjson_mut_obj_add_strcpy(d, q, "offset", offset);
    char qo[600];
    snprintf(qo, sizeof qo, "%s%s%s", query, *offset ? "\t" : "", offset);
    uc_trim_cut(qo);
    send_req(d, q, extra_of("inr", uichat, bot, qo));
}

/* more of a bot's results (the picker scrolled to the end) */
void tg_cmd_inline_more(const char *uichat, const char *bot, const char *query, const char *offset) {
    tg_lock();
    int64_t id = known_bot(bot);
    tg_unlock();
    if (id && offset && *offset) ask_inline(uichat, bot, id, query, offset);
}

/* what a bot's hint says ("Search Images"): an `inline_hint` event */
void tg_cmd_inline_hint(const char *uichat, const char *bot) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, o, "@type", "searchPublicChat");
    yyjson_mut_obj_add_strcpy(d, o, "username", bot);
    send_req(d, o, extra_of("inh", uichat, bot, ""));
}

/* the inline results as picker items: "send" = "inline:<query id>:<result id>" */
static int emit_inline_items(const char *bot, const char *query, yyjson_val *o, bool more) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *e = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, e);
    char title[300];
    snprintf(title, sizeof title, "@%s %s", bot, query);
    yyjson_mut_obj_add_str(d, e, "ev", "stickers");
    yyjson_mut_obj_add_str(d, e, "section", "inline");
    yyjson_mut_obj_add_strcpy(d, e, "title", title);
    if (more) yyjson_mut_obj_add_bool(d, e, "append", true);
    yyjson_mut_val *items = yyjson_mut_arr(d);
    char qid[32];
    snprintf(qid, sizeof qid, "%" PRId64, int64_of(yyjson_obj_get(o, "inline_query_id")));
    size_t i, n;
    int count = 0;
    yyjson_val *r;
    yyjson_arr_foreach(yyjson_obj_get(o, "results"), i, n, r) {
        const char *t = uc_str(r, "@type"), *rid = uc_str(r, "id");
        if (!t || !rid) continue;
        yyjson_mut_val *it = yyjson_mut_obj(d);
        char send[400];
        snprintf(send, sizeof send, "inline:%s:%s", qid, rid);
        yyjson_mut_obj_add_strcpy(d, it, "send", send);
        yyjson_mut_obj_add_str(d, it, "kind", "inline");
        bool ok = false;
        if (!strcmp(t, "inlineQueryResultPhoto")) {
            /* the biggest up to 1280 px: shown big in the grid */
            yyjson_val *sizes = yyjson_obj_get(yyjson_obj_get(r, "photo"), "sizes"), *sz, *best = NULL;
            size_t k, m;
            int64_t bw = 0;
            yyjson_arr_foreach(sizes, k, m, sz) {
                int64_t w = int64_of(yyjson_obj_get(sz, "width"));
                if (!best || (w <= 1280 && w > bw)) { best = sz; bw = w; }
            }
            if (best) {
                add_media(d, it, "photo", yyjson_obj_get(best, "photo"), bw, int64_of(yyjson_obj_get(best, "height")));
                ok = true;
            }
        } else if (!strcmp(t, "inlineQueryResultAnimation")) {
            gif_media(d, it, yyjson_obj_get(r, "animation"));
            ok = true;
        } else if (!strcmp(t, "inlineQueryResultSticker")) {
            sticker_media(d, it, yyjson_obj_get(r, "sticker"));
            ok = true;
        } else {
            /* articles, videos, documents…: their small picture, if any */
            yyjson_val *th = yyjson_obj_get(r, "thumbnail");
            if (!th) th = yyjson_obj_get(yyjson_obj_get(r, "video"), "thumbnail");
            if (th && still_format(th)) {
                add_media(d, it, "photo", yyjson_obj_get(th, "file"), int64_of(yyjson_obj_get(th, "width")), int64_of(yyjson_obj_get(th, "height")));
                ok = true;
            } else {
                /* words only (articles from text bots): a tile with its title */
                yyjson_mut_val *m = yyjson_mut_obj(d);
                yyjson_mut_obj_add_str(d, m, "kind", "text");
                yyjson_mut_obj_add_str(d, m, "file", "");
                yyjson_mut_obj_add_int(d, m, "w", 4);
                yyjson_mut_obj_add_int(d, m, "h", 3);
                yyjson_mut_obj_add_val(d, it, "media", m);
                ok = true;
            }
            /* a title and line to show (any result has them, articles most) */
            const char *ti = uc_str(r, "title"), *de = uc_str(r, "description");
            char label[600];
            snprintf(label, sizeof label, "%s%s%s", ti ? ti : "", ti && de && *de ? " — " : "", de ? de : "");
            if (*label) yyjson_mut_obj_add_strcpy(d, it, "emoji", label);
        }
        if (!ok) continue;
        yyjson_mut_arr_append(items, it);
        count++;
    }
    yyjson_mut_obj_add_val(d, e, "items", items);
    if (count) uc_emit_doc(d);
    else yyjson_mut_doc_free(d);
    return count;
}

static bool ends_with(const char *s, const char *const *exts) {
    const char *dot = strrchr(s, '.');
    if (!dot) return false;
    for (; *exts; exts++)
        if (!strcasecmp(dot + 1, *exts)) return true;
    return false;
}

/* A file from disk: pictures as photos, GIFs as animations, videos as
 * videos, anything else as a document. TDLib 1.8.66 wraps the file: the
 * content's `photo` is an inputPhoto whose `photo` is the InputFile (the
 * same for animation, video, document). */
void tg_cmd_send_file(int64_t chat, int32_t topic, const char *path, const char *caption, int64_t reply_to, const char *id) {
    static const char *const photo[] = {"jpg", "jpeg", "png", "webp", NULL};
    static const char *const anim[] = {"gif", NULL};
    static const char *const video[] = {"mp4", "mkv", "webm", "mov", NULL};
    const char *type = "inputMessageDocument", *key = "document", *wrap = "inputDocument";
    if (ends_with(path, photo)) type = "inputMessagePhoto", key = "photo", wrap = "inputPhoto";
    else if (ends_with(path, anim)) type = "inputMessageAnimation", key = "animation", wrap = "inputAnimation";
    else if (ends_with(path, video)) type = "inputMessageVideo", key = "video", wrap = "inputVideo";
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *content = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, content, "@type", type);
    yyjson_mut_val *f = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, f, "@type", "inputFileLocal");
    yyjson_mut_obj_add_strcpy(d, f, "path", path);
    yyjson_mut_val *w = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, w, "@type", wrap);
    yyjson_mut_obj_add_val(d, w, key, f);
    yyjson_mut_obj_add_val(d, content, key, w);
    yyjson_mut_obj_add_val(d, content, "caption", formatted(d, caption));
    if (access(path, R_OK) != 0) {
        uc_error("can't read %s", path);
        yyjson_mut_doc_free(d);
        return;
    }
    send_content(d, content, chat, topic, reply_to, id);
}

/* The picker's lists: recent and favourite stickers, saved GIFs and the
 * installed sticker sets (each set's stickers with tg_cmd_sticker_set). */
void tg_cmd_stickers(void) {
    td_send(tg_client, "{\"@type\":\"getRecentStickers\",\"is_attached\":false,\"@extra\":\"stk:recent\"}");
    td_send(tg_client, "{\"@type\":\"getFavoriteStickers\",\"@extra\":\"stk:favorite\"}");
    td_send(tg_client, "{\"@type\":\"getSavedAnimations\",\"@extra\":\"stk:gifs\"}");
    td_send(tg_client, "{\"@type\":\"getInstalledStickerSets\",\"sticker_type\":{\"@type\":\"stickerTypeRegular\"},\"@extra\":\"stk:sets\"}");
}

void tg_cmd_sticker_set(int64_t set) {
    char req[160];
    snprintf(req, sizeof req, "{\"@type\":\"getStickerSet\",\"set_id\":%" PRId64 ",\"@extra\":\"stk:set\"}", set);
    td_send(tg_client, req);
}

/* A sticker or GIF TDLib already knows (by file id), as a message. */
void tg_cmd_send_known(int64_t chat, int32_t topic, bool gif, int64_t file, int64_t w, int64_t h, int64_t duration, const char *emoji, int64_t reply_to) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *content = yyjson_mut_obj(d);
    yyjson_mut_val *f = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, f, "@type", "inputFileId");
    yyjson_mut_obj_add_int(d, f, "id", file);
    yyjson_mut_val *w2 = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, w2, "@type", gif ? "inputAnimation" : "inputSticker");
    yyjson_mut_obj_add_val(d, w2, gif ? "animation" : "sticker", f);
    yyjson_mut_obj_add_int(d, w2, "width", w);
    yyjson_mut_obj_add_int(d, w2, "height", h);
    if (gif) yyjson_mut_obj_add_int(d, w2, "duration", duration);
    yyjson_mut_obj_add_str(d, content, "@type", gif ? "inputMessageAnimation" : "inputMessageSticker");
    yyjson_mut_obj_add_val(d, content, gif ? "animation" : "sticker", w2);
    if (!gif && emoji) yyjson_mut_obj_add_strcpy(d, content, "emoji", emoji);
    send_content(d, content, chat, topic, reply_to, NULL);
}

/* Put an emoji reaction on a message, or take yours back. */
void tg_cmd_react(int64_t chat, int64_t message, const char *emoji, bool on) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", on ? "addMessageReaction" : "removeMessageReaction");
    yyjson_mut_obj_add_str(d, o, "@extra", "react");
    yyjson_mut_obj_add_int(d, o, "chat_id", chat);
    yyjson_mut_obj_add_int(d, o, "message_id", message);
    yyjson_mut_val *type = yyjson_mut_obj(d);
    yyjson_mut_obj_add_str(d, type, "@type", "reactionTypeEmoji");
    yyjson_mut_obj_add_strcpy(d, type, "emoji", emoji);
    yyjson_mut_obj_add_val(d, o, "reaction_type", type);
    if (on) {
        yyjson_mut_obj_add_bool(d, o, "is_big", false);
        yyjson_mut_obj_add_bool(d, o, "update_recent_reactions", true);
    }
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

/* Which reactions a message can get: a `reaction_choices` event. */
void tg_cmd_reaction_choices(int64_t chat, int64_t message) {
    char req[200];
    snprintf(req, sizeof req, "{\"@type\":\"getMessageAvailableReactions\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64 ",\"row_size\":8,\"@extra\":\"react:%" PRId64 "\"}",
             chat, message, message);
    td_send(tg_client, req);
}

/* Change a message's text (or a picture's caption). */
void tg_cmd_edit(int64_t chat, int64_t message, const char *text, bool caption) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", caption ? "editMessageCaption" : "editMessageText");
    yyjson_mut_obj_add_str(d, o, "@extra", "edit");
    yyjson_mut_obj_add_int(d, o, "chat_id", chat);
    yyjson_mut_obj_add_int(d, o, "message_id", message);
    if (caption) {
        yyjson_mut_obj_add_val(d, o, "caption", formatted(d, text));
    } else {
        yyjson_mut_val *content = yyjson_mut_obj(d);
        yyjson_mut_obj_add_str(d, content, "@type", "inputMessageText");
        yyjson_mut_obj_add_val(d, content, "text", formatted(d, text));
        yyjson_mut_obj_add_val(d, o, "input_message_content", content);
    }
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

/* Delete a message, for everyone when `revoke` (as Telegram allows). */
void tg_cmd_delete(int64_t chat, int64_t message, bool revoke) {
    char req[200];
    snprintf(req, sizeof req, "{\"@type\":\"deleteMessages\",\"chat_id\":%" PRId64 ",\"message_ids\":[%" PRId64 "],\"revoke\":%s,\"@extra\":\"delete\"}",
             chat, message, revoke ? "true" : "false");
    td_send(tg_client, req);
}

/* A chat's bio / description for the right pane: an `info` event. */
void tg_cmd_info(int64_t chat) {
    tg_lock();
    chat_t *c = chat_get(chat, false);
    char kind = c ? c->kind : 0;
    int64_t of = c ? c->kind_id : 0;
    tg_unlock();
    if (!kind) return;
    const char *fn = kind == 'u' ? "getUserFullInfo" : kind == 'b' ? "getBasicGroupFullInfo" : "getSupergroupFullInfo";
    const char *field = kind == 'u' ? "user_id" : kind == 'b' ? "basic_group_id" : "supergroup_id";
    char req[200];
    snprintf(req, sizeof req, "{\"@type\":\"%s\",\"%s\":%" PRId64 ",\"@extra\":\"info:%" PRId64 "\"}", fn, field, of, chat);
    td_send(tg_client, req);
}

/* One message, for showing what another one replies to. */
void tg_cmd_get(int64_t chat, int64_t message) {
    char req[200];
    snprintf(req, sizeof req, "{\"@type\":\"getMessage\",\"chat_id\":%" PRId64 ",\"message_id\":%" PRId64 ",\"@extra\":\"ctx\"}", chat, message);
    td_send(tg_client, req);
}

void tg_cmd_download(int64_t file) {
    char req[256];
    snprintf(req, sizeof req,
             "{\"@type\":\"downloadFile\",\"file_id\":%" PRId64
             ",\"priority\":16,\"offset\":0,\"limit\":0,\"synchronous\":false,\"@extra\":\"dl\"}",
             file);
    td_send(tg_client, req);
}

void tg_cmd_read(int64_t chat, int64_t message) {
    char req[256];
    snprintf(req, sizeof req, "{\"@type\":\"openChat\",\"chat_id\":%" PRId64 ",\"@extra\":\"quiet\"}", chat);
    td_send(tg_client, req);
    snprintf(req, sizeof req,
             "{\"@type\":\"viewMessages\",\"chat_id\":%" PRId64 ",\"message_ids\":[%" PRId64
             "],\"force_read\":true,\"@extra\":\"quiet\"}",
             chat, message);
    td_send(tg_client, req);
}
