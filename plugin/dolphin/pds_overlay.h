/* C interface of the Rust crate `pds-overlay` (crates/pds-overlay/src/lib.rs).
 * PdsState and PdsScan are immutable once created and may be read from any thread. */
#ifndef PDS_OVERLAY_H
#define PDS_OVERLAY_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct PdsState PdsState;
typedef struct PdsScan PdsScan;

/* pds_query results below zero; 0 = synced, 1 = syncing, 2 = failed, 3 = paused */
#define PDS_NONE (-1)
#define PDS_UNKNOWN_DIR (-2)

PdsState *pds_state_read(const char *state_dir);
void pds_state_free(PdsState *state);
int pds_state_root_count(const PdsState *state);
int pds_state_any_syncing(const PdsState *state);
int pds_state_equal(const PdsState *a, const PdsState *b);
int pds_state_contains(const PdsState *state, const char *path);

PdsScan *pds_scan_run(const PdsState *state, int64_t now);
void pds_scan_free(PdsScan *scan);

int pds_query(const PdsState *state, const PdsScan *scan, const char *path, int64_t now);

#ifdef __cplusplus
}
#endif

#endif
