#pragma once

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RdDragEntry {
    const uint16_t *name; /* NUL-terminated UTF-16 relative name. */
    uint64_t size;
    uint8_t directory;
} RdDragEntry;

enum { RD_DRAG_FEEDBACK = 1, RD_DRAG_READ = 2, RD_DRAG_END = 3 };
/* FEEDBACK: value = COPY (1) or NONE (0). READ: value = file index.
   END: error is NULL or empty on success. Pointers are borrowed for the call. */
typedef void (*RdDragNotify)(void *ctx, uint32_t kind, uint32_t value,
    uint32_t request_id, uint64_t offset, uint32_t length, const char *error);
typedef void (*RdDragFree)(void *ctx);

/* Copies entries before returning. Only a successful begin takes ownership of
   ctx; it calls release once after its final callback. Results are 0 or 1. */
uint8_t rd_file_drag_begin(int32_t conn, uint64_t offer, const RdDragEntry *entries,
    uint32_t count, int32_t x, int32_t y, uintptr_t input_tag, void *ctx, RdDragNotify notify, RdDragFree release);
void rd_file_drag_over(int32_t conn, uint64_t offer, int32_t x, int32_t y);
void rd_file_drag_commit(int32_t conn, uint64_t offer, int32_t x, int32_t y);
void rd_file_drag_cancel(int32_t conn, uint64_t offer);
void rd_file_drag_close(int32_t conn);
void rd_file_drag_supply(int32_t conn, uint64_t offer, uint32_t request_id,
    const uint8_t *data, uint32_t length, const char *error);

#ifdef __cplusplus
}
#endif
