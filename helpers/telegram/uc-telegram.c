/* uc-telegram: Telegram helper for chat, on TDLib's JSON interface.
 * Protocol: docs/PROTOCOL.md. Login: QR or phone (then
 * code, then 2FA password). */
#define _GNU_SOURCE
#include "../common/uc.h"
#include "tgchats.h"
#include "tgcall.h"
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <td/telegram/td_json_client.h>
#include <malloc.h>
#include <time.h>

int tg_client;
static const char *dir;
static int api_id;
static char api_hash[128];

/* "<api_id> <api_hash>" from $XDG_CONFIG_HOME/underchat/telegram-app (or
 * ~/.config/...): the hash (into api_hash) and *id, or NULL. */
static const char *app_from_file(int *id) {
    char path[4096];
    const char *xdg = getenv("XDG_CONFIG_HOME"), *home = getenv("HOME");
    if (xdg && *xdg) snprintf(path, sizeof path, "%s/underchat/telegram-app", xdg);
    else if (home) snprintf(path, sizeof path, "%s/.config/underchat/telegram-app", home);
    else return NULL;
    FILE *f = fopen(path, "r");
    if (!f) return NULL;
    char hash[128] = "";
    int n = fscanf(f, "%d %127s", id, hash);
    fclose(f);
    if (n != 2) { *id = 0; return NULL; }
    snprintf(api_hash, sizeof api_hash, "%s", hash);
    return api_hash;
}
static atomic_bool done;
static atomic_bool test_dc; /* UC_TG_TEST_DC=1: Telegram test servers */

/* Send {"@type":type, "@extra":extra, k:v...} with string values (NULL ends). */
static void td_req(const char *type, const char *extra, ...) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", type);
    if (extra) yyjson_mut_obj_add_str(d, o, "@extra", extra);
    va_list ap;
    va_start(ap, extra);
    const char *k;
    while ((k = va_arg(ap, const char *))) yyjson_mut_obj_add_strcpy(d, o, k, va_arg(ap, const char *));
    va_end(ap);
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

static void set_parameters(void) {
    char db[4096], files[4096];
    snprintf(db, sizeof db, "%s/td", dir);
    snprintf(files, sizeof files, "%s/files", dir);
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "@type", "setTdlibParameters");
    yyjson_mut_obj_add_str(d, o, "@extra", "auth");
    yyjson_mut_obj_add_bool(d, o, "use_test_dc", atomic_load(&test_dc));
    yyjson_mut_obj_add_str(d, o, "database_directory", db);
    yyjson_mut_obj_add_str(d, o, "files_directory", files);
    yyjson_mut_obj_add_bool(d, o, "use_file_database", true);
    yyjson_mut_obj_add_bool(d, o, "use_chat_info_database", true);
    yyjson_mut_obj_add_bool(d, o, "use_message_database", true);
    yyjson_mut_obj_add_bool(d, o, "use_secret_chats", false);
    yyjson_mut_obj_add_int(d, o, "api_id", api_id);
    yyjson_mut_obj_add_str(d, o, "api_hash", api_hash);
    yyjson_mut_obj_add_str(d, o, "system_language_code", "en");
    yyjson_mut_obj_add_str(d, o, "device_model", "Desktop");
    yyjson_mut_obj_add_str(d, o, "system_version", "Linux");
    yyjson_mut_obj_add_str(d, o, "application_version", "underchat 0.0.1");
    char *s = yyjson_mut_write(d, 0, NULL);
    td_send(tg_client, s);
    free(s);
    yyjson_mut_doc_free(d);
}

static const char *code_hint(yyjson_val *info) {
    const char *t = uc_str(yyjson_obj_get(info, "type"), "@type");
    if (!t) return NULL;
    if (strstr(t, "TelegramMessage")) return "sent to your Telegram app on another device";
    if (strstr(t, "Sms")) return "sent by SMS";
    if (strstr(t, "Call")) return "you will get a call";
    if (strstr(t, "Fragment")) return "sent to fragment.com";
    if (strstr(t, "FirebaseAndroid") || strstr(t, "FirebaseIos")) return "sent by SMS";
    return NULL;
}

static void on_auth_state(yyjson_val *st) {
    const char *t = uc_str(st, "@type");
    fprintf(stderr, "auth state %s\n", t);
    if (!strcmp(t, "authorizationStateWaitTdlibParameters")) {
        set_parameters();
    } else if (!strcmp(t, "authorizationStateWaitPhoneNumber")) {
        yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
        yyjson_mut_val *o = yyjson_mut_obj(d);
        yyjson_mut_doc_set_root(d, o);
        yyjson_mut_obj_add_str(d, o, "ev", "auth");
        yyjson_mut_obj_add_str(d, o, "state", "need_login");
        yyjson_mut_val *m = yyjson_mut_arr(d);
        yyjson_mut_arr_add_str(d, m, "qr");
        yyjson_mut_arr_add_str(d, m, "phone");
        yyjson_mut_arr_add_str(d, m, "bot");
        yyjson_mut_obj_add_val(d, o, "methods", m);
        uc_emit_doc(d);
    } else if (!strcmp(t, "authorizationStateWaitOtherDeviceConfirmation")) {
        uc_auth("qr", "link", uc_str(st, "link"), NULL);
    } else if (!strcmp(t, "authorizationStateWaitCode")) {
        uc_auth("code", "hint", code_hint(yyjson_obj_get(st, "code_info")), NULL);
    } else if (!strcmp(t, "authorizationStateWaitPassword")) {
        const char *h = uc_str(st, "password_hint");
        uc_auth("password", "hint", (h && *h) ? h : NULL, NULL);
    } else if (!strcmp(t, "authorizationStateWaitRegistration")) {
        uc_error("this number has no Telegram account; sign up in the phone app first");
    } else if (!strcmp(t, "authorizationStateWaitEmailAddress") || !strcmp(t, "authorizationStateWaitEmailCode")) {
        uc_error("Telegram asks for an e-mail login, which chat can't do yet; log in by QR code");
    } else if (!strcmp(t, "authorizationStateReady")) {
        td_req("getMe", "me", NULL);
    } else if (!strcmp(t, "authorizationStateLoggingOut")) {
        /* wait for Closed */
    } else if (!strcmp(t, "authorizationStateClosed")) {
        atomic_store(&done, true);
    }
}

static void on_me(yyjson_val *u) {
    char name[512];
    const char *f = uc_str(u, "first_name"), *l = uc_str(u, "last_name");
    snprintf(name, sizeof name, "%s%s%s", f ? f : "", (l && *l) ? " " : "", (l && *l) ? l : "");
    const char *phone = uc_str(u, "phone_number");
    char id[64];
    if (phone && *phone) snprintf(id, sizeof id, "+%s", phone);
    else snprintf(id, sizeof id, "%lld", (long long)yyjson_get_sint(yyjson_obj_get(u, "id")));
    uc_auth("ready", "name", name, "id", id, NULL);
}

static bool update(const char *t, yyjson_val *o, const char *extra) {
    tg_lock();
    bool known = tg_update(t, o, extra);
    tg_unlock();
    return known;
}

static void *td_loop(void *arg) {
    (void)arg;
    bool logging_out = false;
    time_t trimmed = time(NULL);
    while (!atomic_load(&done)) {
        /* what TDLib freed (chats and messages it unloaded) back to the
         * system, now and then */
        if (time(NULL) - trimmed >= 60) {
            trimmed = time(NULL);
#ifdef __GLIBC__
            malloc_trim(0);
#endif
        }
        const char *r = td_receive(1.0);
        if (!r) continue;
        yyjson_doc *doc = yyjson_read(r, strlen(r), 0);
        yyjson_val *o = yyjson_doc_get_root(doc);
        const char *t = uc_str(o, "@type"), *extra = uc_str(o, "@extra");
        if (!t) { yyjson_doc_free(doc); continue; }
        if (!strcmp(t, "updateAuthorizationState")) {
            yyjson_val *st = yyjson_obj_get(o, "authorization_state");
            if (!strcmp(uc_str(st, "@type"), "authorizationStateLoggingOut")) logging_out = true;
            on_auth_state(st);
        } else if (tg_td_answer(t, o, extra)) {
            /* a script's own request */
        } else if (tg_find_answer(t, o, extra)) {
            /* a part of a find */
        } else if (!strcmp(t, "error") && uc_str(o, "message") && strstr(uc_str(o, "message"), "Can't lock file")) {
            /* the session is open in another program: waiting won't help */
            uc_error("this Telegram account is open in another chat window; close that one first");
            yyjson_doc_free(doc);
            exit(1);
        } else if (!strcmp(t, "error") && extra && (!strncmp(extra, "mem:", 4) || !strncmp(extra, "inl:", 4) || !strncmp(extra, "inr:", 4) || !strncmp(extra, "inh:", 4) || !strcmp(extra, "vote") || !strcmp(extra, "press") || !strncmp(extra, "cmds:", 5))) {
            /* @ lists, inline bots, votes: no answer is an answer */
            update(t, o, extra);
        } else if (!strcmp(t, "error") && extra && strcmp(extra, "quiet") && strncmp(extra, "full:", 5) && strcmp(extra, "ctx") && strncmp(extra, "info:", 5) && strncmp(extra, "stk:", 4) && strcmp(extra, "refetch") && strcmp(extra, "emoji")) {
            const char *msg = uc_str(o, "message");
            if (msg && !strcmp(msg, "PHONE_CODE_INVALID")) uc_error("wrong code, try again");
            else if (msg && !strcmp(msg, "ACCESS_TOKEN_INVALID")) uc_error("that bot token is not valid (get it from @BotFather)");
            else if (msg && !strcmp(msg, "PASSWORD_HASH_INVALID")) uc_error("wrong password, try again");
            else if (msg && !strcmp(msg, "PHONE_NUMBER_INVALID")) uc_error("that phone number is not valid");
            else if (msg && strstr(msg, "API_ID")) uc_error("Telegram rejected the app id/hash (%s)", msg);
            else if (msg && !strcmp(extra, "call") && strstr(msg, "PRIVACY")) uc_error("call: this person doesn't take calls from you");
            else if (msg && !strcmp(extra, "call") && strstr(msg, "VERSION_OUTDATED")) uc_error("call: their Telegram app is too old for calls");
            else if (msg && !strcmp(extra, "call")) uc_error("call: %s", msg);
            else uc_error_for(tg_extra_id(extra), "%s", msg ? msg : "Telegram error");
        } else if (!strcmp(t, "user") && extra && !strcmp(extra, "me")) {
            static bool chats_started;
            on_me(o);
            if (!chats_started) {
                chats_started = true;
                tg_call_init();
                tg_lock();
                tg_ready();
                tg_unlock();
            }
        } else if (!update(t, o, extra)) {
            tg_call_update(t, o);
        }
        yyjson_doc_free(doc);
    }
    if (logging_out) uc_auth("logged_out", NULL);
    return NULL;
}

/* "<chat>:<topic>" names a forum topic; the chat number alone, 0 */
static int32_t topic_of(const char *chat) {
    const char *c = chat ? strchr(chat, ':') : NULL;
    return c ? (int32_t)strtol(c + 1, NULL, 10) : 0;
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: uc-telegram <dir>\n");
        return 2;
    }
    /* two malloc arenas for TDLib's threads, not one each: an arena keeps
     * what its thread freed */
#ifdef __GLIBC__
    mallopt(M_ARENA_MAX, 2);
#endif
    dir = argv[1];
    if (uc_mkdirs(dir)) {
        perror(dir);
        return 1;
    }
    atomic_store(&test_dc, getenv("UC_TG_TEST_DC") && !strcmp(getenv("UC_TG_TEST_DC"), "1"));
    td_execute("{\"@type\":\"setLogVerbosityLevel\",\"new_verbosity_level\":1}");
    pthread_t th;
    bool started = false;
    yyjson_doc *doc;
    while ((doc = uc_read_cmd())) {
        yyjson_val *c = yyjson_doc_get_root(doc);
        const char *cmd = uc_str(c, "cmd");
        if (!cmd) {
            uc_error("command without \"cmd\"");
        } else if (!strcmp(cmd, "start")) {
            if (started) { uc_error("already started"); goto next; }
            /* the app id (my.telegram.org): from start, else TG_APIID and
             * TG_APIHASH, else the file telegram-app in chat's config folder
             * ("<api_id> <api_hash>") */
            const char *hash = uc_str(c, "api_hash");
            api_id = (int)yyjson_get_int(yyjson_obj_get(c, "api_id"));
            if (!api_id || !hash) {
                const char *eid = getenv("TG_APIID"), *ehash = getenv("TG_APIHASH");
                api_id = eid ? atoi(eid) : 0;
                hash = ehash;
            }
            if (!api_id || !hash) hash = app_from_file(&api_id);
            if (!api_id || !hash || !*hash || strlen(hash) >= sizeof api_hash) {
                uc_error("Telegram needs an app id: get one at my.telegram.org, then put \"<api_id> <api_hash>\" "
                         "into ~/.config/underchat/telegram-app (or set TG_APIID and TG_APIHASH)");
                goto next;
            }
            if (hash != api_hash) snprintf(api_hash, sizeof api_hash, "%s", hash);
            tg_client = td_create_client_id();
            pthread_create(&th, NULL, td_loop, NULL);
            started = true;
            td_req("getOption", "quiet", "name", "version", NULL); /* first request starts the client */
        } else if (!started) {
            uc_error("send start first");
        } else if (!strcmp(cmd, "login")) {
            const char *m = uc_str(c, "method");
            if (m && !strcmp(m, "qr")) {
                yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
                yyjson_mut_val *o = yyjson_mut_obj(d);
                yyjson_mut_doc_set_root(d, o);
                yyjson_mut_obj_add_str(d, o, "@type", "requestQrCodeAuthentication");
                yyjson_mut_obj_add_str(d, o, "@extra", "auth");
                yyjson_mut_obj_add_val(d, o, "other_user_ids", yyjson_mut_arr(d));
                char *s = yyjson_mut_write(d, 0, NULL);
                td_send(tg_client, s);
                free(s);
                yyjson_mut_doc_free(d);
            } else if (m && !strcmp(m, "phone") && uc_str(c, "phone")) {
                td_req("setAuthenticationPhoneNumber", "auth", "phone_number", uc_str(c, "phone"), NULL);
            } else if (m && !strcmp(m, "bot") && uc_str(c, "token")) {
                td_req("checkAuthenticationBotToken", "auth", "token", uc_str(c, "token"), NULL);
            } else {
                uc_error("login needs method qr, phone with a number, or bot with its token");
            }
        } else if (!strcmp(cmd, "code") && uc_str(c, "value")) {
            td_req("checkAuthenticationCode", "auth", "code", uc_str(c, "value"), NULL);
        } else if (!strcmp(cmd, "password") && uc_str(c, "value")) {
            td_req("checkAuthenticationPassword", "auth", "password", uc_str(c, "value"), NULL);
        } else if (!strcmp(cmd, "history") && uc_str(c, "chat")) {
            const char *before = uc_str(c, "before");
            int limit = (int)yyjson_get_int(yyjson_obj_get(c, "limit"));
            const char *near = uc_str(c, "around") ? uc_str(c, "around") : uc_str(c, "after");
            if (near)
                tg_cmd_history_near(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), strtoll(near, NULL, 10), !uc_str(c, "around"), limit, uc_str(c, "id"));
            else tg_cmd_history(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), before ? strtoll(before, NULL, 10) : 0, limit, uc_str(c, "id"));
        } else if (!strcmp(cmd, "td")) {
            tg_cmd_td(yyjson_obj_get(c, "request"), uc_str(c, "id"));
        } else if (!strcmp(cmd, "find") && uc_str(c, "query")) {
            tg_cmd_find(uc_str(c, "query"), yyjson_get_bool(yyjson_obj_get(c, "more")), uc_str(c, "id"));
        } else if (!strcmp(cmd, "search") && uc_str(c, "query")) {
            tg_cmd_search(uc_str(c, "chat"), uc_str(c, "query"), (int)yyjson_get_int(yyjson_obj_get(c, "limit")), uc_str(c, "id"));
        } else if (!strcmp(cmd, "topics") && uc_str(c, "chat")) {
            tg_cmd_topics(strtoll(uc_str(c, "chat"), NULL, 10));
        } else if (!strcmp(cmd, "send") && uc_str(c, "chat") && uc_str(c, "text")) {
            const char *r = uc_str(c, "reply_to");
            tg_cmd_send(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), uc_str(c, "text"), r ? strtoll(r, NULL, 10) : 0,
                        yyjson_obj_get(c, "mentions"), uc_str(c, "id"));
        } else if (!strcmp(cmd, "send_file") && uc_str(c, "chat") && uc_str(c, "path")) {
            const char *r = uc_str(c, "reply_to");
            tg_cmd_send_file(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), uc_str(c, "path"), uc_str(c, "caption"), r ? strtoll(r, NULL, 10) : 0,
                             uc_str(c, "id"));
        } else if (!strcmp(cmd, "edit") && uc_str(c, "chat") && uc_str(c, "message") && uc_str(c, "text")) {
            tg_cmd_edit(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10), uc_str(c, "text"),
                        yyjson_get_bool(yyjson_obj_get(c, "caption")));
        } else if (!strcmp(cmd, "delete") && uc_str(c, "chat") && uc_str(c, "message")) {
            yyjson_val *rv = yyjson_obj_get(c, "revoke");
            tg_cmd_delete(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10), rv ? yyjson_get_bool(rv) : true);
        } else if (!strcmp(cmd, "react") && uc_str(c, "chat") && uc_str(c, "message") && uc_str(c, "emoji")) {
            yyjson_val *on = yyjson_obj_get(c, "on");
            tg_cmd_react(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10), uc_str(c, "emoji"), on ? yyjson_get_bool(on) : true);
        } else if (!strcmp(cmd, "reaction_choices") && uc_str(c, "chat") && uc_str(c, "message")) {
            tg_cmd_reaction_choices(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10));
        } else if (!strcmp(cmd, "custom_emoji") && uc_str(c, "ids")) {
            tg_cmd_custom_emoji(uc_str(c, "ids"));
        } else if (!strcmp(cmd, "stickers")) {
            tg_cmd_stickers();
        } else if (!strcmp(cmd, "sticker_set") && uc_str(c, "set")) {
            tg_cmd_sticker_set(strtoll(uc_str(c, "set"), NULL, 10));
        } else if ((!strcmp(cmd, "send_sticker") || !strcmp(cmd, "send_gif")) && uc_str(c, "chat") && uc_str(c, "file")) {
            const char *r = uc_str(c, "reply_to");
            tg_cmd_send_known(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), !strcmp(cmd, "send_gif"), strtoll(uc_str(c, "file"), NULL, 10),
                              yyjson_get_sint(yyjson_obj_get(c, "w")), yyjson_get_sint(yyjson_obj_get(c, "h")),
                              yyjson_get_sint(yyjson_obj_get(c, "duration")), uc_str(c, "emoji"), r ? strtoll(r, NULL, 10) : 0);
        } else if (!strcmp(cmd, "info") && uc_str(c, "chat")) {
            tg_cmd_info(strtoll(uc_str(c, "chat"), NULL, 10));
        } else if (!strcmp(cmd, "get") && uc_str(c, "chat") && uc_str(c, "message")) {
            tg_cmd_get(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10));
        } else if (!strcmp(cmd, "read") && uc_str(c, "chat") && uc_str(c, "message")) {
            tg_cmd_read(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10));
        } else if (!strcmp(cmd, "download") && uc_str(c, "file")) {
            tg_cmd_download(strtoll(uc_str(c, "file"), NULL, 10));
        } else if (!strcmp(cmd, "call") && uc_str(c, "chat")) {
            /* a private chat's id is the person's */
            tg_cmd_call(strtoll(uc_str(c, "chat"), NULL, 10), yyjson_get_bool(yyjson_obj_get(c, "video")));
        } else if (!strcmp(cmd, "video")) {
            tg_cmd_video(uc_str(c, "mode"));
        } else if (!strcmp(cmd, "answer") && uc_str(c, "call")) {
            tg_cmd_answer(strtoll(uc_str(c, "call"), NULL, 10));
        } else if (!strcmp(cmd, "hangup") && uc_str(c, "call")) {
            tg_cmd_hangup(strtoll(uc_str(c, "call"), NULL, 10));
        } else if (!strcmp(cmd, "mute")) {
            tg_cmd_mute(yyjson_get_bool(yyjson_obj_get(c, "on")));
        } else if (!strcmp(cmd, "members") && uc_str(c, "chat")) {
            tg_cmd_members(uc_str(c, "chat"), uc_str(c, "query") ? uc_str(c, "query") : "");
        } else if (!strcmp(cmd, "inline") && uc_str(c, "chat") && uc_str(c, "bot")) {
            tg_cmd_inline(uc_str(c, "chat"), uc_str(c, "bot"), uc_str(c, "query") ? uc_str(c, "query") : "");
        } else if (!strcmp(cmd, "press") && uc_str(c, "chat") && uc_str(c, "message")) {
            tg_cmd_press(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10), uc_str(c, "data"));
        } else if (!strcmp(cmd, "commands") && uc_str(c, "chat")) {
            tg_cmd_commands(uc_str(c, "chat"));
        } else if (!strcmp(cmd, "inline_more") && uc_str(c, "chat") && uc_str(c, "bot")) {
            tg_cmd_inline_more(uc_str(c, "chat"), uc_str(c, "bot"), uc_str(c, "query") ? uc_str(c, "query") : "", uc_str(c, "offset"));
        } else if (!strcmp(cmd, "inline_hint") && uc_str(c, "chat") && uc_str(c, "bot")) {
            tg_cmd_inline_hint(uc_str(c, "chat"), uc_str(c, "bot"));
        } else if (!strcmp(cmd, "vote") && uc_str(c, "chat") && uc_str(c, "message")) {
            tg_cmd_vote(strtoll(uc_str(c, "chat"), NULL, 10), strtoll(uc_str(c, "message"), NULL, 10), yyjson_obj_get(c, "options"));
        } else if (!strcmp(cmd, "send_inline") && uc_str(c, "chat") && uc_str(c, "query_id") && uc_str(c, "result_id")) {
            const char *r = uc_str(c, "reply_to");
            tg_cmd_send_inline(strtoll(uc_str(c, "chat"), NULL, 10), topic_of(uc_str(c, "chat")), uc_str(c, "query_id"), uc_str(c, "result_id"),
                               r ? strtoll(r, NULL, 10) : 0);
        } else if (!strcmp(cmd, "deafen")) {
            tg_cmd_deafen(yyjson_get_bool(yyjson_obj_get(c, "on")));
        } else if (!strcmp(cmd, "call_noise")) {
            tg_cmd_noise(yyjson_get_bool(yyjson_obj_get(c, "off")));
        } else if (!strcmp(cmd, "call_devices")) {
            tg_cmd_devices(uc_str(c, "input"), uc_str(c, "output"));
        } else if (!strcmp(cmd, "logout")) {
            td_req("logOut", "auth", NULL);
        } else if (!strcmp(cmd, "quit")) {
            tg_call_quit();
            yyjson_doc_free(doc);
            break;
        } else {
            uc_error_for(uc_str(c, "id"), "unknown command %s", cmd);
        }
    next:
        yyjson_doc_free(doc);
        if (atomic_load(&done)) break;
    }
    if (started) {
        if (!atomic_load(&done)) td_req("close", "quiet", NULL);
        pthread_join(th, NULL);
    }
    return 0;
}
