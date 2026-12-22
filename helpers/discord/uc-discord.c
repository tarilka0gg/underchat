/* uc-discord: Discord helper for chat. Login = a QR code scanned with the
 * Discord phone app (the desktop app's "remote auth"), or a user token; the
 * token is checked against GET /users/@me and stored in <dir>/token (0600).
 * Protocol: docs/PROTOCOL.md.
 * Using a user token from a third-party client breaks Discord's ToS; the user
 * accepted that risk. */
#define _GNU_SOURCE
#include "dc.h"
#include <curl/curl.h>
#include <fcntl.h>
#include <openssl/evp.h>
#include <openssl/rsa.h>
#include <openssl/x509.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <sys/wait.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>


static char token_path[4096], acct_dir[4096];

size_t on_body(char *d, size_t s, size_t n, void *u) {
    buf *b = u;
    char *p = realloc(b->p, b->n + s * n + 1);
    if (!p) return 0;
    memcpy(p + b->n, d, s * n);
    b->n += s * n;
    p[b->n] = 0;
    b->p = p;
    return s * n;
}

/* 1 = valid (ready emitted), 0 = rejected, -1 = network trouble */
static int check_token(const char *token) {
    CURL *c = curl_easy_init();
    if (!c) return -1;
    char auth[4200];
    snprintf(auth, sizeof auth, "Authorization: %s", token);
    struct curl_slist *h = curl_slist_append(NULL, auth);
    buf b = {0};
    curl_easy_setopt(c, CURLOPT_URL, API "/users/@me");
    curl_easy_setopt(c, CURLOPT_HTTPHEADER, h);
    curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
    curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, on_body);
    curl_easy_setopt(c, CURLOPT_WRITEDATA, &b);
    curl_easy_setopt(c, CURLOPT_TIMEOUT, 20L);
    CURLcode rc = curl_easy_perform(c);
    long status = 0;
    curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &status);
    curl_slist_free_all(h);
    curl_easy_cleanup(c);
    int ok = -1;
    if (rc != CURLE_OK) {
        uc_error("can't reach Discord: %s", curl_easy_strerror(rc));
    } else if (status == 200) {
        yyjson_doc *d = yyjson_read(b.p ? b.p : "", b.n, 0);
        yyjson_val *u = yyjson_doc_get_root(d);
        const char *g = uc_str(u, "global_name"), *name = uc_str(u, "username");
        uc_auth("ready", "name", (g && *g) ? g : name, "id", name, NULL);
        /* logged in: chats */
        dc_start(token, acct_dir);
        yyjson_doc_free(d);
        ok = 1;
    } else if (status == 401) {
        uc_error("Discord rejected the token");
        ok = 0;
    } else {
        uc_error("Discord answered HTTP %ld", status);
    }
    free(b.p);
    return ok;
}

static void need_login(void) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", "auth");
    yyjson_mut_obj_add_str(d, o, "state", "need_login");
    yyjson_mut_val *m = yyjson_mut_arr(d);
    yyjson_mut_arr_add_str(d, m, "qr");
    yyjson_mut_arr_add_str(d, m, "token");
    yyjson_mut_obj_add_val(d, o, "methods", m);
    uc_emit_doc(d);
}

static char *read_token(void) {
    FILE *f = fopen(token_path, "r");
    if (!f) return NULL;
    char *line = NULL;
    size_t cap = 0;
    if (getline(&line, &cap, f) < 0) { free(line); line = NULL; }
    fclose(f);
    if (line) line[strcspn(line, "\r\n")] = 0;
    return line;
}

static int save_token(const char *t) {
    int fd = open(token_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return -1;
    size_t n = strlen(t);
    int ok = write(fd, t, n) == (ssize_t)n;
    close(fd);
    return ok ? 0 : -1;
}

/* ---- QR login: wss://remote-auth-gateway.discord.gg, as the desktop app ---- */

/* bumped to stop a running QR session (new login, token, logout, quit) */
static atomic_int qr_gen;

static char *b64(const unsigned char *p, size_t n, int url) {
    char *o = malloc(4 * ((n + 2) / 3) + 1);
    if (!o) return NULL;
    int len = EVP_EncodeBlock((unsigned char *)o, p, (int)n);
    if (url) {
        for (int i = 0; i < len; i++) o[i] = o[i] == '+' ? '-' : o[i] == '/' ? '_' : o[i];
        while (len && o[len - 1] == '=') o[--len] = 0;
    }
    return o;
}

/* standard or url-safe, padded or not */
static unsigned char *unb64(const char *s, size_t *n) {
    size_t len = strlen(s), j = 0;
    char *t = malloc(len + 4);
    if (!t) return NULL;
    for (size_t i = 0; i < len; i++) {
        char c = s[i];
        if (c == '\n' || c == '\r' || c == '=') continue;
        t[j++] = c == '-' ? '+' : c == '_' ? '/' : c;
    }
    size_t pad = (4 - j % 4) % 4;
    for (size_t i = 0; i < pad; i++) t[j++] = '=';
    t[j] = 0;
    unsigned char *o = malloc(j / 4 * 3 + 1);
    int got = o ? EVP_DecodeBlock(o, (unsigned char *)t, (int)j) : -1;
    free(t);
    if (got < 0 || (size_t)got < pad) { free(o); return NULL; }
    *n = (size_t)got - pad;
    return o;
}

/* RSA-OAEP with SHA-256 (and MGF1 SHA-256); NUL-terminated */
static unsigned char *decrypt_b64(EVP_PKEY *k, const char *s, size_t *outn) {
    size_t n;
    unsigned char *in = s ? unb64(s, &n) : NULL, *out = NULL;
    if (!in) return NULL;
    EVP_PKEY_CTX *c = EVP_PKEY_CTX_new(k, NULL);
    if (c && EVP_PKEY_decrypt_init(c) > 0 && EVP_PKEY_CTX_set_rsa_padding(c, RSA_PKCS1_OAEP_PADDING) > 0 &&
        EVP_PKEY_CTX_set_rsa_oaep_md(c, EVP_sha256()) > 0 && EVP_PKEY_CTX_set_rsa_mgf1_md(c, EVP_sha256()) > 0 &&
        EVP_PKEY_decrypt(c, NULL, outn, in, n) > 0 && (out = malloc(*outn + 1))) {
        if (EVP_PKEY_decrypt(c, out, outn, in, n) > 0) out[*outn] = 0;
        else { free(out); out = NULL; }
    }
    EVP_PKEY_CTX_free(c);
    free(in);
    return out;
}

static int ws_text(CURL *c, const char *s) {
    size_t sent;
    return curl_ws_send(c, s, strlen(s), &sent, 0, CURLWS_TEXT) == CURLE_OK ? 0 : -1;
}

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000L + t.tv_nsec / 1000000;
}

/* who scanned the code (for the captcha hint) */
static char scanned_by[200];

/* POST the ticket (with a solved captcha when given); the status, body in b */
static long post_ticket(const char *ticket, const char *key, const char *rqtoken, const char *session, buf *b) {
    CURL *c = curl_easy_init();
    if (!c) return 0;
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ticket", ticket);
    char *body = yyjson_mut_write(d, 0, NULL);
    yyjson_mut_doc_free(d);
    char line[8192];
    struct curl_slist *h = curl_slist_append(NULL, "Content-Type: application/json");
    h = curl_slist_append(h, "Origin: https://discord.com");
    if (key) { snprintf(line, sizeof line, "X-Captcha-Key: %s", key); h = curl_slist_append(h, line); }
    if (rqtoken) { snprintf(line, sizeof line, "X-Captcha-Rqtoken: %s", rqtoken); h = curl_slist_append(h, line); }
    if (session) { snprintf(line, sizeof line, "X-Captcha-Session-Id: %s", session); h = curl_slist_append(h, line); }
    curl_easy_setopt(c, CURLOPT_URL, "https://discord.com/api/v9/users/@me/remote-auth/login");
    curl_easy_setopt(c, CURLOPT_HTTPHEADER, h);
    curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
    curl_easy_setopt(c, CURLOPT_POSTFIELDS, body);
    curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, on_body);
    curl_easy_setopt(c, CURLOPT_WRITEDATA, b);
    curl_easy_setopt(c, CURLOPT_TIMEOUT, 20L);
    CURLcode rc = curl_easy_perform(c);
    long status = 0;
    curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &status);
    curl_slist_free_all(h);
    curl_easy_cleanup(c);
    free(body);
    if (rc != CURLE_OK) uc_error("can't reach Discord: %s", curl_easy_strerror(rc));
    return status;
}

/* The captcha window (uc-captcha, next to this program): the person solves
 * it there; its answer, or NULL when closed unsolved. */
static char *solve_captcha(const char *sitekey, const char *rqdata) {
    char exe[4096];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 32);
    if (n <= 0) return NULL;
    exe[n] = 0;
    char *slash = strrchr(exe, '/');
    if (!slash) return NULL;
    strcpy(slash + 1, "uc-captcha");
    int fds[2];
    if (pipe(fds)) return NULL;
    pid_t pid = fork();
    if (pid == 0) {
        dup2(fds[1], 1);
        close(fds[0]);
        close(fds[1]);
        execl(exe, "uc-captcha", sitekey, rqdata ? rqdata : "", (char *)NULL);
        _exit(127);
    }
    close(fds[1]);
    if (pid < 0) { close(fds[0]); return NULL; }
    buf out = {0};
    char tmp[4096];
    ssize_t got;
    while ((got = read(fds[0], tmp, sizeof tmp)) > 0) on_body(tmp, 1, (size_t)got, &out);
    close(fds[0]);
    int st;
    waitpid(pid, &st, 0);
    if (WIFEXITED(st) && WEXITSTATUS(st) == 127) uc_error("could not open the captcha window (%s)", exe);
    if (out.p) out.p[strcspn(out.p, "\r\n")] = 0;
    if (out.p && !*out.p) { free(out.p); out.p = NULL; }
    return out.p;
}

/* The ticket from the phone, exchanged for the (encrypted) token. When
 * Discord wants a captcha first, a window shows it to the person. */
static char *redeem(EVP_PKEY *k, const char *ticket) {
    buf b = {0};
    long status = post_ticket(ticket, NULL, NULL, NULL, &b);
    for (int tries = 0; status == 400 && b.p && strstr(b.p, "captcha_sitekey") && tries < 3; tries++) {
        yyjson_doc *r = yyjson_read(b.p, b.n, 0);
        yyjson_val *v = yyjson_doc_get_root(r);
        const char *sitekey = uc_str(v, "captcha_sitekey"), *rqdata = uc_str(v, "captcha_rqdata");
        const char *rqtoken = uc_str(v, "captcha_rqtoken"), *session = uc_str(v, "captcha_session_id");
        uc_auth("confirm", "name", scanned_by, "hint", "Discord wants a captcha: solve it in the window that opened.", NULL);
        char *key = solve_captcha(sitekey ? sitekey : "", rqdata);
        if (!key) {
            yyjson_doc_free(r);
            uc_error("the captcha was not solved; choose QR code to try again");
            free(b.p);
            return NULL;
        }
        free(b.p);
        b.p = NULL;
        b.n = 0;
        status = post_ticket(ticket, key, rqtoken, session, &b);
        free(key);
        yyjson_doc_free(r);
    }
    char *token = NULL;
    if (status == 200) {
        yyjson_doc *r = yyjson_read(b.p ? b.p : "", b.n, 0);
        size_t n;
        token = (char *)decrypt_b64(k, uc_str(yyjson_doc_get_root(r), "encrypted_token"), &n);
        yyjson_doc_free(r);
        if (!token) uc_error("could not read the token Discord sent");
    } else if (status) {
        fprintf(stderr, "remote-auth/login: HTTP %ld: %.300s\n", status, b.p ? b.p : "");
        uc_error("Discord refused the QR login (HTTP %ld); try again, or log in with a token", status);
    }
    free(b.p);
    return token;
}

enum { QR_AGAIN, QR_DONE, QR_FAIL };

/* One gateway session: shows a code, waits for the phone. */
static int qr_session(int gen) {
    EVP_PKEY *k = EVP_RSA_gen(2048);
    unsigned char *der = NULL;
    int dern = k ? i2d_PUBKEY(k, &der) : -1;
    if (dern <= 0) { EVP_PKEY_free(k); uc_error("could not make a key"); return QR_FAIL; }
    unsigned char sum[32];
    EVP_Digest(der, (size_t)dern, sum, NULL, EVP_sha256(), NULL);
    char *spki = b64(der, (size_t)dern, 0), *fp = b64(sum, 32, 1);
    OPENSSL_free(der);

    CURL *c = curl_easy_init();
    struct curl_slist *h = curl_slist_append(NULL, "Origin: https://discord.com");
    curl_easy_setopt(c, CURLOPT_URL, "wss://remote-auth-gateway.discord.gg/?v=2");
    curl_easy_setopt(c, CURLOPT_HTTPHEADER, h);
    curl_easy_setopt(c, CURLOPT_USERAGENT, UA);
    curl_easy_setopt(c, CURLOPT_CONNECT_ONLY, 2L);
    curl_easy_setopt(c, CURLOPT_CONNECTTIMEOUT, 20L);
    int result = QR_FAIL;
    CURLcode rc = curl_easy_perform(c);
    if (rc != CURLE_OK) {
        uc_error("can't reach Discord: %s", curl_easy_strerror(rc));
        goto out;
    }
    curl_socket_t sock;
    curl_easy_getinfo(c, CURLINFO_ACTIVESOCKET, &sock);
    buf msg = {0};
    long interval = 0, next_hb = 0;
    int acked = 1;
    for (;;) {
        if (atomic_load(&qr_gen) != gen) { result = QR_DONE; break; }
        /* everything curl already has, then wait for more */
        char tmp[16384];
        size_t got;
        const struct curl_ws_frame *m;
        int ended = 0;
        while (!ended && (rc = curl_ws_recv(c, tmp, sizeof tmp, &got, &m)) == CURLE_OK) {
            if (m->flags & CURLWS_CLOSE) {
                int code = got >= 2 ? ((unsigned char)tmp[0] << 8 | (unsigned char)tmp[1]) : 0;
                fprintf(stderr, "remote auth closed: %d\n", code);
                /* 4003: the code ran out of time; 1000 after a cancel */
                result = (code == 4003 || code == 1000) ? QR_AGAIN : QR_FAIL;
                if (result == QR_FAIL) uc_error("Discord closed the QR login (%d)", code);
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
            /* a whole message */
            yyjson_doc *d = yyjson_read(msg.p, msg.n, 0);
            yyjson_val *v = yyjson_doc_get_root(d);
            const char *op = uc_str(v, "op");
            msg.n = 0;
            if (!op) { yyjson_doc_free(d); continue; }
            if (!strcmp(op, "hello")) {
                interval = (long)yyjson_get_num(yyjson_obj_get(v, "heartbeat_interval"));
                if (interval < 1000) interval = 30000;
                next_hb = now_ms() + interval / 2;
                char *init = malloc(strlen(spki) + 64);
                sprintf(init, "{\"op\":\"init\",\"encoded_public_key\":\"%s\"}", spki);
                ws_text(c, init);
                free(init);
            } else if (!strcmp(op, "nonce_proof")) {
                size_t n;
                unsigned char *nonce = decrypt_b64(k, uc_str(v, "encrypted_nonce"), &n);
                char *proof = nonce ? b64(nonce, n, 1) : NULL;
                if (proof) {
                    char out[512];
                    snprintf(out, sizeof out, "{\"op\":\"nonce_proof\",\"nonce\":\"%s\"}", proof);
                    ws_text(c, out);
                } else {
                    uc_error("could not answer Discord's check");
                    ended = 1;
                }
                free(nonce);
                free(proof);
            } else if (!strcmp(op, "pending_remote_init")) {
                const char *theirs = uc_str(v, "fingerprint");
                if (!theirs || strcmp(theirs, fp)) {
                    /* not our key: start over */
                    result = QR_AGAIN;
                    ended = 1;
                } else {
                    char link[200];
                    snprintf(link, sizeof link, "https://discord.com/ra/%s", fp);
                    uc_auth("qr", "link", link, NULL);
                }
            } else if (!strcmp(op, "pending_ticket")) {
                /* id:discriminator:avatar:username */
                size_t n;
                char *who = (char *)decrypt_b64(k, uc_str(v, "encrypted_user_payload"), &n);
                const char *name = who;
                for (int i = 0; name && i < 3; i++) name = (name = strchr(name, ':')) ? name + 1 : NULL;
                snprintf(scanned_by, sizeof scanned_by, "%s", name ? name : "");
                uc_auth("confirm", "name", scanned_by, NULL);
                free(who);
            } else if (!strcmp(op, "pending_login")) {
                char *t = redeem(k, uc_str(v, "ticket") ? uc_str(v, "ticket") : "");
                if (t && check_token(t) == 1) {
                    if (save_token(t)) uc_error("could not save the token");
                    result = QR_DONE;
                } else {
                    result = QR_FAIL;
                }
                free(t);
                ended = 1;
            } else if (!strcmp(op, "cancel")) {
                /* cancelled on the phone: a fresh code */
                result = QR_AGAIN;
                ended = 1;
            } else if (!strcmp(op, "heartbeat_ack")) {
                acked = 1;
            }
            yyjson_doc_free(d);
        }
        if (ended) break;
        if (rc != CURLE_AGAIN) {
            uc_error("the QR login connection broke: %s", curl_easy_strerror(rc));
            break;
        }
        long now = now_ms();
        if (interval && now >= next_hb) {
            if (!acked) { result = QR_AGAIN; break; }
            ws_text(c, "{\"op\":\"heartbeat\"}");
            acked = 0;
            next_hb = now + interval;
        }
        struct pollfd pfd = {.fd = sock, .events = POLLIN};
        long wait = interval ? next_hb - now : 500;
        poll(&pfd, 1, (int)(wait < 0 ? 0 : wait > 500 ? 500 : wait));
    }
    free(msg.p);
out:
    curl_slist_free_all(h);
    curl_easy_cleanup(c);
    EVP_PKEY_free(k);
    free(spki);
    free(fp);
    return result;
}

static void *qr_thread(void *arg) {
    int gen = (int)(intptr_t)arg;
    /* a code lasts a few minutes; a few fresh ones, then the picker */
    for (int i = 0; i < 6; i++) {
        int r = qr_session(gen);
        if (atomic_load(&qr_gen) != gen || r == QR_DONE) return NULL;
        if (r == QR_FAIL) break;
    }
    if (atomic_load(&qr_gen) == gen) need_login();
    return NULL;
}

static void start_qr(void) {
    int gen = atomic_fetch_add(&qr_gen, 1) + 1;
    pthread_t t;
    if (pthread_create(&t, NULL, qr_thread, (void *)(intptr_t)gen) == 0) pthread_detach(t);
    else uc_error("could not start the QR login");
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: uc-discord <dir>\n");
        return 2;
    }
    if (uc_mkdirs(argv[1])) {
        perror(argv[1]);
        return 1;
    }
    snprintf(token_path, sizeof token_path, "%s/token", argv[1]);
    snprintf(acct_dir, sizeof acct_dir, "%s", argv[1]);
    curl_global_init(CURL_GLOBAL_DEFAULT);
    yyjson_doc *doc;
    while ((doc = uc_read_cmd())) {
        yyjson_val *c = yyjson_doc_get_root(doc);
        const char *cmd = uc_str(c, "cmd");
        if (!cmd) {
            uc_error("command without \"cmd\"");
        } else if (!strcmp(cmd, "start")) {
            char *t = read_token();
            /* a saved token that Discord now refuses means log in again;
               a network failure keeps it */
            if (!t || check_token(t) == 0) need_login();
            free(t);
        } else if (!strcmp(cmd, "login")) {
            const char *how = uc_str(c, "method");
            if (how && !strcmp(how, "qr")) start_qr();
            else { atomic_fetch_add(&qr_gen, 1); need_login(); }
        } else if (!strcmp(cmd, "token")) {
            atomic_fetch_add(&qr_gen, 1);
            const char *v = uc_str(c, "value");
            char t[4096];
            snprintf(t, sizeof t, "%s", v ? v : "");
            /* people paste with quotes or spaces from the browser console */
            char *s = t;
            while (*s == ' ' || *s == '"' || *s == '\'') s++;
            size_t n = strlen(s);
            while (n && (s[n - 1] == ' ' || s[n - 1] == '"' || s[n - 1] == '\'' || s[n - 1] == '\n')) s[--n] = 0;
            if (!*s) uc_error("empty token");
            else if (check_token(s) == 1 && save_token(s)) uc_error("could not save the token");
        } else if (!strcmp(cmd, "logout")) {
            atomic_fetch_add(&qr_gen, 1);
            dc_stop();
            unlink(token_path);
            uc_auth("logged_out", NULL);
        } else if (!strcmp(cmd, "quit")) {
            atomic_fetch_add(&qr_gen, 1);
            dc_stop();
            yyjson_doc_free(doc);
            break;
        } else if (dc_cmd(cmd, c)) {
            /* a chat command */
        } else {
            uc_error_for(uc_str(c, "id"), "unknown command %s", cmd);
        }
        yyjson_doc_free(doc);
    }
    curl_global_cleanup();
    return 0;
}
