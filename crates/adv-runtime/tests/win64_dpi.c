/* Standalone public-API DPI contract probe; run as a new process without a
 * DPI manifest. Build: x86_64-w64-mingw32-gcc win64_dpi.c -lshcore -luser32
 * An exit of 0 is the expected contract, not a frozen Windows measurement.
 */
#define _WIN32_WINNT 0x0a00
#include <windows.h>
#include <shellscalingapi.h>

int main(void) {
    PROCESS_DPI_AWARENESS awareness;
    if (GetProcessDpiAwareness(NULL, &awareness) != S_OK ||
        awareness != PROCESS_DPI_UNAWARE) return 1;
    if (!SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE)) return 2;
    if (GetProcessDpiAwareness(NULL, &awareness) != S_OK ||
        awareness != PROCESS_SYSTEM_DPI_AWARE) return 3;
    if (SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE)) return 4;
    if (GetProcessDpiAwareness(NULL, &awareness) != S_OK ||
        awareness != PROCESS_SYSTEM_DPI_AWARE) return 5;
    return 0;
}
