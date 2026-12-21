/* Shared bits for C helpers: JSON-lines events on stdout (see docs/PROTOCOL.md). */
#ifndef UC_H
#define UC_H
#include <yyjson.h>

/* Emit {"ev":ev, k1:v1, ...} with string values; the list ends with NULL. */
void uc_emit(const char *ev, ...);
/* Emit an auth event: uc_auth("qr", "link", link, NULL). */
#define uc_auth(state, ...) uc_emit("auth", "state", state, __VA_ARGS__)
void uc_error(const char *fmt, ...);
/* Emit a ready-made object (takes ownership of doc). */
void uc_emit_doc(yyjson_mut_doc *doc);
/* Read one stdin line as JSON; NULL on EOF. Caller frees with yyjson_doc_free. */
yyjson_doc *uc_read_cmd(void);
const char *uc_str(yyjson_val *obj, const char *key);
/* mkdir -p with mode 0700 */
int uc_mkdirs(const char *path);
#endif
