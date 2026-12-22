#define _GNU_SOURCE
#include "uc.h"
#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

static pthread_mutex_t out_mu = PTHREAD_MUTEX_INITIALIZER;

void uc_emit_doc(yyjson_mut_doc *doc) {
    /* text cut in the middle of a character must not cost the whole event */
    char *s = yyjson_mut_write(doc, YYJSON_WRITE_ALLOW_INVALID_UNICODE, NULL);
    if (s) {
        pthread_mutex_lock(&out_mu);
        fputs(s, stdout);
        fputc('\n', stdout);
        fflush(stdout);
        pthread_mutex_unlock(&out_mu);
        free(s);
    }
    yyjson_mut_doc_free(doc);
}

void uc_emit(const char *ev, ...) {
    yyjson_mut_doc *d = yyjson_mut_doc_new(NULL);
    yyjson_mut_val *o = yyjson_mut_obj(d);
    yyjson_mut_doc_set_root(d, o);
    yyjson_mut_obj_add_str(d, o, "ev", ev);
    va_list ap;
    va_start(ap, ev);
    const char *k;
    while ((k = va_arg(ap, const char *))) {
        const char *v = va_arg(ap, const char *);
        if (v) yyjson_mut_obj_add_strcpy(d, o, k, v);
    }
    va_end(ap);
    uc_emit_doc(d);
}

static void error_out(const char *id, const char *fmt, va_list ap) {
    char buf[1024];
    vsnprintf(buf, sizeof buf, fmt, ap);
    uc_trim_cut(buf);
    fprintf(stderr, "error: %s\n", buf);
    if (id && *id) uc_emit("error", "text", buf, "for", id, NULL);
    else uc_emit("error", "text", buf, NULL);
}

void uc_error(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    error_out(NULL, fmt, ap);
    va_end(ap);
}

void uc_error_for(const char *id, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    error_out(id, fmt, ap);
    va_end(ap);
}

yyjson_doc *uc_read_cmd(void) {
    char *line = NULL;
    size_t cap = 0;
    for (;;) {
        ssize_t n = getline(&line, &cap, stdin);
        if (n < 0) { free(line); return NULL; }
        yyjson_doc *doc = yyjson_read(line, (size_t)n, 0);
        if (doc && yyjson_is_obj(yyjson_doc_get_root(doc))) { free(line); return doc; }
        yyjson_doc_free(doc);
        if (n > 1) uc_error("bad command line");
    }
}

const char *uc_str(yyjson_val *obj, const char *key) {
    yyjson_val *v = yyjson_obj_get(obj, key);
    return yyjson_is_str(v) ? yyjson_get_str(v) : NULL;
}

void uc_trim_cut(char *s) {
    size_t n = strlen(s), i = n;
    while (i && n - i < 3 && ((unsigned char)s[i - 1] & 0xc0) == 0x80) i--;
    if (!i) return;
    unsigned char c = (unsigned char)s[i - 1];
    size_t want = c >= 0xf0 ? 4 : c >= 0xe0 ? 3 : c >= 0xc0 ? 2 : 1;
    if (n - (i - 1) < want) s[i - 1] = 0;
}

int uc_mkdirs(const char *path) {
    char buf[4096];
    snprintf(buf, sizeof buf, "%s", path);
    for (char *p = buf + 1; *p; p++)
        if (*p == '/') { *p = 0; if (mkdir(buf, 0700) && errno != EEXIST) return -1; *p = '/'; }
    if (mkdir(buf, 0700) && errno != EEXIST) return -1;
    return 0;
}
