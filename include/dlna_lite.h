#ifndef DLNA_LITE_H
#define DLNA_LITE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

uint32_t dlna_lite_abi_version(void);

/* Start waits for HTTP readiness. Returns NULL on failure. config_path is UTF-8.
 * port_out is optional. Set server.bind with port 0 for an OS-assigned port. */
void *dlna_lite_start(const char *config_path, uint16_t *port_out,
                      char *error, size_t error_capacity);

/* Stop consumes a live handle exactly once, drains active HTTP requests, and
 * joins the service thread.
 * Returns 0 on success or -1 on failure. Stop all instances before unloading. */
int32_t dlna_lite_stop(void *handle, char *error, size_t error_capacity);

/* Error buffers are optional and receive NUL-terminated UTF-8 when supplied.
 * Optional outputs must be writable and disjoint from each other. The library
 * borrows caller buffers only for the duration of each call. */

#ifdef __cplusplus
}
#endif

#endif
