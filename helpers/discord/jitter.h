/* One speaker's sound between the network and the loudspeaker: puts packets in
 * order, waits as long as this connection needs, fills in what is lost and
 * catches up again without a jump. */
#ifndef UC_JITTER_H
#define UC_JITTER_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define JIT_RATE 48000
#define JIT_CH 2
#define JIT_FRAME 960 /* 20 ms */

typedef struct Jitter Jitter;

typedef struct {
    long played, filled, late, sped; /* packets played, made up, come too late; shortened */
    int wait_ms;                     /* how long packets wait now */
} JitterStats;

Jitter *jitter_new(void);
void jitter_free(Jitter *);
/* an Opus packet with its RTP sequence number and time stamp */
void jitter_put(Jitter *, uint16_t seq, uint32_t ts, const uint8_t *opus, size_t n, double now_ms);
/* the next 20 ms (JIT_FRAME * JIT_CH samples); false: nobody is talking */
bool jitter_get(Jitter *, int16_t *pcm, double now_ms);
JitterStats jitter_stats(const Jitter *);
#endif
