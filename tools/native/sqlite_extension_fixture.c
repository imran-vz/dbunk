// Use the bundled SQLCipher host's dispatch table on every platform.
#include <sqlite3ext.h>
static void (*result_int)(sqlite3_context *, int);

static void answer(sqlite3_context *context, int argc, sqlite3_value **argv) {
    (void)argc;
    (void)argv;
    result_int(context, 42);
}

int sqlite3_fixture_init(sqlite3 *db, char **error, const sqlite3_api_routines *api) {
    (void)error;
    result_int = api->result_int;
    return api->create_function(db, "dbunk_answer", 0,
        SQLITE_UTF8 | SQLITE_DETERMINISTIC, 0, answer, 0, 0);
}
