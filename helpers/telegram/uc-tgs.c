/* uc-tgs: an animated Telegram sticker (.tgs: gzipped Lottie JSON) as raw
 * BGRA frames on stdout, for chat's picture worker (which hands them to
 * ffmpeg like any other moving picture).
 *
 *   uc-tgs FILE WIDTH HEIGHT FPS   → frames of WIDTH x HEIGHT, 4 bytes a pixel,
 *                                    the whole animation at FPS
 *   uc-tgs FILE --info             → "frames fps" of the animation itself */
#include <rlottie_capi.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zlib.h>

static char *read_tgs(const char *path) {
    gzFile f = gzopen(path, "rb");
    if (!f) return NULL;
    size_t cap = 1 << 16, n = 0;
    char *buf = malloc(cap + 1);
    int got;
    while (buf && (got = gzread(f, buf + n, (unsigned)(cap - n))) > 0) {
        n += (size_t)got;
        if (n == cap) {
            char *b = realloc(buf, cap * 2 + 1);
            if (!b) { free(buf); buf = NULL; break; }
            buf = b;
            cap *= 2;
        }
    }
    gzclose(f);
    if (buf) buf[n] = 0;
    return buf;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: uc-tgs FILE WIDTH HEIGHT FPS | FILE --info\n");
        return 2;
    }
    char *json = read_tgs(argv[1]);
    if (!json) return 1;
    /* the key keeps rlottie's cache apart per file */
    Lottie_Animation *a = lottie_animation_from_data(json, argv[1], "");
    free(json);
    if (!a) return 1;
    size_t total = lottie_animation_get_totalframe(a);
    double src_fps = lottie_animation_get_framerate(a);
    if (src_fps <= 0) src_fps = 60;
    if (!strcmp(argv[2], "--info")) {
        printf("%zu %.3f\n", total, src_fps);
        return 0;
    }
    if (argc < 5) return 2;
    size_t w = (size_t)atoi(argv[2]), h = (size_t)atoi(argv[3]);
    double fps = atof(argv[4]);
    if (!w || !h || fps <= 0 || !total) return 1;
    uint32_t *px = calloc(w * h, 4);
    if (!px) return 1;
    /* the whole animation at the asked rate */
    size_t out = (size_t)((double)total / src_fps * fps + 0.5);
    if (out < 1) out = 1;
    for (size_t i = 0; i < out; i++) {
        size_t f = (size_t)((double)i * src_fps / fps);
        if (f >= total) f = total - 1;
        lottie_animation_render(a, f, px, w, h, w * 4);
        /* rlottie's colours come multiplied by their alpha: back to plain */
        for (size_t k = 0; k < w * h; k++) {
            uint32_t p = px[k], al = p >> 24;
            if (al && al < 255) {
                uint32_t r = ((p >> 16) & 255) * 255 / al, g = ((p >> 8) & 255) * 255 / al, b = (p & 255) * 255 / al;
                px[k] = al << 24 | (r > 255 ? 255 : r) << 16 | (g > 255 ? 255 : g) << 8 | (b > 255 ? 255 : b);
            }
        }
        if (fwrite(px, 4, w * h, stdout) != w * h) break;
    }
    free(px);
    lottie_animation_destroy(a);
    return 0;
}
