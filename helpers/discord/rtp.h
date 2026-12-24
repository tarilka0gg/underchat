/* What a decrypted RTP packet of Discord's really holds. */
#ifndef UC_RTP_H
#define UC_RTP_H
#include <stddef.h>
#include <stdint.h>

/* rtp: the packet's head; p, n: what was encrypted, which starts with `skip`
 * bytes of header extension and may end with padding (its last byte counts
 * it). Left in, DAVE does not see that the frame is encrypted. How many bytes
 * of payload there are, from p + skip; 0: none (padding alone, or nonsense). */
static inline size_t rtp_payload(const uint8_t *rtp, const uint8_t *p, size_t n, size_t skip) {
    if (skip >= n) return 0;
    n -= skip;
    if (!(rtp[0] & 0x20)) return n;
    size_t pad = p[skip + n - 1];
    return pad && pad < n ? n - pad : 0;
}
#endif
