/* An authored library with the exports that the host serves. The linker numbers
 * them by name, as it does for upstream AMD64 builds. */
#include <windows.h>

#define EXPORT(name) __declspec(dllexport) int name(void) { return 77; }
EXPORT(ov_clear) EXPORT(ov_comment) EXPORT(ov_info)
EXPORT(ov_open_callbacks) EXPORT(ov_pcm_seek) EXPORT(ov_pcm_tell)
EXPORT(ov_pcm_total) EXPORT(ov_raw_tell) EXPORT(ov_raw_total)
EXPORT(ov_read) EXPORT(ov_seekable) EXPORT(ov_serialnumber)
EXPORT(ov_streams) EXPORT(ov_test_callbacks) EXPORT(ov_test_open)
EXPORT(ov_time_seek) EXPORT(ov_time_tell) EXPORT(ov_time_total)

/* The loader can only move an image that has a relocation. */
static void *volatile self = (void *)&self;

BOOL WINAPI DllMain(HINSTANCE module, DWORD reason, void *reserved) {
    (void)module; (void)reason; (void)reserved;
    return self == (void *)&self;
}
