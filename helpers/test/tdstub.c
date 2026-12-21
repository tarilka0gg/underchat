/* Stands in for libtdjson in the tests: what TDLib would say is read from
 * $TDSTUB, a JSON object a line. Nothing goes to Telegram. */
#define _GNU_SOURCE
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static atomic_bool closing;

int td_create_client_id(void) { return 1; }

void td_send(int client, const char *request) {
    (void)client;
    if (strstr(request, "\"@type\":\"close\"")) atomic_store(&closing, true);
}

const char *td_execute(const char *request) {
    (void)request;
    return NULL;
}

const char *td_receive(double timeout) {
    static FILE *in;
    static char *line, *own;
    static size_t cap;
    (void)timeout;
    if (!in && !(in = fopen(getenv("TDSTUB"), "r"))) exit(3);
    ssize_t n = getline(&line, &cap, in);
    if (n > 0) {
        if (line[n - 1] == '\n') line[n - 1] = 0;
        free(own);
        return own = strdup(line); /* of its exact size: a read past it shows */
    }
    if (atomic_load(&closing)) return "{\"@type\":\"updateAuthorizationState\",\"authorization_state\":{\"@type\":\"authorizationStateClosed\"}}";
    usleep(2000);
    return NULL;
}
